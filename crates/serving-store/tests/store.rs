//! Building, publishing, swapping and refusing artifacts.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use serving_index::Schema;
use serving_lexical::TextQuery;
use serving_store::artifact::{self, MANIFEST};
use serving_store::{Artifact, Loader, LocalStore, StoreError};

const SCHEMA: &str = r#"{"fields":[
    {"name":"title","type":"text"},
    {"name":"brand","type":"keyword","searchable":true},
    {"name":"price","type":"number"}]}"#;

/// A directory of its own under the system's temporary directory, gone
/// when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("serving-store-{}-{name}", std::process::id()));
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

static NEXT: AtomicU32 = AtomicU32::new(1);

/// Build a version with `n` products in a staging directory.
fn stage(store: &LocalStore, tenant: &str, n: usize) -> (PathBuf, String) {
    let schema = Schema::from_json(SCHEMA).unwrap();
    let products: String = (0..n)
        .map(|i| format!("{{\"id\":\"p{i}\",\"title\":\"Lamp number {i}\",\"brand\":\"Acme\",\"price\":{i}}}\n"))
        .collect();
    let version = format!("v{:04}", NEXT.fetch_add(1, Ordering::SeqCst));
    let dir = store.stage(tenant).unwrap();
    let manifest =
        artifact::build(&dir, tenant, &version, &schema, products.as_bytes(), None).unwrap();
    assert_eq!(manifest.products as usize, n);
    (dir, version)
}

/// Build and publish, expecting `expected` to be current.
fn publish(store: &LocalStore, tenant: &str, n: usize, expected: Option<&str>) -> String {
    let (dir, version) = stage(store, tenant, n);
    let pointer = store.publish(tenant, &dir, expected).unwrap();
    assert_eq!(pointer.version, version);
    version
}

fn loader(root: &Path) -> Loader<Artifact> {
    Loader::new(LocalStore::new(root), Ok)
}

fn lamps(a: &Artifact) -> u64 {
    a.lexical.matches(&TextQuery::words("lamp")).unwrap().len()
}

#[test]
fn an_artifact_is_built_verified_and_opened() {
    let tmp = TempDir::new("build");
    let store = LocalStore::new(&tmp.0);
    let (dir, version) = stage(&store, "shop", 3);
    let a = artifact::open(&dir).unwrap();
    assert_eq!(
        (a.manifest.tenant.as_str(), a.manifest.version.as_str()),
        ("shop", version.as_str())
    );
    assert_eq!(a.index.n_docs(), 3);
    assert_eq!(lamps(&a), 3);
    assert!(a.rules.is_none());
    let names: Vec<&str> = a.manifest.files.iter().map(|f| f.path.as_str()).collect();
    assert!(
        names.contains(&"index.bin") && names.contains(&"lexical/meta.json"),
        "{names:?}"
    );
    assert!(!names.contains(&MANIFEST));

    // rules travel with the artifact, unread
    let schema = Schema::from_json(SCHEMA).unwrap();
    let dir = store.stage("shop").unwrap();
    artifact::build(
        &dir,
        "shop",
        "with-rules",
        &schema,
        "{\"id\":1}\n".as_bytes(),
        Some(b"{}"),
    )
    .unwrap();
    assert_eq!(
        artifact::open(&dir).unwrap().rules.as_deref(),
        Some(&b"{}"[..])
    );

    // a bad product fails the build
    let dir = store.stage("shop").unwrap();
    assert!(artifact::build(
        &dir,
        "shop",
        "bad",
        &schema,
        "{\"id\":1,\"price\":\"x\"}".as_bytes(),
        None
    )
    .is_err());
    assert!(artifact::build(&dir, "sh op", "bad", &schema, "".as_bytes(), None).is_err());
}

#[test]
fn every_changed_missing_or_added_byte_is_refused() {
    let tmp = TempDir::new("corrupt");
    let store = LocalStore::new(&tmp.0);
    let (dir, _) = stage(&store, "shop", 5);
    let manifest = artifact::open(&dir).unwrap().manifest;
    for f in &manifest.files {
        let path = dir.join(&f.path);
        let good = std::fs::read(&path).unwrap();
        let mut flipped = good.clone();
        let at = flipped.len() / 2;
        flipped[at] ^= 1;
        let mut longer = good.clone();
        longer.push(0);
        for bad in [flipped, good[..good.len() - 1].to_vec(), longer] {
            std::fs::write(&path, &bad).unwrap();
            assert!(artifact::open(&dir).is_err(), "{}", f.path);
        }
        std::fs::remove_file(&path).unwrap();
        assert!(artifact::open(&dir).is_err(), "{} missing", f.path);
        std::fs::write(&path, &good).unwrap();
        artifact::open(&dir).unwrap();
    }
    // the manifest itself
    let path = dir.join(MANIFEST);
    let good = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, good.replace("\"products\": 5", "\"products\": 4")).unwrap();
    assert!(artifact::open(&dir).is_err());
    std::fs::write(&path, good.replace("index.bin", "../index.bin")).unwrap();
    assert!(artifact::open(&dir).is_err());
    std::fs::write(&path, &good[..good.len() / 2]).unwrap();
    assert!(artifact::open(&dir).is_err());
}

#[test]
fn the_pointer_moves_only_from_the_version_the_publisher_saw() {
    let tmp = TempDir::new("cas");
    let store = LocalStore::new(&tmp.0);
    assert!(store.tenants().unwrap().is_empty());
    assert_eq!(store.current("shop").unwrap(), None);

    let v1 = publish(&store, "shop", 1, None);
    assert_eq!(store.tenants().unwrap(), ["shop"]);
    assert_eq!(store.current("shop").unwrap().unwrap().version, v1);

    // two publishers both saw v1; the second one to arrive loses
    let (a, va) = stage(&store, "shop", 2);
    let (b, vb) = stage(&store, "shop", 3);
    store.publish("shop", &a, Some(&v1)).unwrap();
    let lost = store.publish("shop", &b, Some(&v1)).unwrap_err();
    let conflict = StoreError::Conflict {
        expected: Some(v1.clone()),
        found: Some(va.clone()),
    };
    assert_eq!(lost, conflict);
    assert_eq!(store.current("shop").unwrap().unwrap().version, va);
    // the loser's version is stored, and can be made current knowingly
    assert_eq!(
        store.versions("shop").unwrap(),
        [v1.clone(), va.clone(), vb.clone()]
    );
    store.set_current("shop", &vb, Some(&va)).unwrap();
    assert_eq!(store.current("shop").unwrap().unwrap().version, vb);

    // a first publish that expects no pointer loses against an existing one
    let (c, _) = stage(&store, "shop", 1);
    assert!(matches!(
        store.publish("shop", &c, None),
        Err(StoreError::Conflict { .. })
    ));
    // an artifact built for another tenant is not published
    let (d, _) = stage(&store, "other", 1);
    assert!(matches!(
        store.publish("shop", &d, Some(&vb)),
        Err(StoreError::Failed(_))
    ));
    assert!(store.current("../shop").is_err());

    // retention keeps the last versions and always the current one
    store.set_current("shop", &v1, Some(&vb)).unwrap();
    let deleted = store.prune("shop", 1).unwrap();
    let left = store.versions("shop").unwrap();
    assert_eq!(left.len(), 2, "{left:?}");
    assert!(left.contains(&v1) && !deleted.contains(&v1));
    artifact::open(&store.version_dir("shop", &v1).unwrap()).unwrap();
}

#[test]
fn concurrent_publishers_leave_one_winner() {
    let tmp = TempDir::new("race");
    let store = LocalStore::new(&tmp.0);
    let v1 = publish(&store, "shop", 1, None);
    let staged: Vec<(PathBuf, String)> = (0..4).map(|_| stage(&store, "shop", 1)).collect();
    let results: Vec<bool> = std::thread::scope(|s| {
        let handles: Vec<_> = staged
            .iter()
            .map(|(dir, _)| s.spawn(|| store.publish("shop", dir, Some(&v1)).is_ok()))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(results.iter().filter(|ok| **ok).count(), 1, "{results:?}");
    let winner = &staged[results.iter().position(|ok| *ok).unwrap()].1;
    assert_eq!(&store.current("shop").unwrap().unwrap().version, winner);
}

#[test]
fn a_new_version_is_swapped_in_and_the_old_one_finishes() {
    let tmp = TempDir::new("swap");
    let store = LocalStore::new(&tmp.0);
    let loader = loader(&tmp.0);
    assert!(!loader.ready());
    assert_eq!(loader.poll_once(), Default::default());
    assert!(loader.ready() && loader.is_empty());

    let v1 = publish(&store, "shop", 2, None);
    let other = publish(&store, "other", 7, None);
    let report = loader.poll_once();
    assert_eq!(
        report.installed,
        [
            ("other".to_string(), other.clone()),
            ("shop".to_string(), v1.clone())
        ]
    );
    assert!(report.failed.is_empty());
    let old = loader.get("shop").unwrap();
    assert_eq!(
        (old.version.as_str(), old.products, lamps(&old.value)),
        (v1.as_str(), 2, 2)
    );
    // nothing new: nothing happens
    assert_eq!(loader.poll_once(), Default::default());

    let v2 = publish(&store, "shop", 5, Some(&v1));
    assert_eq!(
        loader.poll_once().installed,
        [("shop".to_string(), v2.clone())]
    );
    let new = loader.get("shop").unwrap();
    assert_eq!((new.version.as_str(), lamps(&new.value)), (v2.as_str(), 5));
    // a request that began on the old version still has all of it, also
    // after retention deleted its files
    assert_eq!(store.prune("shop", 1).unwrap(), std::slice::from_ref(&v1));
    assert_eq!(lamps(&old.value), 2);
    assert!(String::from_utf8_lossy(&old.value.index.doc(1).unwrap()).contains("p1"));
    // the other tenant was not touched
    assert_eq!(loader.get("other").unwrap().version, other);
    assert!(loader.get("nobody").is_none());
    assert_eq!(loader.len(), 2);
}

#[test]
fn a_bad_version_is_refused_and_the_last_good_one_stays() {
    let tmp = TempDir::new("refuse");
    let store = LocalStore::new(&tmp.0);
    let loader = loader(&tmp.0);
    let v1 = publish(&store, "shop", 2, None);
    loader.poll_once();

    // damaged after it was built: the checksum catches it
    let (dir, v2) = stage(&store, "shop", 4);
    let index = dir.join("index.bin");
    let mut bytes = std::fs::read(&index).unwrap();
    bytes[10] ^= 0xff;
    std::fs::write(&index, bytes).unwrap();
    store.publish("shop", &dir, Some(&v1)).unwrap();
    let report = loader.poll_once();
    assert!(report.installed.is_empty());
    assert_eq!(report.failed.len(), 1);
    assert!(
        report.failed[0].1.contains(&v2) && report.failed[0].1.contains("index.bin"),
        "{report:?}"
    );
    let served = loader.get("shop").unwrap();
    assert_eq!(
        (served.version.as_str(), lamps(&served.value)),
        (v1.as_str(), 2)
    );
    // reported once, not on every pass
    assert_eq!(loader.poll_once(), Default::default());

    // a manifest changed after the pointer was written
    let v3 = publish(&store, "shop", 3, Some(&v2));
    let manifest = store.version_dir("shop", &v3).unwrap().join(MANIFEST);
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(&manifest, format!("{text} ")).unwrap();
    let report = loader.poll_once();
    assert!(report.failed[0].1.contains("pointer"), "{report:?}");
    assert_eq!(loader.get("shop").unwrap().version, v1);

    // a pointer to a version that is not there
    let dir = tmp.0.join("shop");
    let pointer = std::fs::read_to_string(dir.join("current.json")).unwrap();
    std::fs::write(dir.join("current.json"), pointer.replace(&v3, "v9999")).unwrap();
    assert_eq!(loader.poll_once().failed.len(), 1);
    // a pointer that is not a pointer
    std::fs::write(dir.join("current.json"), "{").unwrap();
    assert_eq!(loader.poll_once().failed.len(), 1);
    assert_eq!(loader.get("shop").unwrap().version, v1);

    // the server's own check may refuse a version too
    let picky: Loader<()> = Loader::new(LocalStore::new(&tmp.0), |_| Err("no".into()));
    std::fs::write(&manifest, text).unwrap();
    std::fs::write(dir.join("current.json"), pointer).unwrap();
    assert!(picky.poll_once().failed[0].1.ends_with("no"));
    assert!(picky.get("shop").is_none());

    // a good version after the bad ones is taken
    let v4 = publish(&store, "shop", 6, Some(&v3));
    assert_eq!(loader.poll_once().installed, [("shop".to_string(), v4)]);
    assert_eq!(lamps(&loader.get("shop").unwrap().value), 6);
}
