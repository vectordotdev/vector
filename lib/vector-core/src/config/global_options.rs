use std::{fs::DirBuilder, path::PathBuf, time::Duration};

use snafu::{ResultExt, Snafu};
use vector_common::TimeZone;
use vector_config::{configurable_component, impl_generate_config_from_default};

use super::{
    super::default_data_dir, AcknowledgementsConfig, LogSchema, Telemetry,
    metrics_expiration::PerMetricSetExpiration, proxy::ProxyConfig,
};

#[expect(
    clippy::ref_option,
    reason = "we have to follow the serde calling convention"
)]
fn is_default_buffer_utilization_ewma_half_life_seconds(value: &Option<f64>) -> bool {
    value.is_none_or(|seconds| {
        seconds == vector_buffers::topology::channel::DEFAULT_EWMA_HALF_LIFE_SECONDS
    })
}

/// Idle time, in seconds, after which internal metrics expire when neither `expire_metrics_secs`
/// nor the deprecated `expire_metrics` is set.
const DEFAULT_EXPIRE_METRICS_SECS: f64 = 300.0;

#[derive(Debug, Snafu)]
pub(crate) enum DataDirError {
    #[snafu(display("data_dir option required, but not given here or globally"))]
    MissingDataDir,
    #[snafu(display("data_dir {:?} does not exist", data_dir))]
    DoesNotExist { data_dir: PathBuf },
    #[snafu(display("data_dir {:?} is not writable", data_dir))]
    NotWritable { data_dir: PathBuf },
    #[snafu(display(
        "Could not create subdirectory {:?} inside of data dir {:?}: {}",
        subdir,
        data_dir,
        source
    ))]
    CouldNotCreate {
        subdir: PathBuf,
        data_dir: PathBuf,
        source: std::io::Error,
    },
}

/// Specifies the wildcard matching mode, relaxed allows configurations where wildcard doesn not match any existing inputs
#[configurable_component]
#[derive(Clone, Debug, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum WildcardMatching {
    /// Strict matching (must match at least one existing input)
    #[default]
    Strict,

    /// Relaxed matching (must match 0 or more inputs)
    Relaxed,
}

/// Controls what happens to a sink with a disk buffer when it is removed during a configuration
/// reload.
#[configurable_component]
#[derive(Clone, Debug, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RemovedDiskBufferBehavior {
    /// Leave the removed sink running in the background until its disk buffer is empty or Vector
    /// shuts down.
    ///
    /// While the detached sink is draining, it continues to hold the disk buffer lock, so a
    /// subsequent reload cannot add a new sink with the same component ID and disk buffer until
    /// draining finishes.
    #[default]
    DrainInBackground,

    /// Stop reading unread records from the disk buffer, finish draining any in-memory buffer
    /// stage and in-flight requests, persist acknowledgements, and release the disk buffer lock
    /// before completing the reload.
    ///
    /// Unread records remain on disk and are not delivered unless a sink with the same component
    /// ID and disk buffer is added back later.
    ///
    /// Configuration reload waits for the removed sink to finish in-flight requests before
    /// proceeding, so a sink retrying against an unreachable destination can delay or block the
    /// reload.
    Stop,
}

/// Global configuration options.
//
// If this is modified, make sure those changes are reflected in the `ConfigBuilder::append`
// function!
#[configurable_component]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GlobalOptions {
    /// The directory used for persisting Vector state data.
    ///
    /// This is the directory where Vector will store any state data, such as disk buffers, file
    /// checkpoints, and more.
    ///
    /// Vector must have write permissions to this directory.
    #[serde(default = "crate::default_data_dir")]
    pub data_dir: Option<PathBuf>,

    /// Set wildcard matching mode for inputs
    ///
    /// Setting this to "relaxed" allows configurations with wildcards that do not match any inputs
    /// to be accepted without causing an error.
    #[serde(skip_serializing_if = "crate::serde::is_default")]
    pub wildcard_matching: Option<WildcardMatching>,

    /// Default log schema for all events.
    ///
    /// This is used if a component does not have its own specific log schema. All events use a log
    /// schema, whether or not the default is used, to assign event fields on incoming events.
    #[serde(default, skip_serializing_if = "crate::serde::is_default")]
    #[configurable(metadata(
        docs::warnings = "These settings are ignored when `schema.log_namespace` is set to `true`."
    ))]
    pub log_schema: LogSchema,

    /// Telemetry options.
    ///
    /// Determines whether `source` and `service` tags should be emitted with the
    /// `component_sent_*` and `component_received_*` events.
    #[serde(default, skip_serializing_if = "crate::serde::is_default")]
    pub telemetry: Telemetry,

    /// The name of the time zone to apply to timestamp conversions that do not contain an explicit time zone.
    ///
    /// The time zone name may be any name in the [TZ database][tzdb] or `local` to indicate system
    /// local time.
    ///
    /// Note that in Vector/VRL all timestamps are represented in UTC.
    ///
    /// [tzdb]: https://en.wikipedia.org/wiki/List_of_tz_database_time_zones
    #[serde(default, skip_serializing_if = "crate::serde::is_default")]
    pub timezone: Option<TimeZone>,

    #[serde(default, skip_serializing_if = "crate::serde::is_default")]
    pub proxy: ProxyConfig,

    /// Controls how acknowledgements are handled for all sinks by default.
    ///
    /// See [End-to-end Acknowledgements][e2e_acks] for more information on how Vector handles event
    /// acknowledgement.
    ///
    /// [e2e_acks]: https://vector.dev/docs/architecture/end-to-end-acknowledgements/
    #[serde(
        default,
        deserialize_with = "crate::serde::object_only",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub acknowledgements: AcknowledgementsConfig,

    /// The amount of time, in seconds, that internal metrics will persist after having not been
    /// updated before they expire and are removed.
    ///
    /// Deprecated: use `expire_metrics_secs` instead
    #[configurable(deprecated)]
    #[serde(default, skip_serializing_if = "crate::serde::is_default")]
    #[configurable(metadata(docs::hidden))]
    pub expire_metrics: Option<Duration>,

    /// The amount of time, in seconds, that internal metrics will persist after having not been
    /// updated before they expire and are removed.
    ///
    /// Set this to a value larger than your `internal_metrics` scrape interval (default 5 minutes)
    /// so metrics live long enough to be emitted and captured.
    #[serde(skip_serializing_if = "crate::serde::is_default")]
    pub expire_metrics_secs: Option<f64>,

    /// This allows configuring different expiration intervals for different metric sets.
    /// By default this is empty and any metric not matched by one of these sets will use
    /// the global default value, defined using `expire_metrics_secs`.
    #[serde(skip_serializing_if = "crate::serde::is_default")]
    pub expire_metrics_per_metric_set: Option<Vec<PerMetricSetExpiration>>,

    /// The half-life, in seconds, for the exponential weighted moving average (EWMA) of source
    /// and transform buffer utilization metrics.
    ///
    /// This controls how quickly the `*_buffer_utilization_mean` gauges respond to new
    /// observations. Longer half-lives retain more of the previous value, leading to slower
    /// adjustments.
    ///
    /// - Lower values (< 1): Metrics update quickly but may be volatile
    /// - Default (5): Balanced between responsiveness and stability
    /// - Higher values (> 5): Smooth, stable metrics that update slowly
    ///
    /// Adjust based on whether you need fast detection of buffer issues (lower)
    /// or want to see sustained trends without noise (higher).
    ///
    /// Must be greater than 0.
    #[serde(skip_serializing_if = "is_default_buffer_utilization_ewma_half_life_seconds")]
    #[configurable(validation(range(min = 0.0)))]
    pub buffer_utilization_ewma_half_life_seconds: Option<f64>,

    /// The alpha value for the exponential weighted moving average (EWMA) of transform latency
    /// metrics.
    ///
    /// This controls how quickly the `component_latency_mean_seconds` gauge responds to new
    /// observations. Values closer to 1.0 retain more of the previous value, leading to slower
    /// adjustments. The default value of 0.9 is equivalent to a "half life" of 6-7 measurements.
    ///
    /// Must be between 0 and 1 exclusively (0 < alpha < 1).
    #[serde(default, skip_serializing_if = "crate::serde::is_default")]
    #[configurable(validation(range(min = 0.0, max = 1.0)))]
    pub latency_ewma_alpha: Option<f64>,

    /// The interval, in seconds, at which the internal metrics cache for VRL is refreshed.
    /// This must be set to be able to access metrics in VRL functions.
    ///
    /// Higher values lead to stale metric values from `get_vector_metric`,
    /// `find_vector_metrics`, and `aggregate_vector_metrics` functions.
    #[serde(default, skip_serializing_if = "crate::serde::is_default")]
    pub metrics_storage_refresh_period: Option<f64>,

    /// Controls what happens to a sink with a disk buffer when it is removed during a configuration
    /// reload.
    ///
    /// Defaults to `drain_in_background`, which detaches the removed sink so it finishes draining
    /// its disk buffer asynchronously. Setting this to `stop` stops reading unread disk records,
    /// finishes draining any in-memory buffer stage and in-flight requests, persists progress, and
    /// releases the disk buffer lock during the reload.
    #[serde(skip_serializing_if = "crate::serde::is_default")]
    pub removed_disk_buffer_behavior: Option<RemovedDiskBufferBehavior>,
}

impl_generate_config_from_default!(GlobalOptions);

impl GlobalOptions {
    /// Resolve the `data_dir` option in either the global or local config, and
    /// validate that it exists and is writable.
    ///
    /// # Errors
    ///
    /// Function will error if it is unable to make data directory.
    pub fn resolve_and_validate_data_dir(
        &self,
        local_data_dir: Option<&PathBuf>,
    ) -> crate::Result<PathBuf> {
        let data_dir = local_data_dir
            .or(self.data_dir.as_ref())
            .ok_or(DataDirError::MissingDataDir)
            .map_err(Box::new)?
            .clone();
        if !data_dir.exists() {
            return Err(DataDirError::DoesNotExist { data_dir }.into());
        }
        let readonly =
            std::fs::metadata(&data_dir).map_or(true, |meta| meta.permissions().readonly());
        if readonly {
            return Err(DataDirError::NotWritable { data_dir }.into());
        }
        Ok(data_dir)
    }

    /// Resolve the `data_dir` option using `resolve_and_validate_data_dir` and
    /// then ensure a named subdirectory exists.
    ///
    /// # Errors
    ///
    /// Function will error if it is unable to make data subdirectory.
    pub fn resolve_and_make_data_subdir(
        &self,
        local: Option<&PathBuf>,
        subdir: &str,
    ) -> crate::Result<PathBuf> {
        let data_dir = self.resolve_and_validate_data_dir(local)?;

        let mut data_subdir = data_dir.clone();
        data_subdir.push(subdir);

        DirBuilder::new()
            .recursive(true)
            .create(&data_subdir)
            .with_context(|_| CouldNotCreateSnafu { subdir, data_dir })?;
        Ok(data_subdir)
    }

    /// Returns the idle time, in seconds, after which internal metrics expire, or `None` when
    /// they never expire.
    ///
    /// `expire_metrics_secs` takes precedence over the deprecated `expire_metrics`. Topology
    /// startup rejects configs that set both.
    pub fn effective_expire_metrics_secs(&self) -> Option<f64> {
        let secs = match (self.expire_metrics_secs, self.expire_metrics) {
            (Some(secs), _) => secs,
            (None, Some(duration)) => duration.as_secs_f64(),
            (None, None) => DEFAULT_EXPIRE_METRICS_SECS,
        };
        if secs < 0.0 { None } else { Some(secs) }
    }

    /// Merge a second global configuration into self, and return the new merged data.
    ///
    /// # Errors
    ///
    /// Returns a list of textual errors if there is a merge conflict between the two global
    /// configs.
    pub fn merge(&self, with: Self) -> Result<Self, Vec<String>> {
        let mut errors = Vec::new();

        if conflicts(
            self.wildcard_matching.as_ref(),
            with.wildcard_matching.as_ref(),
        ) {
            errors.push("conflicting values for 'wildcard_matching' found".to_owned());
        }

        if conflicts(self.proxy.http.as_ref(), with.proxy.http.as_ref()) {
            errors.push("conflicting values for 'proxy.http' found".to_owned());
        }

        if conflicts(self.proxy.https.as_ref(), with.proxy.https.as_ref()) {
            errors.push("conflicting values for 'proxy.https' found".to_owned());
        }

        if !self.proxy.no_proxy.is_empty() && !with.proxy.no_proxy.is_empty() {
            errors.push("conflicting values for 'proxy.no_proxy' found".to_owned());
        }

        if conflicts(self.timezone.as_ref(), with.timezone.as_ref()) {
            errors.push("conflicting values for 'timezone' found".to_owned());
        }

        if conflicts(
            self.acknowledgements.enabled.as_ref(),
            with.acknowledgements.enabled.as_ref(),
        ) {
            errors.push("conflicting values for 'acknowledgements' found".to_owned());
        }

        if conflicts(self.expire_metrics.as_ref(), with.expire_metrics.as_ref()) {
            errors.push("conflicting values for 'expire_metrics' found".to_owned());
        }

        if conflicts(
            self.expire_metrics_secs.as_ref(),
            with.expire_metrics_secs.as_ref(),
        ) {
            errors.push("conflicting values for 'expire_metrics_secs' found".to_owned());
        }

        if conflicts(
            self.removed_disk_buffer_behavior.as_ref(),
            with.removed_disk_buffer_behavior.as_ref(),
        ) {
            errors.push("conflicting values for 'removed_disk_buffer_behavior' found".to_owned());
        }

        let data_dir = if self.data_dir.is_none() || self.data_dir == default_data_dir() {
            with.data_dir
        } else if with.data_dir != default_data_dir() && self.data_dir != with.data_dir {
            // If two configs both set 'data_dir' and have conflicting values
            // we consider this an error.
            errors.push("conflicting values for 'data_dir' found".to_owned());
            None
        } else {
            self.data_dir.clone()
        };

        // If the user has multiple config files, we must *merge* log schemas
        // until we meet a conflict, then we are allowed to error.
        let mut log_schema = self.log_schema.clone();
        if let Err(merge_errors) = log_schema.merge(&with.log_schema) {
            errors.extend(merge_errors);
        }

        let mut telemetry = self.telemetry.clone();
        telemetry.merge(&with.telemetry);

        let merged_expire_metrics_per_metric_set = match (
            &self.expire_metrics_per_metric_set,
            &with.expire_metrics_per_metric_set,
        ) {
            (Some(a), Some(b)) => Some(a.iter().chain(b).cloned().collect()),
            (Some(a), None) => Some(a.clone()),
            (None, Some(b)) => Some(b.clone()),
            (None, None) => None,
        };

        if errors.is_empty() {
            Ok(Self {
                data_dir,
                wildcard_matching: self.wildcard_matching.or(with.wildcard_matching),
                log_schema,
                telemetry,
                acknowledgements: self.acknowledgements.merge_default(&with.acknowledgements),
                timezone: self.timezone.or(with.timezone),
                proxy: self.proxy.merge(&with.proxy),
                expire_metrics: self.expire_metrics.or(with.expire_metrics),
                expire_metrics_secs: self.expire_metrics_secs.or(with.expire_metrics_secs),
                expire_metrics_per_metric_set: merged_expire_metrics_per_metric_set,
                buffer_utilization_ewma_half_life_seconds: self
                    .buffer_utilization_ewma_half_life_seconds
                    .or(with.buffer_utilization_ewma_half_life_seconds),
                latency_ewma_alpha: self.latency_ewma_alpha.or(with.latency_ewma_alpha),
                metrics_storage_refresh_period: self
                    .metrics_storage_refresh_period
                    .or(with.metrics_storage_refresh_period),
                removed_disk_buffer_behavior: self
                    .removed_disk_buffer_behavior
                    .or(with.removed_disk_buffer_behavior),
            })
        } else {
            Err(errors)
        }
    }

    /// Get the configured time zone, using "local" time if none is set.
    pub fn timezone(&self) -> TimeZone {
        self.timezone.unwrap_or(TimeZone::Local)
    }

    /// Get the configured behavior for removed disk-buffered sinks, using `drain_in_background` if
    /// none is set.
    #[must_use]
    pub fn removed_disk_buffer_behavior(&self) -> RemovedDiskBufferBehavior {
        self.removed_disk_buffer_behavior.unwrap_or_default()
    }

    /// Returns a list of top-level field names that differ between two [`GlobalOptions`] values.
    ///
    /// This function performs a shallow comparison by serializing both configs to JSON
    /// and comparing their top-level keys.
    ///
    /// Useful for logging which global fields changed during config reload attempts.
    ///
    /// # Errors
    ///
    /// Returns a [`serde_json::Error`] if either of the [`GlobalOptions`] values
    /// cannot be serialized into a JSON object. This is unlikely under normal usage,
    /// but may occur if serialization fails due to unexpected data structures or changes
    /// in the type definition.
    pub fn diff(&self, other: &Self) -> Result<Vec<String>, serde_json::Error> {
        let old_value = serde_json::to_value(self)?;
        let new_value = serde_json::to_value(other)?;

        let serde_json::Value::Object(old_map) = old_value else {
            return Ok(vec![]);
        };
        let serde_json::Value::Object(new_map) = new_value else {
            return Ok(vec![]);
        };

        Ok(old_map
            .iter()
            .filter_map(|(k, v_old)| match new_map.get(k) {
                Some(v_new) if v_new != v_old => Some(k.clone()),
                _ => None,
            })
            .collect())
    }
}

fn conflicts<T: PartialEq>(this: Option<&T>, that: Option<&T>) -> bool {
    matches!((this, that), (Some(this), Some(that)) if this != that)
}

#[cfg(test)]
mod tests {
    use std::fmt::Debug;

    use chrono_tz::Tz;

    use super::*;

    #[test]
    fn merges_data_dir() {
        let merge = |a, b| merge("data_dir", a, b, |result| result.data_dir);

        assert_eq!(merge(None, None), Ok(default_data_dir()));
        assert_eq!(merge(Some("/test1"), None), Ok(Some("/test1".into())));
        assert_eq!(merge(None, Some("/test2")), Ok(Some("/test2".into())));
        assert_eq!(
            merge(Some("/test3"), Some("/test3")),
            Ok(Some("/test3".into()))
        );
        assert_eq!(
            merge(Some("/test4"), Some("/test5")),
            Err(vec!["conflicting values for 'data_dir' found".into()])
        );
    }

    #[test]
    fn merges_timezones() {
        let merge = |a, b| merge("timezone", a, b, |result| result.timezone());

        assert_eq!(merge(None, None), Ok(TimeZone::Local));
        assert_eq!(merge(Some("local"), None), Ok(TimeZone::Local));
        assert_eq!(merge(None, Some("local")), Ok(TimeZone::Local));
        assert_eq!(merge(Some("local"), Some("local")), Ok(TimeZone::Local),);
        assert_eq!(merge(Some("UTC"), None), Ok(TimeZone::Named(Tz::UTC)));
        assert_eq!(
            merge(None, Some("EST5EDT")),
            Ok(TimeZone::Named(Tz::EST5EDT))
        );
        assert_eq!(
            merge(Some("UTC"), Some("UTC")),
            Ok(TimeZone::Named(Tz::UTC))
        );
        assert_eq!(
            merge(Some("CST6CDT"), Some("GMT")),
            Err(vec!["conflicting values for 'timezone' found".into()])
        );
    }

    #[test]
    fn merges_proxy() {
        // We use the `.http` settings as a proxy for the other settings, as they are all compared
        // for equality above.
        let merge = |a, b| merge("proxy.http", a, b, |result| result.proxy.http);

        assert_eq!(merge(None, None), Ok(None));
        assert_eq!(merge(Some("test1"), None), Ok(Some("test1".into())));
        assert_eq!(merge(None, Some("test2")), Ok(Some("test2".into())));
        assert_eq!(
            merge(Some("test3"), Some("test3")),
            Ok(Some("test3".into()))
        );
        assert_eq!(
            merge(Some("test4"), Some("test5")),
            Err(vec!["conflicting values for 'proxy.http' found".into()])
        );
    }

    #[test]
    fn merges_acknowledgements() {
        let merge = |a, b| {
            merge("acknowledgements.enabled", a, b, |result| {
                result.acknowledgements
            })
        };

        assert_eq!(merge(None, None), Ok(None.into()));
        assert_eq!(merge(Some(false), None), Ok(false.into()));
        assert_eq!(merge(Some(true), None), Ok(true.into()));
        assert_eq!(merge(None, Some(false)), Ok(false.into()));
        assert_eq!(merge(None, Some(true)), Ok(true.into()));
        assert_eq!(merge(Some(false), Some(false)), Ok(false.into()));
        assert_eq!(merge(Some(true), Some(true)), Ok(true.into()));
        assert_eq!(
            merge(Some(false), Some(true)),
            Err(vec![
                "conflicting values for 'acknowledgements' found".into()
            ])
        );
        assert_eq!(
            merge(Some(true), Some(false)),
            Err(vec![
                "conflicting values for 'acknowledgements' found".into()
            ])
        );
    }

    #[test]
    fn merges_expire_metrics() {
        let merge = |a, b| {
            merge("expire_metrics_secs", a, b, |result| {
                result.expire_metrics_secs
            })
        };

        assert_eq!(merge(None, None), Ok(None));
        assert_eq!(merge(Some(1.0), None), Ok(Some(1.0)));
        assert_eq!(merge(None, Some(2.0)), Ok(Some(2.0)));
        assert_eq!(merge(Some(3.0), Some(3.0)), Ok(Some(3.0)));
        assert_eq!(
            merge(Some(4.0), Some(5.0)),
            Err(vec![
                "conflicting values for 'expire_metrics_secs' found".into()
            ])
        );
    }

    #[test]
    fn merges_removed_disk_buffer_behavior() {
        let merge = |a, b| {
            merge("removed_disk_buffer_behavior", a, b, |result| {
                result.removed_disk_buffer_behavior()
            })
        };

        assert_eq!(
            merge(None, None),
            Ok(RemovedDiskBufferBehavior::DrainInBackground)
        );
        assert_eq!(
            merge(Some("drain_in_background"), None),
            Ok(RemovedDiskBufferBehavior::DrainInBackground)
        );
        assert_eq!(
            merge(None, Some("stop")),
            Ok(RemovedDiskBufferBehavior::Stop)
        );
        assert_eq!(
            merge(Some("stop"), Some("stop")),
            Ok(RemovedDiskBufferBehavior::Stop)
        );
        assert_eq!(
            merge(Some("drain_in_background"), Some("stop")),
            Err(vec![
                "conflicting values for 'removed_disk_buffer_behavior' found".into()
            ])
        );
    }

    #[test]
    fn diff_detects_changed_keys() {
        let old = GlobalOptions {
            data_dir: Some(std::path::PathBuf::from("/path1")),
            ..Default::default()
        };
        let new = GlobalOptions {
            data_dir: Some(std::path::PathBuf::from("/path2")),
            ..Default::default()
        };
        assert_eq!(
            old.diff(&new).expect("diff failed"),
            vec!["data_dir".to_string()]
        );
    }

    fn merge<P: Debug, T>(
        name: &str,
        dd1: Option<P>,
        dd2: Option<P>,
        result: impl Fn(GlobalOptions) -> T,
    ) -> Result<T, Vec<String>> {
        // Use TOML parsing to match the behavior of what a user would actually configure.
        make_config(name, dd1)
            .merge(make_config(name, dd2))
            .map(result)
    }

    fn make_config<P: Debug>(name: &str, value: Option<P>) -> GlobalOptions {
        toml::from_str(&value.map_or(String::new(), |value| format!(r"{name} = {value:?}")))
            .unwrap()
    }
}
