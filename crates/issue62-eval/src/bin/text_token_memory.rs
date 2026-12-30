//! Memory, answers and latency of native's ranking over one WANDS catalog
//! (`docs/experiments/TEXT_TOKEN_INTERNING_PROTOCOL.md`).
//!
//! The binary only uses `commerce_core`'s public API, so the same source is
//! built once against the baseline and once against the treatment. It prints
//! one JSON object; `answers_sha256` covers every returned product, variant
//! and score bit pattern, so equal digests mean equal answers.
//!
//! Usage: `text_token_memory <catalog.jsonl> <query.csv> <timed passes>`

use std::fmt::Write as _;
use std::path::Path;
use std::time::Instant;

use commerce_core::index::CatalogIndex;
use commerce_core::ir::{compile, CommerceQuery};
use issue61_eval::{load_dataset, sha256_hex, Dataset};

const K: usize = 10;

/// One `kB` field of `/proc/self/status`, in bytes.
fn status_bytes(field: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    status
        .lines()
        .find_map(|line| line.strip_prefix(field)?.strip_prefix(':'))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
        .unwrap_or_else(|| panic!("no {field} in /proc/self/status"))
        * 1024
}

/// `query_id<TAB>query<TAB>query_class`, one header line.
fn load_queries(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .expect("read queries")
        .lines()
        .skip(1)
        .filter(|line| !line.is_empty())
        .map(|line| line.split('\t').nth(1).expect("query column").to_owned())
        .collect()
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let rank = (p * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, catalog_path, query_path, passes] = args.as_slice() else {
        eprintln!("usage: text_token_memory <catalog.jsonl> <query.csv> <timed passes>");
        std::process::exit(2);
    };
    let passes: usize = passes.parse().expect("number of timed passes");
    assert!(passes > 0, "at least one timed pass");
    let data = load_dataset(Path::new(catalog_path), Dataset::Wands).expect("load catalog");
    let anon_after_load = status_bytes("RssAnon");

    let started = Instant::now();
    let index = CatalogIndex::build(&data.catalog);
    let build_ms = started.elapsed().as_secs_f64() * 1e3;
    let anon_after_build = status_bytes("RssAnon");

    let queries: Vec<CommerceQuery> = load_queries(Path::new(query_path))
        .iter()
        .map(|q| compile(q, &data.lexicon))
        .collect();
    let with_residual = queries
        .iter()
        .filter(|q| !q.residual_lexical.is_empty())
        .count();

    // Unmeasured first pass: records the answers and warms the caches.
    let mut answers = String::new();
    for (i, query) in queries.iter().enumerate() {
        write!(answers, "{i}").expect("write to string");
        for hit in index.execute_ranked(query, &data.catalog, K) {
            write!(
                answers,
                " {}:{}:{:016x}",
                hit.product.0,
                hit.variant.0,
                hit.score.to_bits()
            )
            .expect("write to string");
        }
        answers.push('\n');
    }

    // Per query, the median over the passes; then percentiles over queries.
    let mut times = vec![Vec::with_capacity(passes); queries.len()];
    for _ in 0..passes {
        for (query, times) in queries.iter().zip(&mut times) {
            let started = Instant::now();
            std::hint::black_box(index.execute_ranked(query, &data.catalog, K));
            times.push(started.elapsed().as_secs_f64() * 1e3);
        }
    }
    let mut medians: Vec<f64> = times
        .into_iter()
        .map(|mut t| {
            t.sort_by(f64::total_cmp);
            t[passes / 2]
        })
        .collect();
    medians.sort_by(f64::total_cmp);

    println!(
        "{}",
        serde_json::json!({
            "products": data.catalog.products.len(),
            "queries": queries.len(),
            "timed_passes": passes,
            "queries_with_residual": with_residual,
            "answers_sha256": sha256_hex(answers.as_bytes()),
            "anon_after_load_bytes": anon_after_load,
            "anon_after_build_bytes": anon_after_build,
            "peak_rss_bytes": status_bytes("VmHWM"),
            "build_ms": build_ms,
            "query_ms_sum": medians.iter().sum::<f64>(),
            "query_ms_p50": percentile(&medians, 0.50),
            "query_ms_p95": percentile(&medians, 0.95),
            "query_ms_p99": percentile(&medians, 0.99),
        })
    );
}
