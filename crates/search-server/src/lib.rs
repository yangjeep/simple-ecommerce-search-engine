//! `noes-server`: a multi-tenant search server over prebuilt catalogue
//! artifacts.
//!
//! ```text
//! GET  /healthz                      200 while the process runs
//! GET  /readyz                       200 once the store was read and until
//!                                    the server stops; 503 otherwise
//! GET  /v1/tenants/{tenant}          the version in service
//! POST /v1/tenants/{tenant}/search   a search (`search`)
//! ```
//!
//! Errors are `{"error": "..."}` with a status: 400 a wrong request, 404 an
//! unknown tenant, 408 a body that came too slowly, 413 a body too large,
//! 429 no free place in time (with `Retry-After`), 500 a damaged index or
//! a failed request, 503 a request that ran out of time.
//!
//! Tenants are kept apart: each has its own artifact and its own share of
//! the places at work (`limits`), a request works under a deadline, and a
//! request that panics answers 500 and takes nothing else down.

pub mod args;
pub mod limits;
pub mod rules;
pub mod search;

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use serde_json::{json, Value};
use serving_index::{deadline, Error};
use serving_store::{Artifact, Loader, LocalStore};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

use limits::{Gate, Limits};
use rules::Rules;
use search::{SearchRequest, Tenant};

/// Bytes of a request head.
const MAX_HEAD: usize = 64 << 10;

pub struct App {
    pub loader: Loader<Tenant>,
    limits: Limits,
    gate: Gate,
    stopping: AtomicBool,
}

impl App {
    pub fn new(store: LocalStore, limits: Limits) -> Arc<Self> {
        let prepare = |a: Artifact| {
            let rules = Rules::compile(a.rules.as_deref(), &a.index)?;
            Ok(Tenant {
                index: a.index,
                lexical: a.lexical,
                rules,
            })
        };
        Arc::new(App {
            loader: Loader::new(store, prepare),
            gate: Gate::new(&limits),
            limits,
            stopping: AtomicBool::new(false),
        })
    }

    /// Bring the tenants up to date with the store, and log what changed.
    pub fn poll(&self) {
        let report = self.loader.poll_once();
        for (tenant, version) in report.installed {
            eprintln!("installed tenant={tenant} version={version}");
        }
        for (tenant, error) in report.failed {
            eprintln!("REFUSED tenant={tenant} error={error:?}");
        }
    }
}

fn reply(status: StatusCode, body: &Value) -> Response {
    let headers = [(header::CONTENT_TYPE, "application/json")];
    (status, headers, body.to_string()).into_response()
}

fn error(status: StatusCode, message: impl std::fmt::Display) -> Response {
    reply(status, &json!({"error": message.to_string()}))
}

async fn healthz() -> Response {
    reply(StatusCode::OK, &json!({"status": "ok"}))
}

async fn readyz(State(app): State<Arc<App>>) -> Response {
    let ready = app.loader.ready() && !app.stopping.load(Ordering::SeqCst);
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    reply(
        status,
        &json!({"ready": ready, "tenants": app.loader.len()}),
    )
}

async fn tenant(State(app): State<Arc<App>>, Path(name): Path<String>) -> Response {
    match app.loader.get(&name) {
        Some(served) => reply(
            StatusCode::OK,
            &json!({"tenant": name, "version": served.version, "products": served.products}),
        ),
        None => error(StatusCode::NOT_FOUND, "unknown tenant"),
    }
}

async fn search(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    let Some(served) = app.loader.get(&name) else {
        return error(StatusCode::NOT_FOUND, "unknown tenant");
    };
    let limits = &app.limits;
    let body = axum::body::to_bytes(request.into_body(), limits.max_body_bytes);
    let body = match tokio::time::timeout(Duration::from_millis(limits.body_ms), body).await {
        Ok(Ok(body)) => body,
        Ok(Err(_)) => {
            let message = format!("the body is larger than {} bytes", limits.max_body_bytes);
            return error(StatusCode::PAYLOAD_TOO_LARGE, message);
        }
        Err(_) => return error(StatusCode::REQUEST_TIMEOUT, "the body took too long"),
    };
    let req: SearchRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(e) => return error(StatusCode::BAD_REQUEST, format!("request: {e}")),
    };
    let Some(turn) = app.gate.turn(&name).await else {
        let mut busy = error(StatusCode::TOO_MANY_REQUESTS, "busy, try again");
        busy.headers_mut()
            .insert(header::RETRY_AFTER, header::HeaderValue::from_static("1"));
        return busy;
    };
    let limits = limits.clone();
    // the place is held until the work has really ended, also when the
    // client has gone: work that ran out of time stops by itself
    let work = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        let answer = deadline::within(Duration::from_millis(limits.request_ms), || {
            search::search(&served.value, &req, &limits)
        });
        answer.map(|mut body| {
            body["tenant"] = json!(name);
            body["version"] = json!(served.version);
            body
        })
    });
    match work.await {
        Ok(Ok(body)) => reply(StatusCode::OK, &body),
        Ok(Err(Error::Invalid(message))) => error(StatusCode::BAD_REQUEST, message),
        Ok(Err(Error::TimedOut)) => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the request ran out of time",
        ),
        Ok(Err(Error::Corrupt(message))) => {
            eprintln!("FAILED request error={message:?}");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the index could not be read",
            )
        }
        // the request panicked; the thread and every other request live on
        Err(e) => {
            eprintln!("FAILED request error={:?}", e.to_string());
            error(StatusCode::INTERNAL_SERVER_ERROR, "the request failed")
        }
    }
}

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/v1/tenants/:tenant", get(tenant))
        .route("/v1/tenants/:tenant/search", post(search))
        .fallback(|| async { error(StatusCode::NOT_FOUND, "no such path") })
        .with_state(app)
}

/// Serve on `listener` until `shutdown` completes, then let the requests
/// at work finish (at most the shutdown limit).
///
/// The accept loop is written out because `axum::serve` sets no time
/// limits: a client that opens connections and sends nothing would hold
/// them, and their open files, for ever.
pub async fn serve(listener: TcpListener, app: Arc<App>, shutdown: impl Future<Output = ()>) {
    let router = router(app.clone());
    let places = Arc::new(Semaphore::new(app.limits.max_connections));
    let graceful = GracefulShutdown::new();
    tokio::pin!(shutdown);
    loop {
        let place = tokio::select! {
            _ = &mut shutdown => break,
            // never closed
            place = places.clone().acquire_owned() => place.expect("open semaphore"),
        };
        let stream = tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(e) => {
                    // a client that went away, or no open files left: that
                    // passes, but not faster by asking again at once
                    eprintln!("accept: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        let connection = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(Duration::from_millis(app.limits.head_ms))
            .max_buf_size(MAX_HEAD)
            .serve_connection(
                TokioIo::new(stream),
                TowerToHyperService::new(router.clone()),
            );
        let connection = graceful.watch(connection);
        tokio::spawn(async move {
            let _place = place;
            // errors here are the client's: it hung up or spoke no HTTP
            let _ = connection.await;
        });
    }
    app.stopping.store(true, Ordering::SeqCst);
    drop(listener);
    let grace = Duration::from_millis(app.limits.shutdown_ms);
    if tokio::time::timeout(grace, graceful.shutdown())
        .await
        .is_err()
    {
        eprintln!("stopping with requests still at work");
    }
}
