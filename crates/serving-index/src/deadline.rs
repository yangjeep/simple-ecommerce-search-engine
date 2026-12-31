//! A time limit for the work of one request.
//!
//! A request is answered by one thread from start to end, so the limit
//! belongs to the thread: [`within`] sets it, and loops whose length the
//! request decides call [`check`]. Work nobody waits for any more has to
//! stop by itself; a timeout around it would leave the thread running.

use std::cell::Cell;
use std::time::{Duration, Instant};

use crate::Error;

thread_local! {
    static UNTIL: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Puts the previous limit back, also when `f` panics: threads are reused.
struct Restore(Option<Instant>);

impl Drop for Restore {
    fn drop(&mut self) {
        UNTIL.set(self.0);
    }
}

/// Run `f` with `limit` from now on this thread.
pub fn within<T>(limit: Duration, f: impl FnOnce() -> T) -> T {
    let _restore = Restore(UNTIL.replace(Instant::now().checked_add(limit)));
    f()
}

/// `Err(Error::TimedOut)` once the time of the running request is over.
pub fn check() -> Result<(), Error> {
    match UNTIL.get() {
        Some(t) if Instant::now() >= t => Err(Error::TimedOut),
        _ => Ok(()),
    }
}

/// [`check`] on every 4096th call of a loop counter.
pub fn check_every(i: u64) -> Result<(), Error> {
    if i & 0xfff == 0 {
        check()
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_ends_with_its_request() {
        assert_eq!(check(), Ok(()));
        within(Duration::ZERO, || assert_eq!(check(), Err(Error::TimedOut)));
        assert_eq!(check(), Ok(()));
        within(Duration::from_secs(60), || assert_eq!(check(), Ok(())));
        let _ = std::panic::catch_unwind(|| within(Duration::ZERO, || panic!("in a request")));
        assert_eq!(check(), Ok(()));
    }
}
