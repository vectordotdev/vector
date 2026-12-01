//! Exercise ignored-field diagnostics through the real component schemas and configuration loader.

#![cfg(all(
    feature = "sources-file",
    feature = "sources-http_server",
    feature = "sinks-http"
))]

use std::io::{Read as _, Seek as _, SeekFrom};

use indoc::indoc;
use serde_json::{Value, json};

use super::*;
use tracing_subscriber::{Layer as _, layer::SubscriberExt as _};

use crate::config::{
    ConfigBuilder, ConfigPath, Format,
    loading::{ComponentHint, ConfigBuilderLoader},
};

const CONFIG: &str = indoc! {r#"
    sources:
      files:
        type: file
        include: ["/tmp/vector-ignored-fields/*.log"]
        fingerprinting:
          strategy: device_and_inode
          ignored_header_bytes: 0
          unknown_option: 42
      http:
        type: http_server
        address: "127.0.0.1:18080"
        auth:
          strategy: bearer
          token: "BEARER_SECRET"
          username: "UNUSED_USERNAME"
          password: "UNUSED_PASSWORD"
    sinks:
      out:
        type: http
        inputs: [files, http]
        uri: "http://127.0.0.1:18081/"
        encoding:
          codec: json
        buffer:
          max_events: 100
        request:
          retry_atempts: 3
          headers:
            X-Token: "HEADER_SECRET"
"#};

#[test]
fn supported_defaults_aliases_and_maps_do_not_warn() {
    const CONFIG: &str = indoc! {r#"
        timezone: local
        sources:
          files:
            type: file
            include: ["/tmp/vector-ignored-fields/*.log"]
            fingerprinting:
              strategy: checksum
              ignored_header_bytes: 0
          http:
            type: http_server
            address: "127.0.0.1:18080"
            auth:
              username: alice
              password: "BASIC_SECRET"
        sinks:
          out:
            type: http
            inputs: [files, http]
            uri: "http://127.0.0.1:18081/"
            encoding:
              codec: json
            request:
              retry_attempts: 3
              headers:
                X-Token: "HEADER_SECRET"
    "#};
    assert_config_matches_oracle(CONFIG);
    let builder = ConfigBuilderLoader::default()
        .interpolate_env(false)
        .load_from_input(CONFIG.as_bytes(), Format::Yaml)
        .unwrap();
    let (_, warnings) = builder.build_with_warnings().unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
}

fn load_directory(files: &[(&str, &str)]) -> ConfigBuilder {
    let directory = tempfile::tempdir().unwrap();
    for (path, contents) in files {
        let path = directory.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }
    // Also cover component-directory hints using exactly the same input maps.
    for (path, contents) in files {
        let kind = path.split('/').next().unwrap();
        let name = std::path::Path::new(path)
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap();
        let component: Value = serde_yaml::from_str(contents).unwrap();
        let value = json!({kind: {name: component}});
        assert_matches_oracle(&value);
        let hint = match kind {
            "sources" => ComponentHint::Source,
            "transforms" => ComponentHint::Transform,
            "sinks" => ComponentHint::Sink,
            _ => panic!("unexpected component kind"),
        };
        assert_eq!(
            find(value[kind].as_object().unwrap(), Some(hint)),
            ignored_paths(&build_schema(component_filter(&value)).unwrap(), &value)
        );
    }
    ConfigBuilderLoader::default()
        .interpolate_env(false)
        .load_from_paths(&[ConfigPath::Dir(directory.path().to_owned())])
        .unwrap()
}

fn ignored_field_paths(builder: ConfigBuilder) -> Vec<String> {
    let (_, warnings) = builder.build_with_warnings().unwrap();
    let mut paths: Vec<_> = warnings
        .iter()
        .filter_map(|warning| {
            let (path, _) = warning
                .strip_prefix("DEPRECATED: Configuration field `")?
                .split_once('`')?;
            Some(path.to_owned())
        })
        .collect();
    paths.sort();
    paths
}

#[test]
fn ignored_field_is_reported_among_several_component_types() {
    const FILES: &str = indoc! {r#"
        type: file
        include: ["/tmp/vector-ignored-fields/*.log"]
    "#};
    const HTTP: &str = indoc! {r#"
        type: http_server
        address: "127.0.0.1:18080"
        auth:
          strategy: bearer
          token: "BEARER_SECRET"
          username: "UNUSED_USERNAME"
    "#};
    const OUT: &str = indoc! {r#"
        type: http
        inputs: [files, http]
        uri: "http://127.0.0.1:18081/"
        encoding:
          codec: json
    "#};
    let root = format!(
        "sources:\n  files:\n{}  http:\n{}sinks:\n  out:\n{}",
        indent(FILES),
        indent(HTTP),
        indent(OUT)
    );
    assert_config_matches_oracle(&root);
    let from_root = ConfigBuilderLoader::default()
        .interpolate_env(false)
        .load_from_input(root.as_bytes(), Format::Yaml)
        .unwrap();
    // Each component directory is checked as one map holding every type configured in it.
    let from_directory = load_directory(&[
        ("sources/files.yaml", FILES),
        ("sources/http.yaml", HTTP),
        ("sinks/out.yaml", OUT),
    ]);
    for builder in [from_root, from_directory] {
        assert_eq!(
            ignored_field_paths(builder),
            ["/sources/http/auth/username"]
        );
    }
}

#[cfg(feature = "transforms-filter")]
#[test]
fn ignored_fields_are_reported_for_each_component_kind() {
    const CONFIG: &str = indoc! {r#"
        sources:
          files:
            type: file
            include: ["/tmp/vector-ignored-fields/*.log"]
            fingerprinting:
              strategy: device_and_inode
              unknown_option: 42
        transforms:
          keep:
            type: filter
            inputs: [files]
            condition:
              type: vrl
              source: '.keep == true'
              unknown_option: 42
        sinks:
          out:
            type: http
            inputs: [keep]
            uri: "http://127.0.0.1:18081/"
            encoding:
              codec: json
            request:
              retry_atempts: 3
    "#};
    assert_config_matches_oracle(CONFIG);
    let builder = ConfigBuilderLoader::default()
        .interpolate_env(false)
        .load_from_input(CONFIG.as_bytes(), Format::Yaml)
        .unwrap();
    assert_eq!(
        ignored_field_paths(builder),
        [
            "/sinks/out/request/retry_atempts",
            "/sources/files/fingerprinting/unknown_option",
            "/transforms/keep/condition/unknown_option",
        ]
    );
}

fn indent(component: &str) -> String {
    component
        .lines()
        .flat_map(|line| ["    ", line, "\n"])
        .collect()
}

fn with_logs<T>(f: impl FnOnce() -> T) -> (T, String) {
    let mut buffer = tempfile::tempfile().unwrap();
    let formatter = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .without_time()
        .with_writer(buffer.try_clone().unwrap());
    let subscriber = tracing_subscriber::registry().with(
        tracing_limit::RateLimitedLayer::new(formatter)
            .with_default_limit(60)
            .with_filter(tracing_subscriber::filter::LevelFilter::WARN),
    );
    let result = tracing::subscriber::with_default(subscriber, f);
    let mut logs = String::new();
    buffer.seek(SeekFrom::Start(0)).unwrap();
    buffer.read_to_string(&mut logs).unwrap();
    (result, logs)
}

#[test]
fn loading_warns_without_changing_values_or_flooding_logs() {
    let load = |input: &str| {
        assert_config_matches_oracle(input);
        let expected: ConfigBuilder = serde_yaml::from_str(input).unwrap();
        assert_config_matches_oracle(CONFIG);
        let builder = ConfigBuilderLoader::default()
            .interpolate_env(false)
            .load_from_input(input.as_bytes(), Format::Yaml)
            .unwrap();
        assert_eq!(
            serde_json::to_value(&builder).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        builder.build().unwrap();
    };
    let updated = CONFIG.replace("retry_atempts", "timeout_sec");
    let ((), logs) = with_logs(|| {
        for _ in 0..5 {
            load(CONFIG);
        }
        load(&updated);
        load(&updated);
    });
    assert_eq!(logs.matches("DEPRECATED:").count(), 10, "{logs}");
    for (path, count) in [
        ("/sinks/out/request/retry_atempts", 1),
        ("/sinks/out/request/timeout_sec", 1),
        ("/sources/files/fingerprinting/ignored_header_bytes", 2),
        ("/sources/files/fingerprinting/unknown_option", 2),
        ("/sources/http/auth/password", 2),
        ("/sources/http/auth/username", 2),
    ] {
        assert_eq!(logs.matches(path).count(), count, "{logs}");
    }
    for secret in [
        "BEARER_SECRET",
        "UNUSED_USERNAME",
        "UNUSED_PASSWORD",
        "HEADER_SECRET",
    ] {
        assert!(
            !logs.contains(secret),
            "a configuration value appeared in the warning"
        );
    }
}

#[test]
fn invalid_configurations_keep_their_error_without_deprecation_warnings() {
    const CONFIG: &str = indoc! {r#"
        sources:
          http:
            type: http_server
            address: "127.0.0.1:18080"
            auth:
              strategy: bearer
              username: alice
    "#};
    assert_config_matches_oracle(CONFIG);
    let (result, logs) = with_logs(|| {
        ConfigBuilderLoader::default()
            .interpolate_env(false)
            .load_from_input(CONFIG.as_bytes(), Format::Yaml)
    });
    let errors = result.unwrap_err();
    assert!(
        errors
            .iter()
            .any(|error| error.contains("sources.http.auth")),
        "{errors:?}"
    );
    assert!(!logs.contains("DEPRECATED:"), "{logs}");
}

// Keep the original annotation algorithm as an independent oracle. jsonschema is test-only.
fn jsonschema_ignored_paths(schema: &Value, value: &Value) -> Vec<String> {
    let validator = jsonschema::validator_for(schema).expect("prepared schema compiles");
    let evaluation = validator.evaluate(value);
    if !evaluation.flag().valid {
        // Serde remains authoritative. A schema mismatch is not evidence that a field is unused.
        debug!(
            "Skipped ignored-field diagnostics because the configuration did not match its input schema."
        );
        return Vec::new();
    }

    let mut objects: BTreeMap<String, ObjectFields> = BTreeMap::new();
    let mut ignored = BTreeSet::new();
    for annotation in evaluation.iter_annotations() {
        let path = annotation.instance_location.as_str();
        let annotations = annotation.annotations.value();
        if annotations.get(IGNORED_FIELD) == Some(&Value::Bool(true)) {
            ignored.insert(path.to_owned());
        }
        let object = objects.entry(path.to_owned()).or_default();
        object.closed |= annotations.get(CLOSED_OBJECT) == Some(&Value::Bool(true));
        object.open |= annotations.get(OPEN_OBJECT) == Some(&Value::Bool(true));
        if matches!(
            annotation.schema_location.rsplit('/').next(),
            Some("properties" | "patternProperties" | "additionalProperties")
        ) && let Some(names) = annotations.as_array()
        {
            object
                .evaluated
                .extend(names.iter().filter_map(Value::as_str).map(str::to_owned));
        }
    }

    for (path, fields) in objects {
        if fields.closed
            && !fields.open
            && let Some(object) = value.pointer(&path).and_then(Value::as_object)
        {
            for name in object
                .keys()
                .filter(|name| !fields.evaluated.contains(*name))
            {
                let escaped = name.replace('~', "~0").replace('/', "~1");
                ignored.insert(format!("{path}/{escaped}"));
            }
        }
    }
    ignored.into_iter().collect()
}

fn assert_config_matches_oracle(input: &str) {
    let value: Value = serde_yaml::from_str(input).unwrap();
    assert_matches_oracle(&value);
}

fn assert_matches_oracle(value: &Value) {
    use vector_config::schema::generate_root_schema;

    let mut full = serde_json::to_value(generate_root_schema::<ConfigBuilder>().unwrap()).unwrap();
    prepare_schema(&mut full);
    let filtered = build_schema(component_filter(value)).unwrap();
    let native = find(value.as_object().unwrap(), None);
    for schema in [&full, &filtered] {
        assert_eq!(native, jsonschema_ignored_paths(schema, value), "{value:#}");
        assert_eq!(native, ignored_paths(schema, value), "{value:#}");
    }
}

#[test]
fn example_configurations_match_jsonschema() {
    let examples = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/examples");
    let mut checked = 0;
    for path in glob::glob(examples.join("**/*").to_str().unwrap()).unwrap() {
        let path = path.unwrap();
        if !path.is_file() {
            continue;
        }
        let Ok(format @ (Format::Yaml | Format::Toml)) = Format::from_path(&path) else {
            continue;
        };
        let input = std::fs::read_to_string(path).unwrap();
        if ConfigBuilderLoader::default()
            .interpolate_env(false)
            .load_from_input(input.as_bytes(), format)
            .is_err()
        {
            // Examples can use components absent from this build or require environment variables.
            continue;
        }
        let value: Value = crate::config::format::deserialize(&input, format).unwrap();
        assert_matches_oracle(&value);
        checked += 1;
    }
    assert!(checked > 0, "no loadable example configurations exercised");
}

#[test]
fn nested_unknown_keys_are_escaped_and_aliases_are_recognized() {
    let input = CONFIG.replace("codec: json", "codec: json\n      ignored/~option: true");
    let value: Value = serde_yaml::from_str(&input).unwrap();
    assert_matches_oracle(&value);
    assert!(
        find(value.as_object().unwrap(), None)
            .contains(&"/sinks/out/encoding/ignored~1~0option".to_owned())
    );

    // fingerprinting is a Serde alias for fingerprint; headers is an arbitrary map.
    let value = json!({
        "sources": {"files": {"type": "file", "include": ["/tmp/*.log"],
            "fingerprinting": {"strategy": "checksum", "ignored_header_bytes": 0}}},
        "sinks": {"out": {"type": "http", "inputs": ["files"], "uri": "http://localhost/",
            "encoding": {"codec": "json"}, "request": {"headers": {"arbitrary/~header": "ok"}}}}
    });
    assert_matches_oracle(&value);
    assert_eq!(find(value.as_object().unwrap(), None), Vec::<String>::new());
}

#[test]
fn wrong_type_skips_all_diagnostics() {
    let value = json!({"sources": {"files": {"type": "file", "include": 42, "ignored": true}}});
    assert_matches_oracle(&value);
    assert_eq!(find(value.as_object().unwrap(), None), Vec::<String>::new());
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "Keep the JSON Schema oracle corpus together"
)]
fn prepared_keyword_semantics_match_jsonschema() {
    let cases = [
        (
            json!({"anyOf": [
                {"properties": {"a": true}, "additionalProperties": false},
                {"properties": {"b": true}, "additionalProperties": false},
                {"properties": {"discarded": true}, "required": ["missing"], "additionalProperties": true}
            ]}),
            json!({"a": 1, "b": 2, "discarded": 3}),
            vec!["/discarded"],
        ),
        (
            json!({"allOf": [{"properties": {"a": true}, "additionalProperties": false},
            {"additionalProperties": true}]}),
            json!({"a": 1, "open": 2}),
            vec![],
        ),
        (
            json!({"properties": {"fixed": true}, "patternProperties": {"match": {"type": "integer"}},
            "additionalProperties": false}),
            json!({"fixed": null, "a-match-b": 1.0, "other": 2}),
            vec!["/other"],
        ),
        (
            json!({"additionalProperties": {"properties": {"a": true}, "additionalProperties": false}}),
            json!({"map/~key": {"a": 1, "ignored/~key": 2}}),
            vec!["/map~1~0key/ignored~1~0key"],
        ),
        (
            json!({"if": {"required": ["a"], "properties": {"a": true}},
            "then": {"properties": {"b": true}}, "else": {"properties": {"c": true}},
            "additionalProperties": false}),
            json!({"a": 1, "b": 2, "c": 3}),
            vec!["/c"],
        ),
        (
            json!({"if": {"required": ["missing"], "additionalProperties": true},
            "then": false, "else": {"properties": {"c": true}}, "additionalProperties": false}),
            json!({"c": 3, "ignored": 4}),
            vec!["/ignored"],
        ),
        (
            json!({"not": {"required": ["missing"], "additionalProperties": true},
            "additionalProperties": false}),
            json!({"ignored": 1}),
            vec!["/ignored"],
        ),
        (
            json!({"propertyNames": {"not": {"const": "bad"}}, "dependentSchemas": {
            "a": {"properties": {"a": true, "b": true}}, "absent": false},
            "additionalProperties": false}),
            json!({"a": 1, "b": 2, "c": 3}),
            vec!["/c"],
        ),
        (
            json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "prefixItems": [true],
            "items": {"properties": {"a": true}, "additionalProperties": false}, "contains": {"type": "integer"}}),
            json!([1, {"a": 2, "b": 3}]),
            vec!["/1/b"],
        ),
        (
            json!({"$schema": "http://json-schema.org/draft-07/schema#", "items": [true, {"properties": {"a": true}, "additionalProperties": false}],
            "additionalItems": {"type": "integer"}}),
            json!([1, {"a": 2, "c": 3}, 4]),
            vec!["/1/c"],
        ),
        (
            json!({"definitions": {"generic<T>": {"properties": {"a": true}, "additionalProperties": false}},
            "$ref": "#/definitions/generic<T>"}),
            json!({"a": 1, "b": 2}),
            vec!["/b"],
        ),
        (
            json!({"$defs": {"slash/~": {"properties": {"a": true}, "additionalProperties": false}},
            "$ref": "#/$defs/slash~1~0"}),
            json!({"a": 1, "b": 2}),
            vec!["/b"],
        ),
        (
            json!({"properties": {"ignored": {"x-vector-ignored-field": true, "type": "string"}}}),
            json!({"ignored": 42}),
            vec![],
        ),
        (
            json!({"type": ["null", "object"], "properties": {"ignored": {"x-vector-ignored-field": true}}}),
            json!({"ignored": 42}),
            vec!["/ignored"],
        ),
        (json!({"contains": false}), json!([1]), vec![]),
        (
            json!({"propertyNames": {"not": {"const": "bad"}}, "additionalProperties": false}),
            json!({"bad": 1}),
            vec![],
        ),
        (
            json!({"allOf": [{"x-vector-ignored-field": true}, false]}),
            json!({"a": 1}),
            vec![],
        ),
        (
            json!({"not": true, "x-vector-ignored-field": true}),
            json!(1),
            vec![],
        ),
        (json!(true), json!({"anything": 1}), vec![]),
        (json!(false), json!({"anything": 1}), vec![]),
    ];
    for (mut schema, value, expected) in cases {
        prepare_schema(&mut schema);
        let native = ignored_paths(&schema, &value);
        assert_eq!(
            native,
            jsonschema_ignored_paths(&schema, &value),
            "{schema:#}: {value:#}"
        );
        assert_eq!(native, expected, "{schema:#}: {value:#}");
        let oracle = jsonschema::validator_for(&schema).unwrap();
        assert_eq!(
            Evaluator::new(&schema)
                .evaluate(&schema, &value, "")
                .is_some(),
            oracle.is_valid(&value)
        );
    }
}

#[test]
fn numeric_equality_matches_jsonschema() {
    let values = [
        json!(1),
        json!(1.0),
        json!(-1),
        json!(-1.0),
        json!(0),
        json!(-0.0),
        json!(1.5),
        json!(9_007_199_254_740_993_u64),
        json!(9_007_199_254_740_992.0),
        json!(i64::MIN),
        json!(i64::MAX),
        json!(u64::MAX),
        json!(18_446_744_073_709_551_616.0),
        json!([1, {"a": 2}]),
        json!([1.0, {"a": 2.0}]),
    ];
    for expected in &values {
        for value in &values {
            for schema in [json!({"const": expected}), json!({"enum": [expected]})] {
                let valid = Evaluator::new(&schema)
                    .evaluate(&schema, value, "")
                    .is_some();
                assert_eq!(
                    valid,
                    jsonschema::validator_for(&schema).unwrap().is_valid(value),
                    "{schema}: {value}"
                );
            }
        }
    }
}

#[test]
fn malformed_references_and_recursive_schemas_are_bounded() {
    for schema in [
        json!({"$ref": "#/definitions/missing"}),
        json!({"$ref": "https://vector.invalid/remote"}),
    ] {
        assert!(
            Evaluator::new(&schema)
                .evaluate(&schema, &json!({}), "")
                .is_none()
        );
    }
    let schema = json!({"definitions": {"loop": {"$ref": "#/definitions/loop"}}, "$ref": "#/definitions/loop"});
    assert!(
        Evaluator::new(&schema)
            .evaluate(&schema, &json!({}), "")
            .is_some()
    );
    let schema = json!({"patternProperties": {"[": false}});
    assert!(
        Evaluator::new(&schema)
            .evaluate(&schema, &json!({"anything": 1}), "")
            .is_some()
    );
}

#[test]
fn tuple_additional_items_are_evaluated() {
    let mut schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "items": [true],
        "additionalItems": {"properties": {"a": true}, "additionalProperties": false}
    });
    prepare_schema(&mut schema);
    // jsonschema 0.49.9 omits child annotations for additionalItems; check traversal directly.
    let value = json!([1, {"a": 2, "ignored": 3}]);
    assert_eq!(ignored_paths(&schema, &value), ["/1/ignored"]);
    let schema = json!({"items": [true], "additionalItems": false});
    assert!(
        Evaluator::new(&schema)
            .evaluate(&schema, &json!([1, 2]), "")
            .is_none()
    );
}
