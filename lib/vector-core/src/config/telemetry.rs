use cfg_if::cfg_if;
use vector_common::request_metadata::GroupedCountByteSize;
use vector_config::configurable_component;

cfg_if! {
    // The telemetry code assumes a process wide singleton. When running `cargo test`,
    // multiple threads might try to read/write this global.
    if #[cfg(any(test, feature = "test"))] {
        use std::sync::{Arc, Mutex};

        thread_local! {
            static TELEMETRY: Arc<Mutex<Option<Telemetry>>> = Arc::new(Mutex::new(None));
        }

        /// Test implementation.
        ///
        /// # Panics
        ///
        /// If deny is set, will panic if telemetry has already been set.
        /// Also, panics if the lock is poisoned.
        pub fn init_telemetry(telemetry: Telemetry, deny_if_set: bool) {
            TELEMETRY.with(|tl| {
                let mut tl = tl.lock().expect("telemetry lock poisoned");
                assert!(!(tl.is_some() && deny_if_set), "Couldn't set telemetry");
                *tl = Some(telemetry);
            });
        }

        /// Test implementation.
        ///
        /// # Panics
        ///
        /// If the lock is poisoned.
         pub fn telemetry() -> Telemetry {
            TELEMETRY.with(|tl| {
               let mut tl = tl.lock().expect("telemetry lock poisoned");
                // For non-test code we return `TELEMETRY_DEFAULT`.
                // For test code, we will instantiate a default instance per thread.
                if tl.is_none() {
                    *tl = Some(Telemetry::default());
                }
                tl.clone().unwrap()
            })
        }
    }
    else {
        use std::sync::{LazyLock, OnceLock};

        static TELEMETRY: OnceLock<Telemetry> = OnceLock::new();
        static TELEMETRY_DEFAULT: LazyLock<Telemetry> = LazyLock::new(Telemetry::default);

        /// Loads the telemetry options from configurations and sets the global options.
        /// Once this is done, configurations can be correctly loaded using configured
        /// log schema defaults.
        ///
        /// # Errors
        ///
        /// This function will fail if the `builder` fails.
        ///
        /// # Panics
        ///
        /// If deny is set, will panic if telemetry has already been set.
        pub fn init_telemetry(telemetry: Telemetry, deny_if_set: bool) {
            assert!(
                !(TELEMETRY.set(telemetry).is_err() && deny_if_set),
                "Couldn't set telemetry"
            );
        }

        /// Returns the telemetry configuration options.
        pub fn telemetry() -> &'static Telemetry {
            TELEMETRY.get().unwrap_or(&TELEMETRY_DEFAULT)
        }
    }
}
/// Default aggregation resolution (1 minute) for internal event drop tracking.
pub const DEFAULT_DROP_RESOLUTION_SECS: u64 = 60;

/// Default rolling retention window (15 minutes) for internal event drop tracking.
pub const DEFAULT_DROP_RETENTION_SECS: u64 = 900;

/// Configuration for internal component event drop tracking.
#[configurable_component]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DropTrackingOptions {
    /// Whether internal component event drop tracking is enabled.
    #[serde(default = "default_drop_tracking_enabled")]
    pub enabled: bool,

    /// Aggregation bucket resolution in seconds.
    #[serde(default = "default_drop_resolution_secs")]
    #[configurable(validation(range(min = 1)))]
    pub resolution_secs: u64,

    /// Total rolling retention period in seconds.
    #[serde(default = "default_drop_retention_secs")]
    #[configurable(validation(range(min = 1)))]
    pub retention_secs: u64,
}

impl Default for DropTrackingOptions {
    fn default() -> Self {
        Self {
            enabled: default_drop_tracking_enabled(),
            resolution_secs: default_drop_resolution_secs(),
            retention_secs: default_drop_retention_secs(),
        }
    }
}

const fn default_drop_tracking_enabled() -> bool {
    true
}

const fn default_drop_resolution_secs() -> u64 {
    DEFAULT_DROP_RESOLUTION_SECS
}

const fn default_drop_retention_secs() -> u64 {
    DEFAULT_DROP_RETENTION_SECS
}


/// Sets options for the telemetry that Vector emits.
#[configurable_component]
#[derive(Clone, Debug, Eq, PartialEq, Default)]
#[serde(default)]
pub struct Telemetry {
    pub tags: Tags,
    /// Configuration for internal component event drop tracking.
    #[serde(default, skip_serializing_if = "crate::serde::is_default")]
    pub drop_tracking: DropTrackingOptions,
}

impl Telemetry {
    /// Merge two `Telemetry` instances together.
    ///
    /// # Errors
    ///
    /// Returns an error if both sides set different non-default `drop_tracking` configurations.
    pub fn merge(&mut self, other: &Telemetry) -> Result<(), String> {
        self.tags.emit_service = self.tags.emit_service || other.tags.emit_service;
        self.tags.emit_source = self.tags.emit_source || other.tags.emit_source;

        let default_drop_tracking = DropTrackingOptions::default();
        if self.drop_tracking == other.drop_tracking {
            // Same value on both sides.
        } else if self.drop_tracking == default_drop_tracking {
            self.drop_tracking = other.drop_tracking;
        } else if other.drop_tracking != default_drop_tracking {
            return Err("conflicting values for 'telemetry.drop_tracking' found".to_owned());
        }

        Ok(())
    }

    /// Returns true if any of the tag options are true.
    pub fn has_tags(&self) -> bool {
        self.tags.emit_service || self.tags.emit_source
    }

    pub fn tags(&self) -> &Tags {
        &self.tags
    }

    /// The variant of `GroupedCountByteSize`
    pub fn create_request_count_byte_size(&self) -> GroupedCountByteSize {
        if self.has_tags() {
            GroupedCountByteSize::new_tagged()
        } else {
            GroupedCountByteSize::new_untagged()
        }
    }
}

/// Configures whether to emit certain tags
#[configurable_component]
#[derive(Clone, Debug, Eq, PartialEq, Default)]
#[serde(default)]
pub struct Tags {
    /// True if the `service` tag should be emitted
    /// in the `component_received_*` and `component_sent_*`
    /// telemetry.
    pub emit_service: bool,

    /// True if the `source` tag should be emitted
    /// in the `component_received_*` and `component_sent_*`
    /// telemetry.
    pub emit_source: bool,
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn partial_telemetry() {
        let toml = r"
            emit_source = true
        ";
        toml::from_str::<Telemetry>(toml).unwrap();
    }
}
