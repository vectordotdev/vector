//! Generated Datadog Agent protobuf types.
//!
//! This crate owns the wire types for Datadog traces (`datadog.trace` and
//! `datadog.trace.idx`) and metrics (`datadog.agentpayload` and
//! `datadoghq.api.metrics.v3`).

#![allow(clippy::derive_partial_eq_without_eq)]

/// Generated types for `datadog.agentpayload` (metrics series and sketches).
#[allow(warnings, clippy::all, clippy::nursery)]
pub mod agentpayload {
    include!(concat!(env!("OUT_DIR"), "/datadog.agentpayload.rs"));
}

/// Generated types for `datadoghq.api.metrics.v3` (metrics intake).
#[allow(warnings, clippy::all, clippy::nursery)]
pub mod metrics_v3 {
    include!(concat!(env!("OUT_DIR"), "/datadoghq.api.metrics.v3.rs"));
}

/// Generated types for `datadog.trace` (AgentPayload / TracerPayload / TraceChunk / Span).
#[allow(warnings, clippy::all, clippy::nursery)]
pub mod trace {
    /// Generated types for `datadog.trace.idx`, plus wire helpers.
    pub mod idx {
        include!(concat!(env!("OUT_DIR"), "/datadog.trace.idx.rs"));

        pub use crate::idx::{
            InvalidStringRef, StringTable, encode_u64_id_hex, format_sampling_mechanism,
            join_trace_id, parse_sampling_mechanism, span_kind_from_name, span_kind_name,
            split_trace_id,
        };
    }

    /// Conversions between idx protobuf messages and Vector trace events.
    #[cfg(feature = "vector-events")]
    pub mod events {
        pub use crate::events::{
            decode_legacy_tracer_payload, decode_tracer_payload, double_text_len,
            encode_tracer_payload, event_attribute_becomes_json, native_to_legacy,
        };
    }

    include!(concat!(env!("OUT_DIR"), "/datadog.trace.rs"));
}

#[cfg(feature = "vector-events")]
mod events;

mod idx;

include!(concat!(env!("OUT_DIR"), "/datadog-proto.rs"));
