#![allow(missing_docs)]
use std::{
    fs::{File, create_dir_all},
    io::Write,
    path::{Path, PathBuf},
};

use clap::Parser;
use colored::Colorize;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Map, Value};
use vector_lib::{
    buffers::BufferConfig,
    config::GlobalOptions,
    configurable::component::{SinkDescription, SourceDescription, TransformDescription},
    default_data_dir,
};

use crate::config::{Format, SinkHealthcheckOptions, format};

mod docs;

use docs::{ComponentKind, ConfigDocs};

#[derive(Parser, Debug)]
#[command(rename_all = "kebab-case")]
pub struct Opts {
    /// Whether to skip the generation of global fields.
    #[arg(short, long)]
    pub(crate) fragment: bool,

    /// Generate expression, e.g. 'stdin/remap,filter/console'
    ///
    /// Three comma-separated lists of sources, transforms and sinks, divided by
    /// forward slashes. If subsequent component types are not needed then
    /// their dividers can be omitted from the expression.
    ///
    /// For example:
    ///
    /// `/filter` prints a `filter` transform.
    ///
    /// `//file,http` prints a `file` and `http` sink.
    ///
    /// `stdin//http` prints a `stdin` source and an `http` sink.
    ///
    /// Generated components are given incremental names (`source1`, `source2`,
    /// etc) which should be replaced in order to provide better context. You
    /// can optionally specify the names of components by prefixing them with
    /// `<name>:`, e.g.:
    ///
    /// `foo:stdin/bar:test_basic/baz:http` prints a `stdin` source called
    /// `foo`, a `test_basic` transform called `bar`, and an `http` sink
    /// called `baz`.
    ///
    /// Vector makes a best attempt at constructing a sensible topology. The
    /// first transform generated will consume from all sources and subsequent
    /// transforms will consume from their predecessor. All sinks will consume
    /// from the last transform or, if none are specified, from all sources. It
    /// is then up to you to restructure the `inputs` of each component to build
    /// the topology you need.
    pub(crate) expression: String,

    /// Generate config as a file
    #[arg(long)]
    pub(crate) file: Option<PathBuf>,

    #[arg(long, default_value = "yaml")]
    pub(crate) format: Format,
}

#[derive(Serialize)]
pub struct SinkOuter {
    pub inputs: Vec<String>,
    #[serde(flatten)]
    pub inner: Value,
    pub healthcheck: SinkHealthcheckOptions,
    pub buffer: BufferConfig,
}

#[derive(Serialize)]
pub struct TransformOuter {
    pub inputs: Vec<String>,
    #[serde(flatten)]
    pub inner: Value,
}

#[derive(Serialize, Default)]
pub struct Config {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sources: Option<IndexMap<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transforms: Option<IndexMap<String, TransformOuter>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sinks: Option<IndexMap<String, SinkOuter>>,
}

#[derive(Serialize, Default)]
struct FullConfig {
    #[serde(flatten)]
    global_options: Option<GlobalOptions>,
    #[serde(flatten)]
    config: Config,
}

pub(crate) fn strip_nulls(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k, strip_nulls(v)))
                .collect(),
        ),
        Value::Array(arr) => Value::Array(arr.into_iter().map(strip_nulls).collect()),
        other => other,
    }
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(clippy::too_many_lines, reason = "Keep command flow")]
#[allow(
    clippy::unnecessary_debug_formatting,
    reason = "Preserve path escaping"
)]
pub(crate) fn generate_example(opts: &Opts) -> Result<String, Vec<String>> {
    let components: Vec<Vec<_>> = opts
        .expression
        .split(['|', '/'])
        .map(|s| {
            s.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .collect();

    let mut config = Config::default();
    let mut docs = ConfigDocs::new(opts.format);

    let mut errs = Vec::new();

    let mut source_names = Vec::new();
    if let Some(source_types) = components.first() {
        let mut sources = IndexMap::new();

        for (i, source_expr) in source_types.iter().enumerate() {
            let (name, source_type) = if let Some(c_index) = source_expr.find(':') {
                if c_index == 0 {
                    errs.push(format!(
                        "failed to generate source '{source_expr}': empty name is not allowed"
                    ));
                    continue;
                }
                let mut chopped_expr = source_expr.clone();
                (
                    chopped_expr.drain(..c_index).collect(),
                    chopped_expr.drain(1..).collect(),
                )
            } else {
                (format!("source{i}"), source_expr.clone())
            };
            source_names.push(name.clone());

            let mut example = match SourceDescription::example(&source_type) {
                Ok(example) => strip_nulls(example),
                Err(err) => {
                    errs.push(format!("failed to generate source '{source_type}': {err}"));
                    Value::Object(Map::new())
                }
            };
            example
                .as_object_mut()
                .expect("examples are always tables")
                .insert("type".to_string(), Value::String(source_type.clone()));
            docs.add_component(ComponentKind::Source, &name, &source_type, &example);

            sources.insert(name, example);
        }

        if !sources.is_empty() {
            config.sources = Some(sources);
        }
    }

    let mut transform_names = Vec::new();
    if let Some(transform_types) = components.get(1) {
        let mut transforms = IndexMap::new();

        for (i, transform_expr) in transform_types.iter().enumerate() {
            let (name, transform_type) = if let Some(c_index) = transform_expr.find(':') {
                if c_index == 0 {
                    errs.push(format!(
                        "failed to generate transform '{transform_expr}': empty name is not allowed"
                    ));
                    continue;
                }
                let mut chopped_expr = transform_expr.clone();
                (
                    chopped_expr.drain(..c_index).collect(),
                    chopped_expr.drain(1..).collect(),
                )
            } else {
                (format!("transform{i}"), transform_expr.clone())
            };
            transform_names.push(name.clone());

            let targets = if i == 0 {
                source_names.clone()
            } else {
                vec![
                    transform_names
                        .get(i - 1)
                        .unwrap_or(&"component-id".to_owned())
                        .to_owned(),
                ]
            };

            let mut example = match TransformDescription::example(&transform_type) {
                Ok(example) => strip_nulls(example),
                Err(err) => {
                    errs.push(format!(
                        "failed to generate transform '{transform_type}': {err}"
                    ));
                    Value::Object(Map::new())
                }
            };
            example
                .as_object_mut()
                .expect("examples are always tables")
                .insert("type".to_string(), Value::String(transform_type.clone()));
            docs.add_component(ComponentKind::Transform, &name, &transform_type, &example);

            transforms.insert(
                name,
                TransformOuter {
                    inputs: targets,
                    inner: example,
                },
            );
        }

        if !transforms.is_empty() {
            config.transforms = Some(transforms);
        }
    }

    if let Some(sink_types) = components.get(2) {
        let mut sinks = IndexMap::new();

        for (i, sink_expr) in sink_types.iter().enumerate() {
            let (name, sink_type) = if let Some(c_index) = sink_expr.find(':') {
                if c_index == 0 {
                    errs.push(format!(
                        "failed to generate sink '{sink_expr}': empty name is not allowed"
                    ));
                    continue;
                }
                let mut chopped_expr = sink_expr.clone();
                (
                    chopped_expr.drain(..c_index).collect(),
                    chopped_expr.drain(1..).collect(),
                )
            } else {
                (format!("sink{i}"), sink_expr.clone())
            };

            let mut example = match SinkDescription::example(&sink_type) {
                Ok(example) => strip_nulls(example),
                Err(err) => {
                    errs.push(format!("failed to generate sink '{sink_type}': {err}"));
                    Value::Object(Map::new())
                }
            };
            example
                .as_object_mut()
                .expect("examples are always tables")
                .insert("type".to_string(), Value::String(sink_type.clone()));
            docs.add_component(ComponentKind::Sink, &name, &sink_type, &example);

            sinks.insert(
                name,
                SinkOuter {
                    inputs: transform_names
                        .last()
                        .map(|s| vec![s.to_owned()])
                        .or_else(|| {
                            if source_names.is_empty() {
                                None
                            } else {
                                Some(source_names.clone())
                            }
                        })
                        .unwrap_or_else(|| vec!["component-id".to_owned()]),
                    buffer: BufferConfig::default(),
                    healthcheck: SinkHealthcheckOptions::default(),
                    inner: example,
                },
            );
        }

        if !sinks.is_empty() {
            config.sinks = Some(sinks);
        }
    }

    if !errs.is_empty() {
        return Err(errs);
    }

    let full_config = FullConfig {
        global_options: if opts.fragment {
            None
        } else {
            Some(GlobalOptions {
                data_dir: default_data_dir(),
                ..Default::default()
            })
        },
        config,
    };

    let builder = match format::serialize(&full_config, opts.format) {
        Ok(v) => docs.annotate(&v, opts.format, !opts.fragment),
        Err(e) => {
            errs.push(format!("failed to marshal sources: {e}"));
            return Err(errs);
        }
    };

    let file = opts.file.as_ref();
    if let Some(path) = file {
        match write_config(path, &builder) {
            #[allow(clippy::print_stdout)]
            Ok(()) => {
                println!(
                    "Config file written to {:?}",
                    file.as_ref().unwrap().join("\n")
                );
            }
            Err(e) => errs.push(format!("failed to write to file: {e}")),
        }
    }

    if errs.is_empty() {
        Ok(builder)
    } else {
        Err(errs)
    }
}

#[must_use]
pub fn cmd(opts: &Opts) -> exitcode::ExitCode {
    match generate_example(opts) {
        Ok(s) => {
            #[allow(clippy::print_stdout)]
            {
                println!("{s}");
            }
            exitcode::OK
        }
        Err(errs) => {
            #[allow(clippy::print_stderr)]
            {
                for error in errs {
                    eprintln!("{}", error.red());
                }
            }
            exitcode::SOFTWARE
        }
    }
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::unnecessary_debug_formatting,
    reason = "Preserve path escaping"
)]
fn write_config(filepath: &Path, body: &str) -> Result<(), crate::Error> {
    if filepath.exists() {
        // If the file exists, we don't want to overwrite, that's just rude.
        Err(format!("{filepath:?} already exists").into())
    } else {
        if let Some(directory) = filepath.parent() {
            create_dir_all(directory)?;
        }
        File::create(filepath)
            .and_then(|mut file| file.write_all(body.as_bytes()))
            .map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::config::ConfigBuilder;

    fn generate_and_deserialize(expression: String, format: Format) {
        let opts = Opts {
            fragment: false,
            expression,
            file: None,
            format,
        };
        let cfg_string = generate_example(&opts).unwrap();
        if let Err(error) = format::deserialize::<ConfigBuilder>(&cfg_string, opts.format) {
            panic!(
                "Failed to generate example for {} with error: {error:?})",
                opts.expression
            );
        }
    }

    #[rstest]
    #[case(Format::Toml)]
    #[case(Format::Json)]
    #[case(Format::Yaml)]
    #[test]
    fn generate_all(#[case] format: Format) {
        for name in SourceDescription::types() {
            generate_and_deserialize(format!("{name}//"), format);
        }

        for name in TransformDescription::types() {
            generate_and_deserialize(format!("/{name}/"), format);
        }

        for name in SinkDescription::types() {
            generate_and_deserialize(format!("//{name}"), format);
        }
    }

    #[cfg(all(feature = "sources-stdin", feature = "sinks-console"))]
    #[test]
    fn generate_configfile() {
        use std::fs;

        use tempfile::tempdir;

        let tempdir = tempdir().expect("Unable to create tempdir for config");
        let filepath = tempdir.path().join("./config.example.toml");
        let opts = Opts {
            fragment: false,
            expression: "stdin/test_basic/console".to_string(),
            file: Some(filepath.clone()),
            format: Format::Toml,
        };

        let cfg = generate_example(&opts);
        let filecontents = fs::read_to_string(
            fs::canonicalize(&filepath).expect("Could not return canonicalized filepath"),
        )
        .expect("Could not read config file");
        fs::remove_file(filepath).expect("Could not cleanup config file!");
        assert_eq!(cfg.unwrap(), filecontents);
    }

    #[cfg(all(feature = "sources-stdin", feature = "sinks-console"))]
    #[test]
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(clippy::too_many_lines, reason = "Keep test scenario")]
    fn generate_basic_toml() {
        let mut opts = Opts {
            fragment: false,
            expression: "stdin/test_basic/console".to_string(),
            file: None,
            format: Format::Toml,
        };

        assert_eq!(
            generate_example(&opts),
            Ok(indoc::indoc! {r#"
                # Vector configuration generated by `vector generate`.
                # Docs: https://vector.dev/docs/reference/configuration/

                # The directory used for persisting Vector state data.
                data_dir = "/var/lib/vector/"

                # Collect logs sent via stdin.
                # Docs: https://vector.dev/docs/reference/configuration/sources/stdin/
                [sources.source0]
                # The maximum buffer size, in bytes, of incoming messages.
                max_length = 102400
                type = "stdin"

                # Configures how events are decoded from raw bytes. Note some decoders can also
                # determine the event output type (log, metric, trace).
                [sources.source0.decoding]
                codec = "bytes"

                # Test (basic)
                # Docs: https://vector.dev/docs/reference/configuration/transforms/test_basic/
                [transforms.transform0]
                # A list of upstream source or transform IDs.
                inputs = ["source0"]
                # Suffix to add to the message of any log event.
                suffix = ""
                # Amount to increase any metric by.
                increase = 0.0
                type = "test_basic"

                # Display observability events in the console, which can be useful for debugging
                # purposes.
                # Docs: https://vector.dev/docs/reference/configuration/sinks/console/
                [sinks.sink0]
                # A list of upstream source or transform IDs.
                inputs = ["transform0"]
                # The standard stream to write to.
                target = "stdout"
                type = "console"

                # Encoding configuration. Configures how events are encoded into raw bytes. The
                # selected encoding also determines which input types (logs, metrics, traces) are
                # supported.
                [sinks.sink0.encoding]
                codec = "json"

                [sinks.sink0.encoding.json]
                pretty = false

                # Healthcheck configuration.
                [sinks.sink0.healthcheck]
                enabled = true

                # Configures the buffering behavior for this sink.
                [sinks.sink0.buffer]
                type = "memory"
                max_events = 500
                when_full = "block"
            "#}
            .to_string())
        );

        opts.expression = "stdin|test_basic|console".to_string();
        assert_eq!(
            generate_example(&opts),
            Ok(indoc::indoc! {r#"
                # Vector configuration generated by `vector generate`.
                # Docs: https://vector.dev/docs/reference/configuration/

                # The directory used for persisting Vector state data.
                data_dir = "/var/lib/vector/"

                # Collect logs sent via stdin.
                # Docs: https://vector.dev/docs/reference/configuration/sources/stdin/
                [sources.source0]
                # The maximum buffer size, in bytes, of incoming messages.
                max_length = 102400
                type = "stdin"

                # Configures how events are decoded from raw bytes. Note some decoders can also
                # determine the event output type (log, metric, trace).
                [sources.source0.decoding]
                codec = "bytes"

                # Test (basic)
                # Docs: https://vector.dev/docs/reference/configuration/transforms/test_basic/
                [transforms.transform0]
                # A list of upstream source or transform IDs.
                inputs = ["source0"]
                # Suffix to add to the message of any log event.
                suffix = ""
                # Amount to increase any metric by.
                increase = 0.0
                type = "test_basic"

                # Display observability events in the console, which can be useful for debugging
                # purposes.
                # Docs: https://vector.dev/docs/reference/configuration/sinks/console/
                [sinks.sink0]
                # A list of upstream source or transform IDs.
                inputs = ["transform0"]
                # The standard stream to write to.
                target = "stdout"
                type = "console"

                # Encoding configuration. Configures how events are encoded into raw bytes. The
                # selected encoding also determines which input types (logs, metrics, traces) are
                # supported.
                [sinks.sink0.encoding]
                codec = "json"

                [sinks.sink0.encoding.json]
                pretty = false

                # Healthcheck configuration.
                [sinks.sink0.healthcheck]
                enabled = true

                # Configures the buffering behavior for this sink.
                [sinks.sink0.buffer]
                type = "memory"
                max_events = 500
                when_full = "block"
            "#}
            .to_string())
        );

        opts.expression = "stdin//console".to_string();
        assert_eq!(
            generate_example(&opts),
            Ok(indoc::indoc! {r#"
                # Vector configuration generated by `vector generate`.
                # Docs: https://vector.dev/docs/reference/configuration/

                # The directory used for persisting Vector state data.
                data_dir = "/var/lib/vector/"

                # Collect logs sent via stdin.
                # Docs: https://vector.dev/docs/reference/configuration/sources/stdin/
                [sources.source0]
                # The maximum buffer size, in bytes, of incoming messages.
                max_length = 102400
                type = "stdin"

                # Configures how events are decoded from raw bytes. Note some decoders can also
                # determine the event output type (log, metric, trace).
                [sources.source0.decoding]
                codec = "bytes"

                # Display observability events in the console, which can be useful for debugging
                # purposes.
                # Docs: https://vector.dev/docs/reference/configuration/sinks/console/
                [sinks.sink0]
                # A list of upstream source or transform IDs.
                inputs = ["source0"]
                # The standard stream to write to.
                target = "stdout"
                type = "console"

                # Encoding configuration. Configures how events are encoded into raw bytes. The
                # selected encoding also determines which input types (logs, metrics, traces) are
                # supported.
                [sinks.sink0.encoding]
                codec = "json"

                [sinks.sink0.encoding.json]
                pretty = false

                # Healthcheck configuration.
                [sinks.sink0.healthcheck]
                enabled = true

                # Configures the buffering behavior for this sink.
                [sinks.sink0.buffer]
                type = "memory"
                max_events = 500
                when_full = "block"
            "#}
            .to_string())
        );

        opts.expression = "//console".to_string();
        assert_eq!(
            generate_example(&opts),
            Ok(indoc::indoc! {r#"
                # Vector configuration generated by `vector generate`.
                # Docs: https://vector.dev/docs/reference/configuration/

                # The directory used for persisting Vector state data.
                data_dir = "/var/lib/vector/"

                # Display observability events in the console, which can be useful for debugging
                # purposes.
                # Docs: https://vector.dev/docs/reference/configuration/sinks/console/
                [sinks.sink0]
                # A list of upstream source or transform IDs.
                inputs = ["component-id"]
                # The standard stream to write to.
                target = "stdout"
                type = "console"

                # Encoding configuration. Configures how events are encoded into raw bytes. The
                # selected encoding also determines which input types (logs, metrics, traces) are
                # supported.
                [sinks.sink0.encoding]
                codec = "json"

                [sinks.sink0.encoding.json]
                pretty = false

                # Healthcheck configuration.
                [sinks.sink0.healthcheck]
                enabled = true

                # Configures the buffering behavior for this sink.
                [sinks.sink0.buffer]
                type = "memory"
                max_events = 500
                when_full = "block"
            "#}
            .to_string())
        );

        opts.expression = "/test_basic,test_basic,test_basic".to_string();
        assert_eq!(
            generate_example(&opts),
            Ok(indoc::indoc! {r#"
                # Vector configuration generated by `vector generate`.
                # Docs: https://vector.dev/docs/reference/configuration/

                # The directory used for persisting Vector state data.
                data_dir = "/var/lib/vector/"

                # Test (basic)
                # Docs: https://vector.dev/docs/reference/configuration/transforms/test_basic/
                [transforms.transform0]
                # A list of upstream source or transform IDs.
                inputs = []
                # Suffix to add to the message of any log event.
                suffix = ""
                # Amount to increase any metric by.
                increase = 0.0
                type = "test_basic"

                # Test (basic)
                # Docs: https://vector.dev/docs/reference/configuration/transforms/test_basic/
                [transforms.transform1]
                # A list of upstream source or transform IDs.
                inputs = ["transform0"]
                # Suffix to add to the message of any log event.
                suffix = ""
                # Amount to increase any metric by.
                increase = 0.0
                type = "test_basic"

                # Test (basic)
                # Docs: https://vector.dev/docs/reference/configuration/transforms/test_basic/
                [transforms.transform2]
                # A list of upstream source or transform IDs.
                inputs = ["transform1"]
                # Suffix to add to the message of any log event.
                suffix = ""
                # Amount to increase any metric by.
                increase = 0.0
                type = "test_basic"
            "#}
            .to_string())
        );

        opts.fragment = true;
        opts.expression = "/test_basic,test_basic,test_basic".to_string();
        assert_eq!(
            generate_example(&opts),
            Ok(indoc::indoc! {r#"
                # Test (basic)
                # Docs: https://vector.dev/docs/reference/configuration/transforms/test_basic/
                [transforms.transform0]
                # A list of upstream source or transform IDs.
                inputs = []
                # Suffix to add to the message of any log event.
                suffix = ""
                # Amount to increase any metric by.
                increase = 0.0
                type = "test_basic"

                # Test (basic)
                # Docs: https://vector.dev/docs/reference/configuration/transforms/test_basic/
                [transforms.transform1]
                # A list of upstream source or transform IDs.
                inputs = ["transform0"]
                # Suffix to add to the message of any log event.
                suffix = ""
                # Amount to increase any metric by.
                increase = 0.0
                type = "test_basic"

                # Test (basic)
                # Docs: https://vector.dev/docs/reference/configuration/transforms/test_basic/
                [transforms.transform2]
                # A list of upstream source or transform IDs.
                inputs = ["transform1"]
                # Suffix to add to the message of any log event.
                suffix = ""
                # Amount to increase any metric by.
                increase = 0.0
                type = "test_basic"
            "#}
            .to_string())
        );
    }

    #[cfg(all(
        feature = "sources-demo_logs",
        feature = "transforms-remap",
        feature = "sinks-console"
    ))]
    #[test]
    fn generate_basic_yaml() {
        let opts = Opts {
            fragment: false,
            expression: "demo_logs/remap/console".to_string(),
            file: None,
            format: Format::Yaml,
        };

        assert_eq!(
            generate_example(&opts).unwrap(),
            indoc::indoc! {r"
            # Vector configuration generated by `vector generate`.
            # Docs: https://vector.dev/docs/reference/configuration/

            # The directory used for persisting Vector state data.
            data_dir: /var/lib/vector/
            sources:
              # Generate fake log events, which can be useful for testing and demos.
              # Docs: https://vector.dev/docs/reference/configuration/sources/demo_logs/
              source0:
                # The amount of time, in seconds, to pause between each batch of output lines.
                interval: 1.0
                # The total number of lines to output.
                count: 9223372036854775807
                # Randomly generated HTTP server logs in JSON format.
                format: json
                # Framing configuration.
                framing:
                  method: bytes
                # Configures how events are decoded from raw bytes. Note some decoders can also
                # determine the event output type (log, metric, trace).
                decoding:
                  codec: bytes
                type: demo_logs
            transforms:
              # Modify your observability data as it passes through your topology using Vector
              # Remap Language (VRL).
              # Docs: https://vector.dev/docs/reference/configuration/transforms/remap/
              transform0:
                # A list of upstream source or transform IDs.
                inputs:
                - source0
                # When set to `single`, metric tag values are exposed as single strings, the same
                # as they were before this config option. Tags with multiple values show the last
                # assigned value, and null values are ignored.
                metric_tag_values: single
                # Drops any event that encounters an error during processing.
                drop_on_error: false
                # Drops any event that is manually aborted during processing.
                drop_on_abort: false
                # Reroutes dropped events to a named output instead of halting processing on them.
                reroute_dropped: false
                # The runtime to use for executing VRL code.
                runtime: ast
                type: remap
            sinks:
              # Display observability events in the console, which can be useful for debugging
              # purposes.
              # Docs: https://vector.dev/docs/reference/configuration/sinks/console/
              sink0:
                # A list of upstream source or transform IDs.
                inputs:
                - transform0
                # The standard stream to write to.
                target: stdout
                # Encoding configuration. Configures how events are encoded into raw bytes. The
                # selected encoding also determines which input types (logs, metrics, traces) are
                # supported.
                encoding:
                  codec: json
                  json:
                    pretty: false
                type: console
                # Healthcheck configuration.
                healthcheck:
                  enabled: true
                  uri: null
                # Configures the buffering behavior for this sink.
                buffer:
                  type: memory
                  max_events: 500
                  when_full: block
            "}
        );
    }

    #[cfg(all(
        feature = "sources-demo_logs",
        feature = "transforms-remap",
        feature = "sinks-console"
    ))]
    #[test]
    fn generate_basic_json() {
        let opts = Opts {
            fragment: false,
            expression: "demo_logs/remap/console".to_string(),
            file: None,
            format: Format::Json,
        };

        assert_eq!(
            generate_example(&opts).unwrap(),
            indoc::indoc! {r#"
            {
              "data_dir": "/var/lib/vector/",
              "sources": {
                "source0": {
                  "interval": 1.0,
                  "count": 9223372036854775807,
                  "format": "json",
                  "framing": {
                    "method": "bytes"
                  },
                  "decoding": {
                    "codec": "bytes"
                  },
                  "type": "demo_logs"
                }
              },
              "transforms": {
                "transform0": {
                  "inputs": [
                    "source0"
                  ],
                  "metric_tag_values": "single",
                  "drop_on_error": false,
                  "drop_on_abort": false,
                  "reroute_dropped": false,
                  "runtime": "ast",
                  "type": "remap"
                }
              },
              "sinks": {
                "sink0": {
                  "inputs": [
                    "transform0"
                  ],
                  "target": "stdout",
                  "encoding": {
                    "codec": "json",
                    "json": {
                      "pretty": false
                    }
                  },
                  "type": "console",
                  "healthcheck": {
                    "enabled": true,
                    "uri": null
                  },
                  "buffer": {
                    "type": "memory",
                    "max_events": 500,
                    "when_full": "block"
                  }
                }
              }
            }"#}
        );
    }
}
