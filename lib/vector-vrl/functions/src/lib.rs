//! Central location for all VRL functions used in Vector.
//!
//! This crate provides a single source of truth for the complete set of VRL functions
//! available throughout Vector, combining:
//! - Standard VRL library functions (`vrl::stdlib::all`)
//! - Vector-specific functions (`vector_vrl::secret_functions`)
//! - Enrichment table functions (`enrichment::vrl_functions`)
//! - DNS tap parsing functions (optional, with `dnstap` feature)

#![deny(warnings)]

use vrl::{compiler::Function, path::OwnedTargetPath};

pub mod event_type;
pub mod get_secret;
pub mod is_log;
pub mod is_metric;
pub mod is_trace;
pub mod remove_secret;
pub mod set_secret;
pub mod set_semantic_meaning;

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum MetadataKey {
    Legacy(String),
    Query(OwnedTargetPath),
}

pub const LEGACY_METADATA_KEYS: [&str; 2] = ["datadog_api_key", "splunk_hec_token"];

/// Returns Vector-specific secret functions.
#[must_use]
pub fn secret_functions() -> Vec<Box<dyn Function>> {
    vec![
        Box::new(set_semantic_meaning::SetSemanticMeaning) as _,
        Box::new(get_secret::GetSecret) as _,
        Box::new(remove_secret::RemoveSecret) as _,
        Box::new(set_secret::SetSecret) as _,
    ]
}

fn event_type_functions() -> Vec<Box<dyn Function>> {
    vec![
        Box::new(event_type::EventType) as _,
        Box::new(is_log::IsLog) as _,
        Box::new(is_metric::IsMetric) as _,
        Box::new(is_trace::IsTrace) as _,
    ]
}

/// Returns all VRL functions available in Vector.
#[allow(clippy::disallowed_methods)]
#[must_use]
pub fn all() -> Vec<Box<dyn Function>> {
    let functions = iter_all_without_vrl_stdlib().chain(vrl::stdlib::all());
    functions.collect()
}

/// Returns all VRL functions available only in Vector.
#[must_use]
pub fn all_without_vrl_stdlib() -> Vec<Box<dyn Function>> {
    let functions = iter_all_without_vrl_stdlib();
    functions.collect()
}

fn iter_all_without_vrl_stdlib() -> impl Iterator<Item = Box<dyn Function>> {
    let functions = secret_functions()
        .into_iter()
        .chain(event_type_functions())
        .chain(enrichment::vrl_functions());

    #[cfg(feature = "dnstap")]
    let functions = functions.chain(dnstap_parser::vrl_functions());

    #[cfg(feature = "vrl-metrics")]
    let functions = functions.chain(vector_vrl_metrics::all());

    functions
}
