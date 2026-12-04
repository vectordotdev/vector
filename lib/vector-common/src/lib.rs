//! The Vector Core common library
//!
//! This library includes common functionality relied upon by vector-core
//! and core-related crates (e.g. buffers).

#![deny(warnings)]
#![deny(clippy::all)]
#![deny(unreachable_pub)]
#![deny(unused_allocation)]
#![deny(unused_extern_crates)]
#![deny(unused_assignments)]
#![deny(unused_comparisons)]

pub use pastey; // Exported so that registered_event! doesn't need pastey in other crates
pub use vector_common_macros::NamedInternalEvent;

#[cfg(feature = "btreemap")]
pub use vrl::btreemap;

#[cfg(feature = "byte_size_of")]
pub mod byte_size_of;

pub mod json_size;

pub mod config;

pub mod constants;

pub mod cpu_time;

pub mod decompression;

#[cfg(feature = "conversion")]
pub use vrl::compiler::TimeZone;

#[cfg(feature = "encoding")]
pub mod encode_logfmt {
    pub use vrl::core::encode_logfmt::*;
}

pub mod conversion {
    pub use vrl::compiler::conversion::*;
}

pub mod event_data_eq;
pub use event_data_eq::EventDataEq;

#[cfg(any(test, feature = "test"))]
pub mod event_test_util;

pub mod extra_context;

pub mod finalization;
pub mod finalizer;
pub use finalizer::EmptyStream;

pub mod id;

pub mod internal_event;

pub mod request_metadata;

pub mod sampling;

pub mod shutdown;

#[cfg(feature = "sensitive_string")]
pub mod sensitive_string;

pub mod atomic;
pub mod compression;
pub mod stats;
pub mod trigger;

#[macro_use]
extern crate tracing;

/// Typed wrapper around `metrics::counter!` that only accepts [`internal_event::CounterName`].
#[macro_export]
macro_rules! counter {
    ($name:expr) => {{
        let _name: $crate::internal_event::CounterName = $name;
        #[allow(clippy::disallowed_macros)]
        {
            metrics::counter!(_name.as_str())
        }
    }};
    ($name:expr, $($rest:tt)*) => {{
        let _name: $crate::internal_event::CounterName = $name;
        #[allow(clippy::disallowed_macros)]
        {
            metrics::counter!(_name.as_str(), $($rest)*)
        }
    }};
}

/// Typed wrapper around `metrics::histogram!` that only accepts [`internal_event::HistogramName`].
#[macro_export]
macro_rules! histogram {
    ($name:expr) => {{
        let _name: $crate::internal_event::HistogramName = $name;
        #[allow(clippy::disallowed_macros)]
        {
            metrics::histogram!(_name.as_str())
        }
    }};
    ($name:expr, $($rest:tt)*) => {{
        let _name: $crate::internal_event::HistogramName = $name;
        #[allow(clippy::disallowed_macros)]
        {
            metrics::histogram!(_name.as_str(), $($rest)*)
        }
    }};
}

/// Typed wrapper around `metrics::gauge!` that only accepts [`internal_event::GaugeName`].
#[macro_export]
macro_rules! gauge {
    ($name:expr) => {{
        let _name: $crate::internal_event::GaugeName = $name;
        #[allow(clippy::disallowed_macros)]
        {
            metrics::gauge!(_name.as_str())
        }
    }};
    ($name:expr, $($rest:tt)*) => {{
        let _name: $crate::internal_event::GaugeName = $name;
        #[allow(clippy::disallowed_macros)]
        {
            metrics::gauge!(_name.as_str(), $($rest)*)
        }
    }};
}

/// Vector's basic error type, dynamically dispatched and safe to send across
/// threads.
pub type Error = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Vector's basic result type, defined in terms of [`Error`] and generic over
/// `T`.
pub type Result<T> = std::result::Result<T, Error>;

/// Spawn a future on the current tokio runtime, propagating the current tracing span into the
/// spawned task.  This ensures that any logs or internal metrics emitted by the task retain the
/// component tags (`component_id`, `component_kind`, `component_type`) of the caller.
///
/// Prefer this over `tokio::spawn(future.in_current_span())` to keep call sites concise.
#[track_caller]
pub fn spawn_in_current_span<T>(
    task: impl std::future::Future<Output = T> + Send + 'static,
) -> tokio::task::JoinHandle<T>
where
    T: Send + 'static,
{
    use tracing::Instrument as _;
    #[allow(clippy::disallowed_methods)] // This is the sanctioned wrapper.
    tokio::spawn(task.in_current_span())
}

/// Spawn a task with the given name. The name is only used if
/// built with [`tokio_unstable`][tokio_unstable].
///
/// [tokio_unstable]: https://docs.rs/tokio/latest/tokio/#unstable-features
#[track_caller]
pub fn spawn_named<T>(
    task: impl std::future::Future<Output = T> + Send + 'static,
    _name: &str,
) -> tokio::task::JoinHandle<T>
where
    T: Send + 'static,
{
    #[cfg(tokio_unstable)]
    return tokio::task::Builder::new()
        .name(_name)
        .spawn(task)
        .expect("tokio task should spawn");

    #[cfg(not(tokio_unstable))]
    #[allow(clippy::disallowed_methods)] // Named tasks are not tied to a component span.
    tokio::spawn(task)
}

/// Returns an estimate of the number of recommended threads that Vector should spawn.
pub fn num_threads() -> usize {
    let count = match std::thread::available_parallelism() {
        Ok(count) => count,
        Err(error) => {
            tracing::warn!(
                message = "Failed to determine available parallelism for thread count, defaulting to 1.",
                %error
            );
            std::num::NonZeroUsize::MIN
        }
    };
    usize::from(count)
}
