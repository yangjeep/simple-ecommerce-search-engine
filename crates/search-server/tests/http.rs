//! The server end to end over real HTTP, on a small invented catalogue.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use search_server::limits::Limits;
use search_server::{serve, App};
use serde_json::{json, Value};
use serving_index::Schema;
use serving_store::{artifact, LocalStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const SCHEMA: &str = r#"{"fields":[
    {"name":"title","type":"text"},
    {"name":"brand","type":"keyword","searchable":true},
    {"name":"category","type":"keyword"},
    {"name":"rating","type":"number"},
    {"name":"color","type":"keyword","variant":true},
    {"name":"size","type":"keyword","variant":true},
    {"name":"price","type":"number","variant":true}]}"#;

const PRODUCTS: &[&str] = &[
    r#"{"id":"p01","title":"Trail running shoe","brand":"Acme","category":"shoes","rating":4.5,"variants":[{"sku":"p01-a","color":"red","size":"M","price":80},{"sku":"p01-b","color":"blue","size":"L","price":85}]}"#,
    r#"{"id":"p02","title":"Road running shoe","brand":"Bolt","category":"shoes","rating":4.0,"variants":[{"color":"red","size":"L","price":70},{"color":"blue","size":"M","price":75}]}"#,
    r#"{"id":"p03","title":"Leather sofa","brand":"Cedar","category":"furniture","rating":4.8,"color":"brown","price":900}"#,
    r#"{"id":"p04","title":"Corner couch with <b>chaise</b>","brand":"Cedar","category":"furniture","rating":3.9,"color":"grey","price":1200}"#,
    r#"{"id":"p05","title":"Desk lamp","brand":"Dune","category":"lighting","rating":4.2,"variants":[{"color":"black","price":30},{"color":"white","price":32}]}"#,
    r#"{"id":"p06","title":"Floor lamp","brand":"Dune","category":"lighting","color":"black","price":60}"#,
    r#"{"id":"p07","title":"Shoe care kit","brand":"Acme","category":"accessories","rating":3.5,"price":15}"#,
    r#"{"id":"p08","title":"Running socks","brand":"Bolt","category":"accessories","rating":4.1,"variants":[{"color":"red","size":"M","price":9},{"color":"red","size":"L","price":9},{"color":"black","size":"M","price":10}]}"#,
];

const RULES: &str = r#"{"synonyms":[["sofa","couch"]],
    "queries":[{"query":"lamp","pin":["p06"]},
               {"query":"running","pin":["p07"],"hide":["p08"]}]}"#;

/// A directory of its own under the system's temporary directory, gone
/// when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("search-server-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Build and publish a version of `tenant`; returns its name.
fn publish(
    store: &LocalStore,
    tenant: &str,
    version: &str,
    products: &[&str],
    rules: Option<&str>,
) -> String {
    let schema = Schema::from_json(SCHEMA).unwrap();
    let lines = products.join("\n");
    let before = store.current(tenant).unwrap().map(|p| p.version);
    let dir = store.stage(tenant).unwrap();
    artifact::build(
        &dir,
        tenant,
        version,
        &schema,
        lines.as_bytes(),
        rules.map(str::as_bytes),
    )
    .unwrap();
    store
        .publish(tenant, &dir, before.as_deref())
        .unwrap()
        .version
}

struct Server {
    addr: SocketAddr,
    app: Arc<App>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    done: tokio::task::JoinHandle<()>,
    store: LocalStore,
    _dir: TempDir,
}

/// A server on a free local port over a new store with the tenant `shop`.
async fn start(name: &str, limits: Limits) -> Server {
    let dir = TempDir::new(name);
    let store = LocalStore::new(&dir.0);
    publish(&store, "shop", "v1", PRODUCTS, Some(RULES));
    let app = App::new(LocalStore::new(&dir.0), limits);
    app.poll();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let done = tokio::spawn(serve(listener, app.clone(), async {
        let _ = stopped.await;
    }));
    Server {
        addr,
        app,
        stop: Some(stop),
        done,
        store,
        _dir: dir,
    }
}

/// One HTTP request on a connection of its own: status and JSON body.
async fn http(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    let answer = String::from_utf8(answer).unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").expect("an HTTP answer");
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    if body.is_empty() {
        return (status, Value::Null);
    }
    assert!(
        head.to_lowercase()
            .contains("content-type: application/json"),
        "{head}"
    );
    (status, serde_json::from_str(body).unwrap())
}

impl Server {
    async fn get(&self, path: &str) -> (u16, Value) {
        http(self.addr, "GET", path, "").await
    }

    /// A search of `shop` that must succeed.
    async fn search(&self, request: Value) -> Value {
        let (status, body) = self.post(&request.to_string()).await;
        assert_eq!(status, 200, "{request}: {body}");
        body
    }

    async fn post(&self, body: &str) -> (u16, Value) {
        http(self.addr, "POST", "/v1/tenants/shop/search", body).await
    }
}

fn ids(answer: &Value) -> Vec<&str> {
    answer["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["id"].as_str().unwrap())
        .collect()
}

fn facet(answer: &Value, field: &str) -> Vec<(String, u64)> {
    answer["facets"][field]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            let value = v["value"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| v["value"].to_string());
            (value, v["count"].as_u64().unwrap())
        })
        .collect()
}

fn counts(pairs: &[(&str, u64)]) -> Vec<(String, u64)> {
    pairs.iter().map(|(v, c)| (v.to_string(), *c)).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_readiness_and_tenants() {
    let s = start("health", Limits::default()).await;
    assert_eq!(s.get("/healthz").await, (200, json!({"status": "ok"})));
    assert_eq!(
        s.get("/readyz").await,
        (200, json!({"ready": true, "tenants": 1}))
    );
    assert_eq!(
        s.get("/v1/tenants/shop").await,
        (
            200,
            json!({"tenant": "shop", "version": "v1", "products": 8})
        )
    );
    assert_eq!(s.get("/v1/tenants/nobody").await.0, 404);
    assert_eq!(
        http(s.addr, "POST", "/v1/tenants/nobody/search", "{}")
            .await
            .0,
        404
    );
    assert_eq!(
        http(s.addr, "POST", "/v1/tenants/..%2Fshop/search", "{}")
            .await
            .0,
        404
    );

    // a server that has not read its store yet is alive but not ready
    let empty = TempDir::new("health-empty");
    let app = App::new(LocalStore::new(&empty.0), Limits::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(listener, app.clone(), std::future::pending()));
    assert_eq!(http(addr, "GET", "/healthz", "").await.0, 200);
    assert_eq!(
        http(addr, "GET", "/readyz", "").await,
        (503, json!({"ready": false, "tenants": 0}))
    );
    app.poll();
    assert_eq!(http(addr, "GET", "/readyz", "").await.0, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_search_ranks_and_returns_the_stored_products() {
    let s = start("text", Limits::default()).await;
    // no text: everything, by ascending id
    let all = s.search(json!({})).await;
    assert_eq!(all["total"], 8);
    assert_eq!(
        (all["offset"].as_u64(), all["limit"].as_u64()),
        (Some(0), Some(24))
    );
    assert_eq!(
        ids(&all),
        ["p01", "p02", "p03", "p04", "p05", "p06", "p07", "p08"]
    );
    assert_eq!(
        (all["tenant"].as_str(), all["version"].as_str()),
        (Some("shop"), Some("v1"))
    );
    // a product comes back as it was given, fields outside the schema too
    let stored: Value = serde_json::from_str(PRODUCTS[0]).unwrap();
    assert_eq!(all["hits"][0], stored);
    assert_eq!(all["hits"][0]["variants"][0]["sku"], "p01-a");

    // every word must match; equal matches by ascending id
    let found = s.search(json!({"q": "Running SHOES"})).await;
    assert_eq!(
        (found["total"].as_u64(), ids(&found)),
        (Some(2), vec!["p01", "p02"])
    );
    // words may match in different fields
    let found = s.search(json!({"q": "acme shoe"})).await;
    let mut both = ids(&found);
    both.sort_unstable();
    assert_eq!(both, ["p01", "p07"]);
    // markup is no text
    assert_eq!(ids(&s.search(json!({"q": "chaise"})).await), ["p04"]);
    assert_eq!(s.search(json!({"q": "b"})).await["total"], 0);
    assert_eq!(s.search(json!({"q": "the"})).await["total"], 0);
    // text and filters together
    let found = s
        .search(json!({"q": "shoe", "filters": [{"field": "brand", "any": ["Acme"]}]}))
        .await;
    let mut both = ids(&found);
    both.sort_unstable();
    assert_eq!(both, ["p01", "p07"]);
}

/// Conditions on two attributes of one variant never match across two
/// variants of a product.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filters_hold_for_one_variant() {
    let s = start("filters", Limits::default()).await;
    let any = |field: &str, values: Value| json!({"field": field, "any": values});
    // p02 has a red variant and an M variant, but no red M variant
    let found = s
        .search(json!({"filters": [any("color", json!(["red"])), any("size", json!(["M"]))]}))
        .await;
    assert_eq!(ids(&found), ["p01", "p08"]);
    let found = s
        .search(json!({"filters": [any("color", json!(["red"])), any("size", json!(["L"]))]}))
        .await;
    assert_eq!(ids(&found), ["p02", "p08"]);
    // p01 has a blue variant and a variant at 80, but its blue one costs 85
    let found = s
        .search(json!({"filters": [any("color", json!(["blue"])), {"field": "price", "max": 80}]}))
        .await;
    assert_eq!(ids(&found), ["p02"]);
    let found = s
        .search(json!({"filters": [{"field": "price", "min": 70, "max": 80}]}))
        .await;
    assert_eq!(ids(&found), ["p01", "p02"]);
    // any-of, numbers as values, product and variant fields together
    let found = s
        .search(json!({"filters": [any("brand", json!(["Acme", "Dune"])), any("price", json!([15, 60, "80"]))]}))
        .await;
    assert_eq!(ids(&found), ["p01", "p06", "p07"]);
    let found = s
        .search(json!({"filters": [{"field": "rating", "min": 4.2}]}))
        .await;
    assert_eq!(ids(&found), ["p01", "p03", "p05"]);
    assert_eq!(
        s.search(json!({"filters": [any("brand", json!(["acme"]))]}))
            .await["total"],
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn facets_are_disjunctive() {
    let s = start("facets", Limits::default()).await;
    let found = s
        .search(json!({"filters": [{"field": "brand", "any": ["Acme"]}], "facets": ["brand", "category", "rating"]}))
        .await;
    assert_eq!(found["total"], 2);
    // its own filter does not narrow a facet, the other filters do
    assert_eq!(
        facet(&found, "brand"),
        counts(&[("Acme", 2), ("Bolt", 2), ("Cedar", 2), ("Dune", 2)])
    );
    assert_eq!(
        facet(&found, "category"),
        counts(&[("accessories", 1), ("shoes", 1)])
    );
    // numbers stay numbers
    assert_eq!(
        found["facets"]["rating"],
        json!([{"value": 3.5, "count": 1}, {"value": 4.5, "count": 1}])
    );

    // variant facets count products, over the variants that pass
    let found = s
        .search(
            json!({"filters": [{"field": "color", "any": ["red"]}], "facets": ["color", "size"]}),
        )
        .await;
    assert_eq!(
        facet(&found, "color"),
        counts(&[
            ("black", 3),
            ("blue", 2),
            ("brown", 1),
            ("grey", 1),
            ("red", 3),
            ("white", 1)
        ])
    );
    assert_eq!(facet(&found, "size"), counts(&[("L", 2), ("M", 2)]));
    // facets of a text search count its matches
    let found = s.search(json!({"q": "lamp", "facets": ["color"]})).await;
    assert_eq!(
        facet(&found, "color"),
        counts(&[("black", 2), ("white", 1)])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sorting_and_paging() {
    let s = start("sort", Limits::default()).await;
    let sorted = |field: &str, order: &str| json!({"sort": {"field": field, "order": order}});
    assert_eq!(
        ids(&s.search(sorted("price", "asc")).await),
        ["p08", "p07", "p05", "p06", "p02", "p01", "p03", "p04"]
    );
    assert_eq!(
        ids(&s.search(sorted("price", "desc")).await),
        ["p04", "p03", "p01", "p02", "p06", "p05", "p07", "p08"]
    );
    // no rating: last, whatever the direction
    assert_eq!(
        ids(&s.search(sorted("rating", "desc")).await),
        ["p03", "p01", "p05", "p08", "p02", "p04", "p07", "p06"]
    );
    assert_eq!(ids(&s.search(sorted("rating", "asc")).await)[7], "p06");
    // equal values: ascending id, stable across pages
    let by_brand = json!({"sort": {"field": "brand"}});
    assert_eq!(
        ids(&s.search(by_brand.clone()).await),
        ["p01", "p07", "p02", "p08", "p03", "p04", "p05", "p06"]
    );
    let mut page = by_brand;
    page["offset"] = json!(2);
    page["limit"] = json!(3);
    let found = s.search(page).await;
    assert_eq!(
        (found["total"].as_u64(), ids(&found)),
        (Some(8), vec!["p02", "p08", "p03"])
    );
    // paging without a sort
    assert_eq!(
        ids(&s.search(json!({"offset": 6, "limit": 5})).await),
        ["p07", "p08"]
    );
    assert!(ids(&s.search(json!({"offset": 8})).await).is_empty());
    assert!(ids(&s.search(json!({"limit": 0})).await).is_empty());
    // the price of a filtered sort is that of the variants that pass
    let blue =
        json!({"filters": [{"field": "color", "any": ["blue"]}], "sort": {"field": "price"}});
    assert_eq!(ids(&s.search(blue).await), ["p02", "p01"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spelling_synonyms_pins_and_hidden_products() {
    let s = start("rules", Limits::default()).await;
    // spelling: only when asked, and only when the text finds nothing
    let found = s.search(json!({"q": "lether sofa"})).await;
    assert_eq!(
        (found["total"].as_u64(), found.get("corrected")),
        (Some(0), None)
    );
    let found = s.search(json!({"q": "lether sofa", "spell": true})).await;
    assert_eq!(
        (ids(&found), found["corrected"].as_str()),
        (vec!["p03"], Some("leather sofa"))
    );
    let found = s.search(json!({"q": "leather", "spell": true})).await;
    assert_eq!((ids(&found), found.get("corrected")), (vec!["p03"], None));
    let found = s.search(json!({"q": "xylophone", "spell": true})).await;
    assert_eq!(
        (found["total"].as_u64(), found.get("corrected")),
        (Some(0), None)
    );

    // synonyms: either word finds both
    for q in ["sofa", "couches"] {
        let found = s.search(json!({"q": q})).await;
        let mut both = ids(&found);
        both.sort_unstable();
        assert_eq!(both, ["p03", "p04"], "{q}");
    }

    // "running": p07 is pinned though the text does not match it, p08 is hidden
    let found = s.search(json!({"q": "Running"})).await;
    assert_eq!(
        (found["total"].as_u64(), ids(&found)),
        (Some(3), vec!["p07", "p01", "p02"])
    );
    assert_eq!(
        ids(&s
            .search(json!({"q": "running", "offset": 1, "limit": 1}))
            .await),
        ["p01"]
    );
    assert_eq!(
        ids(&s.search(json!({"q": "running", "offset": 2})).await),
        ["p02"]
    );
    // the rule is for the exact query
    assert_eq!(ids(&s.search(json!({"q": "running socks"})).await), ["p08"]);
    // pinned products are counted in facets, hidden ones are not
    let found = s
        .search(json!({"q": "running", "facets": ["category"]}))
        .await;
    assert_eq!(
        facet(&found, "category"),
        counts(&[("accessories", 1), ("shoes", 2)])
    );
    // filters apply to pinned products
    let shoes = json!({"q": "running", "filters": [{"field": "category", "any": ["shoes"]}]});
    assert_eq!(ids(&s.search(shoes).await), ["p01", "p02"]);
    // a pin moves a match to the front; a sort overrules it
    assert_eq!(ids(&s.search(json!({"q": "lamp"})).await), ["p06", "p05"]);
    assert_eq!(
        ids(&s
            .search(json!({"q": "lamp", "sort": {"field": "price"}}))
            .await),
        ["p05", "p06"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_and_oversized_requests_are_refused() {
    let limits = Limits {
        max_body_bytes: 2000,
        max_query_chars: 20,
        max_filters: 2,
        max_filter_values: 3,
        max_facets: 2,
        max_limit: 10,
        max_window: 50,
        ..Limits::default()
    };
    let s = start("limits", limits).await;
    let any = |field: &str, n: usize| json!({"field": field, "any": vec!["x"; n]});
    let bad = [
        "{".to_string(),
        "[]".to_string(),
        json!({"query": "shoe"}).to_string(),
        json!({"q": 5}).to_string(),
        json!({"q": "x".repeat(21)}).to_string(),
        json!({"limit": 11}).to_string(),
        json!({"limit": -1}).to_string(),
        json!({"offset": 45, "limit": 6}).to_string(),
        json!({"filters": [any("brand", 1), any("brand", 1), any("brand", 1)]}).to_string(),
        json!({"filters": [any("brand", 4)]}).to_string(),
        json!({"facets": ["brand", "color", "size"]}).to_string(),
        json!({"filters": [{"field": "brand"}]}).to_string(),
        json!({"filters": [{"field": "price", "any": [1], "min": 1}]}).to_string(),
        json!({"filters": [{"field": "price", "min": "1"}]}).to_string(),
        json!({"filters": [any("nope", 1)]}).to_string(),
        json!({"filters": [any("title", 1)]}).to_string(),
        json!({"filters": [{"field": "brand", "min": 1}]}).to_string(),
        json!({"facets": ["nope"]}).to_string(),
        json!({"sort": {"field": "title"}}).to_string(),
        json!({"sort": {"field": "price", "order": "up"}}).to_string(),
    ];
    for body in &bad {
        let (status, answer) = s.post(body).await;
        assert_eq!(status, 400, "{body}: {answer}");
        assert!(answer["error"].is_string(), "{body}: {answer}");
    }
    // at the limits it works
    let ok = json!({"q": "x".repeat(20), "limit": 10, "offset": 40,
        "filters": [any("brand", 3), any("color", 3)], "facets": ["brand", "color"]});
    s.search(ok).await;
    let (status, _) = s.post(&json!({"q": " ".repeat(2001)}).to_string()).await;
    assert_eq!(status, 413);
    assert_eq!(s.get("/v1/tenants/shop/search").await.0, 405);
    assert_eq!(
        s.get("/nothing").await,
        (404, json!({"error": "no such path"}))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_out_of_time_is_answered_and_a_silent_client_is_dropped() {
    // no working time at all: the first look at the clock ends the request
    let limits = Limits {
        request_ms: 0,
        head_ms: 200,
        ..Limits::default()
    };
    let s = start("time", limits).await;
    for body in [
        json!({"q": "shoe"}),
        json!({"facets": ["brand"]}),
        json!({"sort": {"field": "price"}}),
    ] {
        let (status, answer) = s.post(&body.to_string()).await;
        assert_eq!((status, answer["error"].is_string()), (503, true), "{body}");
    }
    // the server lives on
    assert_eq!(s.get("/healthz").await.0, 200);

    // a client that connects and sends no request is not kept
    let mut silent = TcpStream::connect(s.addr).await.unwrap();
    let mut answer = Vec::new();
    let closed =
        tokio::time::timeout(Duration::from_secs(10), silent.read_to_end(&mut answer)).await;
    assert!(closed.is_ok(), "the connection was kept open");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_published_version_is_served_without_a_restart() {
    let s = start("swap", Limits::default()).await;
    assert_eq!(s.search(json!({"q": "sofa"})).await["total"], 2);

    let chair =
        r#"{"id":"p09","title":"Garden chair","brand":"Elm","category":"garden","price":45}"#;
    publish(&s.store, "shop", "v2", &[PRODUCTS[0], chair], None);
    // not before the server has looked at the store
    assert_eq!(s.search(json!({})).await["version"], "v1");
    s.app.poll();
    let all = s.search(json!({})).await;
    assert_eq!(
        (all["version"].as_str(), all["total"].as_u64()),
        (Some("v2"), Some(2))
    );
    assert_eq!(ids(&s.search(json!({"q": "chair"})).await), ["p09"]);
    // the rules went with the old version
    assert_eq!(s.search(json!({"q": "couch"})).await["total"], 0);
    assert_eq!(s.get("/v1/tenants/shop").await.1["products"], 2);

    // a second tenant appears, with its own catalogue
    publish(&s.store, "garden", "v1", &[chair], None);
    s.app.poll();
    let (status, found) = http(
        s.addr,
        "POST",
        "/v1/tenants/garden/search",
        r#"{"q":"chair"}"#,
    )
    .await;
    assert_eq!(
        (status, found["total"].as_u64(), found["tenant"].as_str()),
        (200, Some(1), Some("garden"))
    );
    assert_eq!(s.get("/readyz").await.1["tenants"], 2);

    // a damaged version is refused; the last good one keeps answering
    let schema = Schema::from_json(SCHEMA).unwrap();
    let dir = s.store.stage("shop").unwrap();
    artifact::build(
        &dir,
        "shop",
        "v3",
        &schema,
        PRODUCTS.join("\n").as_bytes(),
        None,
    )
    .unwrap();
    let index = dir.join("index.bin");
    let mut bytes = std::fs::read(&index).unwrap();
    let last = bytes.len() - 30;
    bytes[last] ^= 0xff;
    std::fs::write(&index, bytes).unwrap();
    s.store.publish("shop", &dir, Some("v2")).unwrap();
    s.app.poll();
    assert_eq!(s.search(json!({})).await["version"], "v2");
    // rules that do not read are refused the same way
    publish(
        &s.store,
        "shop",
        "v4",
        PRODUCTS,
        Some(r#"{"queries":[{"query":"!"}]}"#),
    );
    s.app.poll();
    assert_eq!(s.search(json!({})).await["version"], "v2");
    publish(&s.store, "shop", "v5", PRODUCTS, Some(RULES));
    s.app.poll();
    let all = s.search(json!({})).await;
    assert_eq!(
        (all["version"].as_str(), all["total"].as_u64()),
        (Some("v5"), Some(8))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopping_server_finishes_and_listens_no_more() {
    let limits = Limits {
        shutdown_ms: 2000,
        ..Limits::default()
    };
    let mut s = start("stop", limits).await;
    // an idle connection kept open does not hold the server up
    let _idle = TcpStream::connect(s.addr).await.unwrap();
    assert_eq!(s.search(json!({})).await["total"], 8);
    s.stop.take().unwrap().send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), &mut s.done)
        .await
        .expect("the server stopped in time")
        .unwrap();
    assert!(TcpStream::connect(s.addr).await.is_err());
}
