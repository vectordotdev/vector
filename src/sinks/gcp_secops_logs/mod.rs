//! The `gcp_secops_logs` sink sends unstructured logs to the `logs:import` method of the Google
//! Security Operations Chronicle API.
//!
//! See <https://cloud.google.com/chronicle/docs/reference/rest/v1/projects.locations.instances.logTypes.logs/import>.

mod config;
mod healthcheck;
mod request_builder;
mod service;
mod sink;

#[cfg(test)]
mod tests;

pub use config::SecOpsLogsConfig;
