#![deny(missing_docs)]

use chrono::{DateTime, Utc};
use lookup::{PathPrefix, lookup_v2::ConfigValuePath};
use ordered_float::NotNan;
use serde::{Deserialize, Deserializer};
use vector_config::configurable_component;
use vector_core::{
    event::{Event, LogEvent, MaybeAsLogMut, util::log::all_fields},
    schema::meaning,
    serde::is_default,
};
use vrl::{
    path::OwnedValuePath,
    value::{ObjectMap, Value},
};

/// Transformations to prepare an event for serialization.
#[configurable_component(no_deser)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Transformer {
    /// List of fields that are included in the encoded event.
    #[serde(default, skip_serializing_if = "is_default")]
    only_fields: Option<Vec<ConfigValuePath>>,

    /// List of fields that are excluded from the encoded event.
    #[serde(default, skip_serializing_if = "is_default")]
    except_fields: Option<Vec<ConfigValuePath>>,

    /// Format used for timestamp fields.
    #[serde(default, skip_serializing_if = "is_default")]
    timestamp_format: Option<TimestampFormat>,
}

impl<'de> Deserialize<'de> for Transformer {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct TransformerInner {
            #[serde(default)]
            only_fields: Option<Vec<OwnedValuePath>>,
            #[serde(default)]
            except_fields: Option<Vec<OwnedValuePath>>,
            #[serde(default)]
            timestamp_format: Option<TimestampFormat>,
        }

        let inner: TransformerInner = Deserialize::deserialize(deserializer)?;
        Self::new(
            inner
                .only_fields
                .map(|v| v.iter().map(|p| ConfigValuePath(p.clone())).collect()),
            inner
                .except_fields
                .map(|v| v.iter().map(|p| ConfigValuePath(p.clone())).collect()),
            inner.timestamp_format,
        )
        .map_err(serde::de::Error::custom)
    }
}

impl Transformer {
    /// Creates a new `Transformer`.
    ///
    /// # Errors
    ///
    /// Returns an error if `only_fields` and `except_fields` are not mutually exclusive, i.e. they
    /// share at least one field path.
    pub fn new(
        only_fields: Option<Vec<ConfigValuePath>>,
        except_fields: Option<Vec<ConfigValuePath>>,
        timestamp_format: Option<TimestampFormat>,
    ) -> vector_common::Result<Self> {
        Self::validate_fields(only_fields.as_ref(), except_fields.as_ref())?;

        Ok(Self {
            only_fields,
            except_fields,
            timestamp_format,
        })
    }

    /// Get the `Transformer`'s `only_fields`.
    #[cfg(any(test, feature = "test"))]
    #[must_use]
    pub const fn only_fields(&self) -> &Option<Vec<ConfigValuePath>> {
        &self.only_fields
    }

    /// Get the `Transformer`'s `except_fields`.
    #[must_use]
    pub const fn except_fields(&self) -> &Option<Vec<ConfigValuePath>> {
        &self.except_fields
    }

    /// Get the `Transformer`'s `timestamp_format`.
    #[must_use]
    pub const fn timestamp_format(&self) -> &Option<TimestampFormat> {
        &self.timestamp_format
    }

    /// Check if `except_fields` and `only_fields` items are mutually exclusive.
    ///
    /// If an error is returned, the entire encoding configuration should be considered inoperable.
    fn validate_fields(
        only_fields: Option<&Vec<ConfigValuePath>>,
        except_fields: Option<&Vec<ConfigValuePath>>,
    ) -> vector_common::Result<()> {
        if let (Some(only_fields), Some(except_fields)) = (only_fields, except_fields)
            && except_fields
                .iter()
                .any(|f| only_fields.iter().any(|v| v == f))
        {
            return Err("`except_fields` and `only_fields` should be mutually exclusive.".into());
        }
        Ok(())
    }

    /// Prepare an event for serialization by the given transformation rules.
    pub fn transform(&self, event: &mut Event) {
        // Rules are currently applied to logs only.
        if let Some(log) = event.maybe_as_log_mut() {
            // Ordering in here should not matter.
            self.apply_except_fields(log);
            self.apply_only_fields(log);
            self.apply_timestamp_format(log);
        }
    }

    fn apply_only_fields(&self, log: &mut LogEvent) {
        if let Some(only_fields) = self.only_fields.as_ref() {
            let mut old_value = std::mem::replace(log.value_mut(), Value::Object(ObjectMap::new()));

            for field in only_fields {
                if let Some(value) = old_value.remove(field, true) {
                    log.insert((PathPrefix::Event, field), value);
                }
            }

            // We may need the service field to apply tags to emitted metrics after the log message has been pruned. If there
            // is a service meaning, we move this value to `dropped_fields` in the metadata.
            // If the field is still in the new log message after pruning it will have been removed from `old_value` above.
            let service_path = log
                .metadata()
                .schema_definition()
                .meaning_path(meaning::SERVICE);
            if let Some(service_path) = service_path {
                let mut new_log = LogEvent::from(old_value);
                if let Some(service) = new_log.remove(service_path) {
                    log.metadata_mut()
                        .add_dropped_field(meaning::SERVICE.into(), service);
                }
            }
        }
    }

    fn apply_except_fields(&self, log: &mut LogEvent) {
        if let Some(except_fields) = self.except_fields.as_ref() {
            for field in except_fields {
                let value_path = &field.0;
                let value = log.remove((PathPrefix::Event, value_path));

                let service_path = log
                    .metadata()
                    .schema_definition()
                    .meaning_path(meaning::SERVICE);
                // If we are removing the service field we need to store this in a `dropped_fields` list as we may need to
                // refer to this later when emitting metrics.
                if let (Some(v), Some(service_path)) = (value, service_path)
                    && service_path.path == *value_path
                {
                    log.metadata_mut()
                        .add_dropped_field(meaning::SERVICE.into(), v);
                }
            }
        }
    }

    fn format_timestamps<F, T>(log: &mut LogEvent, extract: F)
    where
        F: Fn(&DateTime<Utc>) -> T,
        T: Into<Value>,
    {
        if let Some(fields) = log.as_map() {
            let mut unix_timestamps = Vec::new();
            for (k, ts) in all_fields(fields).timestamps() {
                unix_timestamps.push((k, extract(ts).into()));
            }
            for (k, v) in unix_timestamps {
                log.parse_path_and_insert(k, v)
                    .expect("timestamp fields must allow insertion");
            }
        } else {
            // root is not an object
            let timestamp = if let Value::Timestamp(ts) = log.value() {
                Some(extract(ts))
            } else {
                None
            };
            if let Some(ts) = timestamp {
                log.insert(&vrl::path::OwnedTargetPath::event_root(), ts.into());
            }
        }
    }

    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::cast_precision_loss,
        reason = "Preserve the existing floating-point representation of numeric values."
    )]
    fn apply_timestamp_format(&self, log: &mut LogEvent) {
        if let Some(timestamp_format) = self.timestamp_format.as_ref() {
            match timestamp_format {
                TimestampFormat::Unix => Self::format_timestamps(log, chrono::DateTime::timestamp),
                TimestampFormat::UnixMs => {
                    Self::format_timestamps(log, chrono::DateTime::timestamp_millis);
                }
                TimestampFormat::UnixUs => {
                    Self::format_timestamps(log, chrono::DateTime::timestamp_micros);
                }
                TimestampFormat::UnixNs => Self::format_timestamps(log, |ts| {
                    ts.timestamp_nanos_opt().expect("Timestamp out of range")
                }),
                TimestampFormat::UnixFloat => Self::format_timestamps(log, |ts| {
                    NotNan::new(ts.timestamp_micros() as f64 / 1e6)
                        .expect("this division will never produce a NaN")
                }),
                // RFC3339 is the default serialization of a timestamp.
                TimestampFormat::Rfc3339 => (),
            }
        }
    }

    /// Set the `except_fields` value.
    ///
    /// # Errors
    ///
    /// Returns an error if the new `except_fields` are not mutually exclusive with `only_fields`,
    /// i.e. they share at least one field path.
    #[cfg(any(test, feature = "test"))]
    pub fn set_except_fields(
        &mut self,
        except_fields: Option<Vec<ConfigValuePath>>,
    ) -> vector_common::Result<()> {
        Self::validate_fields(self.only_fields.as_ref(), except_fields.as_ref())?;
        self.except_fields = except_fields;
        Ok(())
    }
}

#[configurable_component]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
/// The format in which a timestamp should be represented.
pub enum TimestampFormat {
    /// Represent the timestamp as a Unix timestamp.
    Unix,

    /// Represent the timestamp as a RFC 3339 timestamp.
    Rfc3339,

    /// Represent the timestamp as a Unix timestamp in milliseconds.
    UnixMs,

    /// Represent the timestamp as a Unix timestamp in microseconds.
    UnixUs,

    /// Represent the timestamp as a Unix timestamp in nanoseconds.
    UnixNs,

    /// Represent the timestamp as a Unix timestamp in floating point.
    UnixFloat,
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use indoc::indoc;
    use lookup::{event_path, path::parse_target_path};
    use vector_core::{
        config::{LogNamespace, log_schema},
        schema,
    };
    use vrl::{btreemap, value::Kind};

    use super::*;

    #[test]
    fn serialize() {
        let string =
            r#"{"only_fields":["a.b[0]"],"except_fields":["ignore_me"],"timestamp_format":"unix"}"#;

        let transformer = serde_json::from_str::<Transformer>(string).unwrap();

        let serialized = serde_json::to_string(&transformer).unwrap();

        assert_eq!(string, serialized);
    }

    #[test]
    fn serialize_empty() {
        let string = "{}";

        let transformer = serde_json::from_str::<Transformer>(string).unwrap();

        let serialized = serde_json::to_string(&transformer).unwrap();

        assert_eq!(string, serialized);
    }

    #[test]
    fn deserialize_and_transform_except() {
        let transformer: Transformer =
            toml::from_str(r#"except_fields = ["a.b.c", "b", "c[0].y", "d.z", "e"]"#).unwrap();
        let mut log = LogEvent::default();
        {
            log.insert(event_path!("a"), 1);
            log.insert(event_path!("a", "b"), 1);
            log.insert(event_path!("a", "b", "c"), 1);
            log.insert(event_path!("a", "b", "d"), 1);
            log.insert(event_path!("b", 0isize), 1);
            log.insert(event_path!("b", 1isize, "x"), 1);
            log.insert(event_path!("c", 0isize, "x"), 1);
            log.insert(event_path!("c", 0isize, "y"), 1);
            log.insert(event_path!("d", "z"), 1);
            log.insert(event_path!("e", "a"), 1);
            log.insert(event_path!("e", "b"), 1);
        }
        let mut event = Event::from(log);
        transformer.transform(&mut event);
        assert!(!event.as_mut_log().contains(event_path!("a", "b", "c")));
        assert!(!event.as_mut_log().contains(event_path!("b")));
        assert!(!event.as_mut_log().contains(event_path!("b", 1isize, "x")));
        assert!(!event.as_mut_log().contains(event_path!("c", 0isize, "y")));
        assert!(!event.as_mut_log().contains(event_path!("d", "z")));
        assert!(!event.as_mut_log().contains(event_path!("e", "a")));

        assert!(event.as_mut_log().contains(event_path!("a", "b", "d")));
        assert!(event.as_mut_log().contains(event_path!("c", 0isize, "x")));
    }

    #[test]
    fn deserialize_and_transform_only() {
        let transformer: Transformer =
            toml::from_str(r#"only_fields = ["a.b.c", "b", "c[0].y", "\"g.z\""]"#).unwrap();
        let mut log = LogEvent::default();
        {
            log.insert(event_path!("a"), 1);
            log.insert(event_path!("a", "b"), 1);
            log.insert(event_path!("a", "b", "c"), 1);
            log.insert(event_path!("a", "b", "d"), 1);
            log.insert(event_path!("b", 0isize), 1);
            log.insert(event_path!("b", 1isize, "x"), 1);
            log.insert(event_path!("c", 0isize, "x"), 1);
            log.insert(event_path!("c", 0isize, "y"), 1);
            log.insert(event_path!("d", "y"), 1);
            log.insert(event_path!("d", "z"), 1);
            log.insert(event_path!("e", 0isize), 1);
            log.insert(event_path!("e", 1isize), 1);
            log.insert(event_path!("f.z"), 1);
            log.insert(event_path!("g.z"), 1);
            log.insert(event_path!("h"), BTreeMap::new());
            log.insert(event_path!("i"), Vec::<Value>::new());
        }
        let mut event = Event::from(log);
        transformer.transform(&mut event);
        assert!(event.as_mut_log().contains(event_path!("a", "b", "c")));
        assert!(event.as_mut_log().contains(event_path!("b")));
        assert!(event.as_mut_log().contains(event_path!("b", 1isize, "x")));
        assert!(event.as_mut_log().contains(event_path!("c", 0isize, "y")));
        assert!(event.as_mut_log().contains(event_path!("g.z")));

        assert!(!event.as_mut_log().contains(event_path!("a", "b", "d")));
        assert!(!event.as_mut_log().contains(event_path!("c", 0isize, "x")));
        assert!(!event.as_mut_log().contains(event_path!("d")));
        assert!(!event.as_mut_log().contains(event_path!("e")));
        assert!(!event.as_mut_log().contains(event_path!("f")));
        assert!(!event.as_mut_log().contains(event_path!("h")));
        assert!(!event.as_mut_log().contains(event_path!("i")));
    }

    #[test]
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::cast_precision_loss,
        reason = "Preserve the existing floating-point representation of numeric values."
    )]
    fn deserialize_and_transform_timestamp() {
        let mut base = Event::Log(LogEvent::from("Demo"));
        let timestamp = base
            .as_mut_log()
            .get((PathPrefix::Event, log_schema().timestamp_key().unwrap()))
            .unwrap()
            .clone();
        let timestamp = timestamp.as_timestamp().unwrap();
        base.as_mut_log()
            .insert(event_path!("another"), Value::Timestamp(*timestamp));

        let cases = [
            ("unix", Value::from(timestamp.timestamp())),
            ("unix_ms", Value::from(timestamp.timestamp_millis())),
            ("unix_us", Value::from(timestamp.timestamp_micros())),
            (
                "unix_ns",
                Value::from(timestamp.timestamp_nanos_opt().unwrap()),
            ),
            (
                "unix_float",
                Value::from(timestamp.timestamp_micros() as f64 / 1e6),
            ),
        ];
        for (fmt, expected) in cases {
            let config: String = format!(r#"timestamp_format = "{fmt}""#);
            let transformer: Transformer = toml::from_str(&config).unwrap();
            let mut event = base.clone();
            transformer.transform(&mut event);
            let log = event.as_mut_log();

            for actual in [
                // original key
                log.get((PathPrefix::Event, log_schema().timestamp_key().unwrap()))
                    .unwrap(),
                // second key
                log.get(event_path!("another")).unwrap(),
            ] {
                // type matches
                assert_eq!(expected.kind_str(), actual.kind_str());
                // value matches
                assert_eq!(&expected, actual);
            }
        }
    }

    #[test]
    fn formats_nested_timestamps_without_changing_other_fields() {
        let ts = DateTime::from_timestamp(42, 123_000_000).unwrap();
        let mut log = LogEvent::default();
        log.insert(
            event_path!("a.b", "items"),
            Value::Array(vec![Value::from("keep"), Value::Timestamp(ts)]),
        );
        log.insert(event_path!("other"), "untouched");
        log.insert(lookup::metadata_path!("received"), Value::Timestamp(ts));
        let mut expected = log.clone();
        expected.insert(event_path!("a.b", "items", 1), 42_123);

        let mut event = Event::Log(log);
        let transformer = Transformer::new(None, None, Some(TimestampFormat::UnixMs)).unwrap();
        transformer.transform(&mut event);
        assert_eq!(event.as_log().value(), expected.value());
        assert_eq!(
            event.as_log().metadata().value(),
            expected.metadata().value()
        );
    }

    #[test]
    fn exclusivity_violation() {
        let config: std::result::Result<Transformer, _> = toml::from_str(indoc! {r#"
            except_fields = ["Doop"]
            only_fields = ["Doop"]
        "#});
        assert!(config.is_err());
    }

    #[test]
    fn deny_unknown_fields() {
        // We're only checking this explicitly because of our custom deserializer arrangement to
        // make it possible to throw the exclusivity error during deserialization, to ensure that we
        // enforce this on the top-level `Transformer` type even though it has to be applied at the
        // intermediate deserialization stage, on `TransformerInner`.
        let config: std::result::Result<Transformer, _> = toml::from_str(indoc! {r#"
            onlyfields = ["Doop"]
        "#});
        assert!(config.is_err());
    }

    #[test]
    fn only_fields_with_service() {
        let transformer: Transformer = toml::from_str(r#"only_fields = ["message"]"#).unwrap();
        let mut log = LogEvent::default();
        {
            log.insert(event_path!("message"), 1);
            log.insert(event_path!("thing", "service"), "carrot");
        }

        let schema = schema::Definition::new_with_default_metadata(
            Kind::object(btreemap! {
                "thing" => Kind::object(btreemap! {
                    "service" => Kind::bytes(),
                }),
            }),
            [LogNamespace::Vector],
        );

        let schema = schema.with_meaning(parse_target_path("thing.service").unwrap(), "service");

        let mut event = Event::from(log);

        event
            .metadata_mut()
            .set_schema_definition(&Arc::new(schema));

        transformer.transform(&mut event);
        assert!(event.as_mut_log().contains(event_path!("message")));

        // Event no longer contains the service field.
        assert!(!event.as_mut_log().contains(event_path!("thing", "service")));

        // But we can still get the service by meaning.
        assert_eq!(
            &Value::from("carrot"),
            event.as_log().get_by_meaning("service").unwrap()
        );
    }

    #[test]
    fn except_fields_with_service() {
        let transformer: Transformer =
            toml::from_str(r#"except_fields = ["thing.service"]"#).unwrap();
        let mut log = LogEvent::default();
        {
            log.insert(event_path!("message"), 1);
            log.insert(event_path!("thing", "service"), "carrot");
        }

        let schema = schema::Definition::new_with_default_metadata(
            Kind::object(btreemap! {
                "thing" => Kind::object(btreemap! {
                    "service" => Kind::bytes(),
                }),
            }),
            [LogNamespace::Vector],
        );

        let schema = schema.with_meaning(parse_target_path("thing.service").unwrap(), "service");

        let mut event = Event::from(log);

        event
            .metadata_mut()
            .set_schema_definition(&Arc::new(schema));

        transformer.transform(&mut event);
        assert!(event.as_mut_log().contains(event_path!("message")));

        // Event no longer contains the service field.
        assert!(!event.as_mut_log().contains(event_path!("thing", "service")));

        // But we can still get the service by meaning.
        assert_eq!(
            &Value::from("carrot"),
            event.as_log().get_by_meaning("service").unwrap()
        );
    }
}
