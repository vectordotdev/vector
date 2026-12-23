pub mod config;
pub mod encoder;
#[cfg(all(test, feature = "splunk-integration-tests"))]
mod integration_tests;
mod request_builder;
mod sink;

#[cfg(feature = "splunk-hec-benches")]
pub use sink::HecLogsProcessedEventMetadata;
#[cfg(test)]
mod tests;
