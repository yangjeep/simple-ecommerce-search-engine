//! `search-server --store DIR [--listen ADDR] [--poll-ms N] [--<limit> N]…`
//!
//! Serves every tenant of the store and follows new versions without a
//! restart. Limits are named as in `search_server::limits::Limits`.

use std::time::Duration;

use search_server::limits::Limits;
use search_server::{args, serve, App};
use serving_store::LocalStore;

const USAGE: &str =
    "usage: search-server --store DIR [--listen 127.0.0.1:8080] [--poll-ms 2000] [--<limit> N]...";

async fn stop_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).expect("signal handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

async fn run() -> Result<(), String> {
    let mut options = args::parse(std::env::args().skip(1))?;
    let store = options.remove("store").ok_or("--store is missing")?;
    let listen = options
        .remove("listen")
        .unwrap_or_else(|| "127.0.0.1:8080".into());
    let poll_ms: u64 = match options.remove("poll-ms") {
        Some(v) => v
            .parse()
            .ok()
            .filter(|n| *n > 0)
            .ok_or("--poll-ms: not a positive number")?,
        None => 2000,
    };
    let mut limits = Limits::default();
    for (name, value) in &options {
        limits.set(name, value).ok_or(format!(
            "--{name} {value}: no such option, or not a positive number"
        ))?;
    }

    let app = App::new(LocalStore::new(store), limits);
    // the first pass before listening: ready means the store was read
    let first = app.clone();
    tokio::task::spawn_blocking(move || first.poll())
        .await
        .map_err(|e| e.to_string())?;
    let poller = app.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(poll_ms)).await;
            let app = poller.clone();
            let _ = tokio::task::spawn_blocking(move || app.poll()).await;
        }
    });
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .map_err(|e| format!("{listen}: {e}"))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    eprintln!("listening on {addr} with {} tenants", app.loader.len());
    serve(listener, app, stop_signal()).await;
    eprintln!("stopped");
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("{e}\n{USAGE}");
        std::process::exit(2);
    }
}
