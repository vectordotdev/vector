use serde_json::{Value, json};
use vector_config::schema::generate_root_schema;

use crate::config::{ComponentKey, ConfigBuilder, loading::schema_coercion::ValueCoercer};

#[test]
fn boolean_shorthand_matches_generated_schema() {
    let schema = serde_json::to_value(generate_root_schema::<ConfigBuilder>().unwrap()).unwrap();
    let cases = [
        (
            "global acknowledgements",
            json!({"acknowledgements": null}),
            "/acknowledgements",
            None,
        ),
        (
            "sink acknowledgements",
            json!({"sinks": {"out": {
                "type": "test_basic", "inputs": [], "acknowledgements": null
            }}}),
            "/sinks/out/acknowledgements",
            None,
        ),
        (
            "healthcheck",
            json!({"sinks": {"out": {
                "type": "test_basic", "inputs": [], "healthcheck": null
            }}}),
            "/sinks/out/healthcheck",
            None,
        ),
        #[cfg(feature = "sinks-nats")]
        (
            "JetStream",
            json!({"sinks": {"out": {
                "type": "nats", "inputs": [], "encoding": {"codec": "json"},
                "url": "nats://127.0.0.1:4222", "subject": "events", "jetstream": null
            }}}),
            "/sinks/out/jetstream",
            None,
        ),
        #[cfg(feature = "sources-opentelemetry")]
        (
            "source acknowledgements",
            json!({"sources": {"in": {
                "type": "opentelemetry", "grpc": {"address": "127.0.0.1:4317"},
                "http": {"address": "127.0.0.1:4318"}, "acknowledgements": null
            }}}),
            "/sources/in/acknowledgements",
            Some(&["enabled"][..]),
        ),
        #[cfg(feature = "sources-opentelemetry")]
        (
            "OTLP decoding",
            json!({"sources": {"in": {
                "type": "opentelemetry", "grpc": {"address": "127.0.0.1:4317"},
                "http": {"address": "127.0.0.1:4318"}, "use_otlp_decoding": null
            }}}),
            "/sources/in/use_otlp_decoding",
            Some(&["logs", "metrics", "traces"][..]),
        ),
        #[cfg(feature = "sources-datadog_agent")]
        (
            "Datadog source acknowledgements",
            json!({"sources": {"in": {
                "type": "datadog_agent", "address": "127.0.0.1:8080", "acknowledgements": null
            }}}),
            "/sources/in/acknowledgements",
            Some(&["enabled"][..]),
        ),
        #[cfg(feature = "sources-splunk_hec")]
        (
            "Splunk source acknowledgements",
            json!({"sources": {"in": {
                "type": "splunk_hec", "acknowledgements": null
            }}}),
            "/sources/in/acknowledgements",
            None,
        ),
    ];
    for (name, template, pointer, legacy_fields) in cases {
        assert_shorthand_matches_schema(&schema, name, &template, pointer, legacy_fields);
    }
}

fn assert_shorthand_matches_schema(
    schema: &Value,
    name: &str,
    template: &Value,
    pointer: &str,
    legacy_fields: Option<&[&str]>,
) {
    for enabled in [false, true] {
        let mut input = template.clone();
        *input.pointer_mut(pointer).unwrap() = Value::Bool(enabled);
        let mut object_input = input.clone();
        *object_input.pointer_mut(pointer).unwrap() = Value::Object(
            legacy_fields
                .unwrap_or(&["enabled"])
                .iter()
                .map(|field| ((*field).to_owned(), Value::Bool(enabled)))
                .collect(),
        );
        let object: ConfigBuilder = serde_json::from_value(object_input.clone())
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        ValueCoercer::new(schema)
            .coerce(&mut object_input)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        if pointer == "/sinks/out/acknowledgements" {
            assert_eq!(
                object.sinks[&ComponentKey::from("out")]
                    .inner
                    .acknowledgements()
                    .enabled(),
                enabled,
                "{name}"
            );
        }
        if legacy_fields.is_none() {
            for invalid in [input.clone(), {
                let mut sequence = input.clone();
                *sequence.pointer_mut(pointer).unwrap() = json!([enabled]);
                sequence
            }] {
                assert!(
                    serde_json::from_value::<ConfigBuilder>(invalid.clone()).is_err(),
                    "deserialization accepted {name}: {invalid}"
                );
                assert!(
                    ValueCoercer::new(schema)
                        .coerce(&mut invalid.clone())
                        .is_err(),
                    "schema accepted {name}: {invalid}"
                );
            }
            continue;
        }

        let shorthand: ConfigBuilder =
            serde_json::from_value(input.clone()).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(
            serde_json::to_value(shorthand).unwrap(),
            serde_json::to_value(object).unwrap(),
            "{name}"
        );

        let mut coerced = input.clone();
        ValueCoercer::new(schema)
            .coerce(&mut coerced)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(coerced, input, "{name}");
    }
}
