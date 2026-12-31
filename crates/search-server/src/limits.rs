//! What one request, one tenant and all of them together may take.
//!
//! Every number is a default and can be set when the server starts
//! (`--max-limit 50`, see [`Limits::set`]).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[derive(Debug, Clone)]
pub struct Limits {
    /// Bytes of a request body.
    pub max_body_bytes: usize,
    /// Characters of the query text.
    pub max_query_chars: usize,
    /// Filters of one request, and values of one filter.
    pub max_filters: usize,
    pub max_filter_values: usize,
    /// Facets of one request.
    pub max_facets: usize,
    /// Products of one page, and how deep paging goes (`offset + limit`).
    pub max_limit: usize,
    pub max_window: usize,
    /// Working time of one request, checked by the work itself.
    pub request_ms: u64,
    /// How long a request waits for its turn before it is answered "busy".
    pub queue_ms: u64,
    /// How long a client may take to send the head, and the body.
    pub head_ms: u64,
    pub body_ms: u64,
    /// Open connections; the next one waits in the system's queue.
    pub max_connections: usize,
    /// Requests at work in the process, and of one tenant.
    pub max_in_flight: usize,
    pub max_in_flight_per_tenant: usize,
    /// How long a stopping server lets running requests finish.
    pub shutdown_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        // a search is computation: more than two per core slows all of them.
        // One tenant gets half, so it can never take every place.
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        let places = (2 * cores).max(4);
        Limits {
            max_body_bytes: 64 << 10,
            max_query_chars: 256,
            max_filters: 32,
            max_filter_values: 256,
            max_facets: 32,
            max_limit: 100,
            max_window: 10_000,
            request_ms: 5_000,
            queue_ms: 1_000,
            head_ms: 30_000,
            body_ms: 5_000,
            max_connections: 512,
            max_in_flight: places,
            max_in_flight_per_tenant: places / 2,
            shutdown_ms: 10_000,
        }
    }
}

impl Limits {
    /// Set the limit called `name` (a field name with `-` or `_`). `None`
    /// when there is no such limit or the value is no positive number.
    pub fn set(&mut self, name: &str, value: &str) -> Option<()> {
        let n: u64 = value.parse().ok().filter(|n| *n > 0)?;
        let size = n as usize;
        match name.replace('-', "_").as_str() {
            "max_body_bytes" => self.max_body_bytes = size,
            "max_query_chars" => self.max_query_chars = size,
            "max_filters" => self.max_filters = size,
            "max_filter_values" => self.max_filter_values = size,
            "max_facets" => self.max_facets = size,
            "max_limit" => self.max_limit = size,
            "max_window" => self.max_window = size,
            "request_ms" => self.request_ms = n,
            "queue_ms" => self.queue_ms = n,
            "head_ms" => self.head_ms = n,
            "body_ms" => self.body_ms = n,
            "max_connections" => self.max_connections = size,
            "max_in_flight" => self.max_in_flight = size,
            "max_in_flight_per_tenant" => self.max_in_flight_per_tenant = size,
            "shutdown_ms" => self.shutdown_ms = n,
            _ => return None,
        }
        Some(())
    }
}

/// The requests at work.
pub struct Gate {
    all: Arc<Semaphore>,
    each: usize,
    wait: Duration,
    /// Places per tenant, for as long as somebody holds or waits for one.
    tenants: Mutex<HashMap<String, Weak<Semaphore>>>,
}

/// A place at work, given back when dropped.
pub struct Turn {
    _tenant: OwnedSemaphorePermit,
    _all: OwnedSemaphorePermit,
}

impl Gate {
    pub fn new(limits: &Limits) -> Self {
        Gate {
            all: Arc::new(Semaphore::new(limits.max_in_flight)),
            each: limits
                .max_in_flight_per_tenant
                .clamp(1, limits.max_in_flight),
            wait: Duration::from_millis(limits.queue_ms),
            tenants: Mutex::default(),
        }
    }

    fn tenant(&self, name: &str) -> Arc<Semaphore> {
        let mut map = self.tenants.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = map.get(name).and_then(Weak::upgrade) {
            return s;
        }
        map.retain(|_, s| s.strong_count() > 0);
        let s = Arc::new(Semaphore::new(self.each));
        map.insert(name.to_string(), Arc::downgrade(&s));
        s
    }

    /// A place for a request of `tenant`, or `None` when there was none in
    /// time. The tenant's own place comes first, so requests waiting for
    /// that hold up nobody else.
    pub async fn turn(&self, tenant: &str) -> Option<Turn> {
        let own = self.tenant(tenant);
        let both = async {
            Some(Turn {
                _tenant: own.acquire_owned().await.ok()?,
                _all: self.all.clone().acquire_owned().await.ok()?,
            })
        };
        tokio::time::timeout(self.wait, both).await.ok()?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(places: usize, each: usize) -> Gate {
        Gate::new(&Limits {
            max_in_flight: places,
            max_in_flight_per_tenant: each,
            queue_ms: 20,
            ..Limits::default()
        })
    }

    #[tokio::test]
    async fn one_tenant_cannot_take_every_place() {
        let gate = gate(4, 2);
        let a = gate.turn("a").await;
        let b = gate.turn("a").await;
        assert!(a.is_some() && b.is_some());
        assert!(gate.turn("a").await.is_none());
        // the refused one gave back what it held: two places are left
        let c = gate.turn("b").await;
        let d = gate.turn("c").await;
        assert!(c.is_some() && d.is_some());
        // the process is full, whoever asks
        assert!(gate.turn("d").await.is_none());
        drop(a);
        assert!(gate.turn("a").await.is_some());
        drop((b, c, d));
        assert!(gate.turn("z").await.is_some());
        assert!(gate.tenants.lock().unwrap().len() <= 2, "idle tenants go");
    }

    #[test]
    fn limits_are_set_by_name() {
        let mut l = Limits::default();
        assert_eq!(l.set("max-limit", "50"), Some(()));
        assert_eq!(l.set("request_ms", "250"), Some(()));
        assert_eq!((l.max_limit, l.request_ms), (50, 250));
        assert_eq!(l.set("max-limit", "0"), None);
        assert_eq!(l.set("max-limit", "many"), None);
        assert_eq!(l.set("nope", "1"), None);
    }
}
