//! `search-build --store DIR --tenant NAME --schema FILE --products FILE
//!  [--rules FILE] [--keep N]`
//!
//! Builds a new version of a tenant from a schema (JSON) and products
//! (JSON lines), checks it, and publishes it atomically. A running server
//! picks it up on its next look at the store. `--keep` is the number of
//! versions that stay stored (default 3).

use std::io::BufReader;
use std::path::Path;

use search_server::args;
use search_server::rules::Rules;
use serving_index::Schema;
use serving_store::{artifact, LocalStore};

const USAGE: &str = "usage: search-build --store DIR --tenant NAME --schema FILE --products FILE [--rules FILE] [--keep N]";

fn read(path: &str) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("{path}: {e}"))
}

fn build(
    dir: &Path,
    tenant: &str,
    version: &str,
    schema: &str,
    products: &str,
    rules: Option<&str>,
) -> Result<(u32, usize), String> {
    let schema = String::from_utf8(read(schema)?).map_err(|e| e.to_string())?;
    let schema = Schema::from_json(&schema).map_err(|e| e.to_string())?;
    let products = std::fs::File::open(products).map_err(|e| format!("{products}: {e}"))?;
    let rules = rules.map(read).transpose()?;
    let reader = BufReader::new(products);
    artifact::build(dir, tenant, version, &schema, reader, rules.as_deref())
        .map_err(|e| e.to_string())?;
    // read back as a server would, rules included
    let built = artifact::open(dir).map_err(|e| e.to_string())?;
    let rules = Rules::compile(built.rules.as_deref(), &built.index)?;
    Ok((built.manifest.products, rules.unknown_products))
}

fn run() -> Result<(), String> {
    let mut options = args::parse(std::env::args().skip(1))?;
    let mut need = |name: &str| options.remove(name).ok_or(format!("--{name} is missing"));
    let (store, tenant) = (need("store")?, need("tenant")?);
    let (schema, products) = (need("schema")?, need("products")?);
    let rules = options.remove("rules");
    let keep: usize = match options.remove("keep") {
        Some(v) => v
            .parse()
            .ok()
            .filter(|n| *n > 0)
            .ok_or("--keep: not a positive number")?,
        None => 3,
    };
    if let Some(name) = options.keys().next() {
        return Err(format!("unknown option --{name}"));
    }

    let store = LocalStore::new(store);
    let before = store
        .current(&tenant)
        .map_err(|e| e.to_string())?
        .map(|p| p.version);
    let version = artifact::new_version();
    let dir = store.stage(&tenant).map_err(|e| e.to_string())?;
    let built = build(
        &dir,
        &tenant,
        &version,
        &schema,
        &products,
        rules.as_deref(),
    )
    .and_then(|built| {
        store
            .publish(&tenant, &dir, before.as_deref())
            .map_err(|e| e.to_string())?;
        Ok(built)
    });
    let (n, unknown) = match built {
        Ok(built) => built,
        Err(e) => {
            // nothing was published; a staging directory that became a
            // version has been moved away already
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
    };
    let pruned = store.prune(&tenant, keep).map_err(|e| e.to_string())?;
    println!(
        "published tenant={tenant} version={version} products={n} replaced={} pruned={}",
        before.as_deref().unwrap_or("-"),
        pruned.len()
    );
    if unknown > 0 {
        eprintln!("warning: the rules name {unknown} product ids that are not in the catalogue");
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("{e}\n{USAGE}");
        std::process::exit(2);
    }
}
