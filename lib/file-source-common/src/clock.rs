use std::{
    future::Future,
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};

/// Base offset for simulated monotonic instants so `checked_sub` does not
/// underflow for recently-modified files at simulation startup.
pub const MONOTONIC_EPOCH_OFFSET: Duration = Duration::from_hours(365 * 24 * 100);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum MonotonicInstantInner {
    Os(Instant),
    Sim(Duration),
}

/// A monotonic timestamp independent of OS clock types, suitable for both
/// production (`SystemClock`, backed directly by native `std::time::Instant`)
/// and deterministic simulation (`SimClock`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MonotonicInstant(MonotonicInstantInner);

impl MonotonicInstant {
    /// Construct a simulated `MonotonicInstant` from a duration since the sim clock's origin.
    #[must_use]
    pub const fn from_duration(duration: Duration) -> Self {
        Self(MonotonicInstantInner::Sim(duration))
    }

    /// Add a duration, returning `None` on overflow.
    #[must_use]
    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        match self.0 {
            MonotonicInstantInner::Os(inst) => inst
                .checked_add(duration)
                .map(|i| Self(MonotonicInstantInner::Os(i))),
            MonotonicInstantInner::Sim(dur) => dur
                .checked_add(duration)
                .map(|d| Self(MonotonicInstantInner::Sim(d))),
        }
    }

    /// Subtract a duration, returning `None` on underflow.
    #[must_use]
    pub fn checked_sub(self, duration: Duration) -> Option<Self> {
        match self.0 {
            MonotonicInstantInner::Os(inst) => inst
                .checked_sub(duration)
                .map(|i| Self(MonotonicInstantInner::Os(i))),
            MonotonicInstantInner::Sim(dur) => dur
                .checked_sub(duration)
                .map(|d| Self(MonotonicInstantInner::Sim(d))),
        }
    }

    /// Returns the amount of time elapsed from `earlier` to `self`, saturating at zero.
    #[must_use]
    pub fn saturating_duration_since(self, earlier: Self) -> Duration {
        match (self.0, earlier.0) {
            (MonotonicInstantInner::Os(a), MonotonicInstantInner::Os(b)) => {
                a.saturating_duration_since(b)
            }
            (MonotonicInstantInner::Sim(a), MonotonicInstantInner::Sim(b)) => a.saturating_sub(b),
            _ => {
                debug_assert!(
                    false,
                    "cannot compare OS MonotonicInstant with simulated MonotonicInstant"
                );
                Duration::ZERO
            }
        }
    }
}

/// Abstraction over monotonic time, wall-clock time, and async sleeping.
pub trait Clock: Clone + Send + Sync + 'static {
    /// Returns the current monotonic instant.
    fn now(&self) -> MonotonicInstant;

    /// Returns the current UTC wall-clock timestamp.
    fn now_utc(&self) -> DateTime<Utc>;

    /// Sleeps for the given duration.
    fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send;
}

/// Production [`Clock`] backed directly by `std::time::Instant::now()`, `Utc::now()`,
/// and `tokio::time::sleep`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> MonotonicInstant {
        MonotonicInstant(MonotonicInstantInner::Os(Instant::now()))
    }

    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }

    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}
