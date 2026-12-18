use itertools::Itertools as _;

use super::{CUSTOMER_ID, base_config, base_yaml, config_with};
use crate::{
    config::{Config, ConfigBuilder, SinkConfig, SinkContext, ValidatedSink},
    sinks::{
        gcp_secops_logs::config::{SecOpsLogsConfig, SecOpsLogsConfigError},
        util::batch::BatchError,
    },
    test_util::mock::basic_source,
};

fn validation_error(config: &SecOpsLogsConfig) -> crate::Error {
    match config.validate() {
        Ok(_) => panic!("the config is valid"),
        Err(error) => error,
    }
}

fn assert_config_error(config: &SecOpsLogsConfig, expected: &SecOpsLogsConfigError) {
    let error = validation_error(config);
    assert_eq!(
        error.downcast_ref::<SecOpsLogsConfigError>(),
        Some(expected),
        "{error}"
    );
}

fn instance_url(config: &SecOpsLogsConfig) -> String {
    config.validate().unwrap().instance_url
}

fn instance_url_for(origin: &str, location: &str) -> String {
    format!("{origin}/v1/projects/p/locations/{location}/instances/{CUSTOMER_ID}")
}

#[test]
fn generate_config() {
    crate::test_util::test_generate_config::<SecOpsLogsConfig>();
}

#[test]
fn minimal_config_is_valid() {
    assert!(base_config().validate().is_ok());
}

#[test]
fn required_fields_are_required() {
    for field in ["customer_id", "project_id", "location"] {
        let yaml = base_yaml()
            .lines()
            .filter(|line| !line.starts_with(field))
            .join("\n");
        let error = serde_yaml::from_str::<SecOpsLogsConfig>(&yaml).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("missing field `{field}`")),
            "{field}: {error}"
        );
    }
}

#[test]
fn customer_id_must_be_a_hyphenated_uuid() {
    for customer_id in [
        "2178788383449915441",
        "c8c65bfa5f2c42d4918964bb7b939f2c",
        "{c8c65bfa-5f2c-42d4-9189-64bb7b939f2c}",
        "urn:uuid:c8c65bfa-5f2c-42d4-9189-64bb7b939f2c",
    ] {
        let mut config = base_config();
        config.customer_id = customer_id.to_string();
        assert_config_error(
            &config,
            &SecOpsLogsConfigError::InvalidCustomerId {
                customer_id: customer_id.to_string(),
            },
        );
    }
}

#[test]
fn location_must_be_lowercase_parts() {
    for location in ["US", "us/1", "", "us-", "-us", "us--1", "us_1", "us.1"] {
        let mut config = base_config();
        config.location = location.to_string();
        assert_config_error(
            &config,
            &SecOpsLogsConfigError::InvalidLocation {
                location: location.to_string(),
            },
        );
    }
    for location in ["us", "eu", "europe-west2", "northamerica-northeast2"] {
        let mut config = base_config();
        config.location = location.to_string();
        assert!(config.validate().is_ok(), "{location}");
    }
}

#[test]
fn project_id_rejects_path_characters() {
    for project_id in ["a/b", "", "a?b", "a b", "a%2Fb", ".", ".."] {
        let mut config = base_config();
        config.project_id = project_id.to_string();
        assert_config_error(
            &config,
            &SecOpsLogsConfigError::InvalidProjectId {
                project_id: project_id.to_string(),
            },
        );
    }
    let mut config = base_config();
    config.project_id = "example.com:my_project-1".to_string();
    assert!(config.validate().is_ok());
}

#[test]
fn api_key_is_rejected() {
    let config = config_with("api_key: abcdef\n");
    assert_config_error(&config, &SecOpsLogsConfigError::ApiKeyNotSupported);
}

fn topology_config(sink: SecOpsLogsConfig) -> Result<Config, Vec<String>> {
    let mut builder = ConfigBuilder::default();
    builder.add_source("in", basic_source().1);
    builder.add_sink("out", &["in"], sink);
    builder.build()
}

#[test]
fn topology_rejects_an_api_key_during_validation() {
    assert!(topology_config(base_config()).is_ok());
    let errors = topology_config(config_with("api_key: abcdef\n")).unwrap_err();
    assert!(errors[0].contains("api_key is not supported"));
}

#[test]
fn api_key_is_redacted_in_debug_output() {
    let config = config_with("api_key: synthetic-test-key\n");
    assert!(!format!("{config:?}").contains("synthetic-test-key"));
}

#[test]
fn batch_max_bytes_is_limited_to_the_request_limit() {
    let config = config_with("batch:\n  max_bytes: 4000001\n");
    let error = validation_error(&config);
    assert!(
        matches!(
            error.downcast_ref::<BatchError>(),
            Some(BatchError::MaxBytesExceeded { limit: 4_000_000 })
        ),
        "{error}"
    );

    let config = config_with("batch:\n  max_bytes: 4000000\n");
    assert!(config.validate().is_ok());
}

#[test]
fn default_batch_targets_two_megabytes() {
    let batch_settings = base_config().validate().unwrap().batch_settings;
    assert_eq!(batch_settings.size_limit, 2_000_000);
}

#[test]
fn empty_static_log_type_is_rejected() {
    let mut config = base_config();
    config.log_type = "".try_into().unwrap();
    assert_config_error(&config, &SecOpsLogsConfigError::EmptyLogType);

    config.log_type = "{{ log_type }}".try_into().unwrap();
    assert!(config.validate().is_ok());
}

#[test]
fn empty_fallback_log_type_is_rejected() {
    let config = config_with("fallback_log_type: \"\"\n");
    assert_config_error(&config, &SecOpsLogsConfigError::EmptyFallbackLogType);
}

#[test]
fn forwarder_must_be_a_resource_name() {
    let config = config_with("forwarder: my-forwarder\n");
    assert_config_error(&config, &SecOpsLogsConfigError::InvalidForwarder);

    let config = config_with("forwarder: projects/p/locations/us/instances/i/forwarders/f\n");
    assert!(config.validate().is_ok());
}

#[test]
fn endpoint_accepts_an_origin() {
    for (endpoint, origin) in [
        ("https://h", "https://h"),
        ("https://h/", "https://h"),
        ("http://127.0.0.1:8080", "http://127.0.0.1:8080"),
        (
            "https://chronicle.us.rep.googleapis.com",
            "https://chronicle.us.rep.googleapis.com",
        ),
    ] {
        let mut config = base_config();
        config.endpoint = Some(endpoint.to_string());
        assert_eq!(
            instance_url(&config),
            instance_url_for(origin, "us"),
            "{endpoint}"
        );
    }
}

#[test]
fn endpoint_rejects_more_than_an_origin() {
    for endpoint in [
        "https://h/v1",
        "https://h//",
        "https://h?x=1",
        "https://h?",
        "https://h#f",
        "https://u:p@h",
        "https://u@h",
        "https://h/a/..",
        "https://h/.",
        "https://h/%2e%2e",
        "https://h\\a\\..",
        "https:h",
        "https:/h",
        "ftp://h",
        "h:443",
        "",
    ] {
        let mut config = base_config();
        config.endpoint = Some(endpoint.to_string());
        assert_config_error(&config, &SecOpsLogsConfigError::InvalidEndpoint);
    }
}

#[test]
fn rejected_endpoint_is_not_in_the_error() {
    let marker = "synthetic-secret-1311";
    for endpoint in [
        format!("https://user:{marker}@h"),
        format!("https://h/?token={marker}"),
        format!("https://h#{marker}"),
        format!("https://user:{marker}@[not-a-host"),
        format!("not a url {marker}"),
    ] {
        let mut config = base_config();
        config.endpoint = Some(endpoint);
        let error = validation_error(&config);
        assert!(!error.to_string().contains(marker), "{error}");
        assert!(!format!("{error:?}").contains(marker), "{error:?}");
    }
}

#[test]
fn default_host_follows_the_location() {
    for location in ["us", "europe-west2"] {
        let mut config = base_config();
        config.location = location.to_string();
        let origin = format!("https://{location}-chronicle.googleapis.com");
        assert_eq!(instance_url(&config), instance_url_for(&origin, location));
    }
}

#[test]
fn plaintext_endpoint_is_only_for_loopback() {
    for endpoint in [
        "http://h",
        "http://10.0.0.1:8080",
        "http://chronicle.example.com",
        "http://localhost.example.com",
    ] {
        let mut config = base_config();
        config.endpoint = Some(endpoint.to_string());
        assert_config_error(&config, &SecOpsLogsConfigError::PlaintextEndpoint);
    }
    for endpoint in [
        "http://127.0.0.1:8080",
        "http://127.10.0.1",
        "http://[::1]:8080",
        "http://localhost:8080",
        "http://LOCALHOST",
    ] {
        let mut config = base_config();
        config.endpoint = Some(endpoint.to_string());
        assert!(config.validate().is_ok(), "{endpoint}");
    }
}

#[test]
fn protocol_follows_the_endpoint_scheme() {
    assert_eq!(base_config().validate().unwrap().protocol, "https");

    let mut config = base_config();
    config.endpoint = Some("http://127.0.0.1:8080".to_string());
    assert_eq!(config.validate().unwrap().protocol, "http");
}

#[test]
fn healthcheck_reads_the_instance() {
    let healthcheck_uri = base_config().validate().unwrap().healthcheck_uri;
    assert_eq!(
        healthcheck_uri.to_string(),
        instance_url_for("https://us-chronicle.googleapis.com", "us")
    );
}

#[test]
fn protobuf_descriptor_is_not_read_during_validation() {
    let config = config_with(
        "encoding:\n  codec: protobuf\n  protobuf:\n    desc_file: /nonexistent/secops.desc\n    message_type: example.Log\n",
    );
    assert!(config.validate().is_ok());
    assert!(topology_config(config).is_ok());
}

#[tokio::test]
async fn protobuf_missing_descriptor_fails_at_build() {
    let config = config_with(
        "skip_authentication: true\nencoding:\n  codec: protobuf\n  protobuf:\n    desc_file: /nonexistent/secops.desc\n    message_type: example.Log\n",
    );
    assert!(
        SinkConfig::build(&config, SinkContext::default())
            .await
            .is_err()
    );
}

#[test]
fn unbuildable_non_protobuf_encoding_is_rejected_during_validation() {
    let config = config_with("encoding:\n  codec: avro\n  avro:\n    schema: not-valid-avro\n");
    assert!(config.validate().is_err());
    assert!(topology_config(config).is_err());
}
