use std::{
    any::{Any, TypeId},
    collections::{HashMap, HashSet, hash_map::Entry},
    sync::{Arc, LazyLock},
};

use futures::TryFutureExt;
use indexmap::IndexMap;
use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use vector_lib::{config::ComponentKey, sensitive_string::SensitiveString};

use super::merge::ConfigNode;
use crate::{
    config::loading::{
        deserialize_config_map,
        loader::{ConfigLoader, ConfigScope, LoadMode, ParsedInputs},
        representation::ConfigMap,
    },
    secrets::{RefreshableSecret, SecretBackends, SecretValue},
    signal,
};

// The following regex aims to extract a pair of strings, the first being the secret backend name
// and the second being the secret key. Here are some matching & non-matching examples:
// - "SECRET[backend.secret_name]" will match and capture "backend" and "secret_name"
// - "SECRET[my-backend.secret_name]" will match and capture "my-backend" and "secret_name"
// - "SECRET[backend.secret.name]" will match and capture "backend" and "secret.name"
// - "SECRET[backend..secret.name]" will match and capture "backend" and ".secret.name"
// - "SECRET[backend.path/to/secret]" will match and capture "backend" and "path/to/secret"
// - "SECRET[secret_name]" will not match
// - "SECRET[.secret.name]" will not match
pub static COLLECTOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"SECRET\[([[:word:]\-]+)\.([[:word:].\-/]+)\]").unwrap());

pub(super) fn whole_reference(value: &str) -> Option<&str> {
    let reference = value.strip_prefix("SECRET[")?.strip_suffix(']')?;
    (COLLECTOR.find(value)?.as_str() == value).then_some(reference)
}

pub(super) const SECRET_KEY: &str = "secret";

/// Helper type for specifically deserializing secrets backends.
#[derive(Debug, Default, Deserialize, Serialize)]
pub(crate) struct SecretBackendOuter {
    #[serde(default)]
    pub(crate) secret: IndexMap<ComponentKey, SecretBackends>,
}

#[derive(Default)]
pub(super) struct ResolvedSecrets {
    pub(super) values: HashMap<String, String>,
    refreshable: HashMap<String, RefreshableValue>,
    generation: SecretGeneration,
}

struct RefreshableValue {
    backend: Arc<Mutex<SecretBackends>>,
    key: String,
    initial: SecretValue,
    prepared: HashMap<TypeId, Box<dyn Any + Send + Sync>>,
}

impl ResolvedSecrets {
    pub(super) fn has_refreshable(&self) -> bool {
        !self.refreshable.is_empty()
    }

    pub(super) fn bind_component(
        &mut self,
        node: &ConfigNode,
        signals: &signal::SignalHandler,
        bind: impl FnOnce(&mut SecretBindings<'_>) -> crate::Result<()>,
    ) -> crate::Result<Option<SecretGeneration>> {
        let mut generation = None;
        bind(&mut SecretBindings {
            node: Some(node),
            secrets: self,
            signals,
            generation: &mut generation,
        })?;
        Ok(generation)
    }
}

/// Identifies the backend instances used by a configuration load.
#[derive(Clone, Debug, Default)]
pub(crate) struct SecretGeneration(Arc<()>);

impl PartialEq for SecretGeneration {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Prepares a secret for a consumer. Consumers using the same format and
/// backend key share one prepared secret and refresh worker.
#[doc(hidden)]
pub trait SecretFormat: 'static {
    /// Representation read by the consumer.
    type Value: Clone + Send + Sync + 'static;

    /// Validates and prepares each value retrieved from the backend.
    ///
    /// # Errors
    ///
    /// Returns an error if the consumer cannot use the value.
    fn prepare(value: &SensitiveString) -> crate::Result<Self::Value>;
}

/// Access to refreshable secrets at the component's original config fields.
#[doc(hidden)]
pub struct SecretBindings<'a> {
    node: Option<&'a ConfigNode>,
    secrets: &'a mut ResolvedSecrets,
    signals: &'a signal::SignalHandler,
    generation: &'a mut Option<SecretGeneration>,
}

impl SecretBindings<'_> {
    /// Narrows bindings to a nested configuration field.
    #[must_use]
    pub fn scoped(&mut self, field: &str) -> SecretBindings<'_> {
        SecretBindings {
            node: self.node.and_then(|node| node.get(field)),
            secrets: self.secrets,
            signals: self.signals,
            generation: self.generation,
        }
    }

    /// Binds an exact secret reference when its backend supplied a refresh deadline.
    ///
    /// # Errors
    ///
    /// Returns an error if the initial secret cannot be prepared.
    ///
    /// # Panics
    ///
    /// Panics if the cache contains a prepared value of the wrong type for the format.
    pub fn bind<F: SecretFormat>(
        &mut self,
        path: &[&str],
    ) -> crate::Result<Option<RefreshableSecret<F::Value>>> {
        let reference = self
            .node
            .and_then(|node| path.iter().try_fold(node, |node, field| node.get(field)))
            .and_then(ConfigNode::secret_reference);
        let Some(secret) =
            reference.and_then(|reference| self.secrets.refreshable.get_mut(reference))
        else {
            return Ok(None);
        };

        let prepared = match secret.prepared.entry(TypeId::of::<F>()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(Box::new(RefreshableSecret::new(
                Arc::clone(&secret.backend),
                secret.key.clone(),
                self.signals.clone_tx(),
                &secret.initial,
                F::prepare,
            )?)),
        };
        let prepared = prepared
            .downcast_ref::<RefreshableSecret<F::Value>>()
            .expect("secret format determines the prepared value type");
        *self.generation = Some(self.secrets.generation.clone());
        Ok(Some(prepared.clone()))
    }
}

/// Loader for secrets backends.
#[derive(Debug, Deserialize, Serialize)]
pub struct SecretBackendLoader {
    backends: IndexMap<ComponentKey, SecretBackends>,
    secret_keys: HashMap<String, HashSet<String>>,
    interpolate_env: bool,
}

impl ConfigLoader for SecretBackendLoader {
    const MODE: LoadMode = LoadMode::SecretBackends;

    fn visit_string(&mut self, value: &str) {
        collect_secret_keys(value, &mut self.secret_keys);
    }

    fn merge(&mut self, mut map: ConfigMap, _scope: ConfigScope) -> Result<(), Vec<String>> {
        if let Some(backends) = map.remove(SECRET_KEY) {
            let additional =
                deserialize_config_map::<SecretBackendOuter>(ConfigMap::from_iter([(
                    SECRET_KEY.to_owned(),
                    backends,
                )]))?;
            self.backends.extend(additional.secret);
        }
        Ok(())
    }
}

impl SecretBackendLoader {
    /// Sets whether to interpolate environment variables in the config.
    #[must_use]
    pub const fn interpolate_env(mut self, interpolate: bool) -> Self {
        self.interpolate_env = interpolate;
        self
    }

    /// Loads secret backends and discovers secret references from configuration paths.
    ///
    /// # Errors
    ///
    /// Returns errors encountered while reading, parsing, interpolating, or merging
    /// configuration, or deserializing secret backends.
    pub fn load_from_paths(self, paths: &[super::ConfigPath]) -> Result<Self, Vec<String>> {
        self.load(ParsedInputs::from_paths(paths))
    }

    /// Loads secret backends and discovers secret references from a configuration reader.
    ///
    /// # Errors
    ///
    /// Returns errors encountered while reading, parsing, or interpolating the input,
    /// or deserializing secret backends.
    pub fn load_from_input(
        self,
        input: impl std::io::Read,
        format: super::Format,
    ) -> Result<Self, Vec<String>> {
        self.load(ParsedInputs::from_input(input, format))
    }

    fn load(self, mut inputs: ParsedInputs) -> Result<Self, Vec<String>> {
        inputs.interpolate_environment(self.interpolate_env);
        self.load_prepared(&inputs)
    }

    /// Discovers secrets from the same environment-expanded snapshot used by the builder.
    pub(crate) fn load_prepared(mut self, inputs: &ParsedInputs) -> Result<Self, Vec<String>> {
        inputs.load_into(&mut self)?;
        Ok(self)
    }

    #[cfg(test)]
    pub(crate) async fn retrieve_secrets(
        self,
        signal_handler: &mut signal::SignalHandler,
    ) -> Result<HashMap<String, String>, String> {
        Ok(self.resolve(signal_handler).await?.values)
    }

    pub(super) async fn resolve(
        mut self,
        signal_handler: &signal::SignalHandler,
    ) -> Result<ResolvedSecrets, String> {
        if self.secret_keys.is_empty() {
            debug!(message = "No secret placeholder found, skipping secret resolution.");
            return Ok(ResolvedSecrets::default());
        }

        debug!(message = "Secret placeholders found, retrieving secrets from configured backends.");
        let mut secrets = ResolvedSecrets::default();
        let mut signal_rx = signal_handler.subscribe();

        for (backend_name, keys) in self.secret_keys {
            let mut backend = self
                .backends
                .shift_remove(&ComponentKey::from(backend_name.clone()))
                .ok_or_else(|| {
                    format!(
                        "Backend \"{backend_name}\" is required for secret retrieval but was not found in config."
                    )
                })?;

            debug!(message = "Retrieving secrets from a backend.", backend = ?backend_name, keys = ?keys);
            let backend_secrets = backend
                .retrieve_values(keys, &mut signal_rx)
                .map_err(|e| {
                    format!("Error while retrieving secret from backend \"{backend_name}\": {e}.")
                })
                .await?;

            let backend = Arc::new(Mutex::new(backend));
            for (key, initial) in backend_secrets {
                trace!(message = "Successfully retrieved a secret.", backend = ?backend_name, ?key);
                let reference = format!("{backend_name}.{key}");
                secrets
                    .values
                    .insert(reference.clone(), initial.value.inner().to_owned());
                if initial.refresh_at.is_some() || initial.expires_at.is_some() {
                    secrets.refreshable.insert(
                        reference,
                        RefreshableValue {
                            backend: Arc::clone(&backend),
                            key,
                            initial,
                            prepared: HashMap::new(),
                        },
                    );
                }
            }
        }

        Ok(secrets)
    }
}

impl Default for SecretBackendLoader {
    fn default() -> Self {
        Self {
            backends: IndexMap::new(),
            secret_keys: HashMap::new(),
            interpolate_env: super::env_var_interpolation_enabled(),
        }
    }
}

/// Collects secret references from string leaves in a parsed configuration.
/// Keys are excluded, matching tree-based interpolation.
// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::implicit_hasher,
    reason = "Preserve collection type and API bounds"
)]
pub fn collect_secret_keys_from_map(map: &ConfigMap, keys: &mut HashMap<String, HashSet<String>>) {
    fn visit(value: &serde_json::Value, keys: &mut HashMap<String, HashSet<String>>) {
        match value {
            serde_json::Value::String(string) => collect_secret_keys(string, keys),
            serde_json::Value::Array(values) => {
                for value in values {
                    visit(value, keys);
                }
            }
            serde_json::Value::Object(map) => collect_secret_keys_from_map(map, keys),
            _ => {}
        }
    }
    for value in map.values() {
        visit(value, keys);
    }
}

/// Replaces secret references in string leaves, preserving keys and value types.
///
/// # Errors
///
/// Returns an error message for each `SECRET[backend.key]` reference in a string leaf that has
/// no matching entry in `secrets`.
// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::implicit_hasher,
    reason = "Preserve collection type and API bounds"
)]
pub fn interpolate_config_map_with_secrets(
    map: &ConfigMap,
    secrets: &HashMap<String, String>,
) -> Result<ConfigMap, Vec<String>> {
    super::interpolation::interpolate_config_map(map, secrets, interpolate)
}

fn collect_secret_keys(input: &str, keys: &mut HashMap<String, HashSet<String>>) {
    COLLECTOR.captures_iter(input).for_each(|cap| {
        if let (Some(backend), Some(key)) = (cap.get(1), cap.get(2)) {
            if let Some(keys) = keys.get_mut(backend.as_str()) {
                keys.insert(key.as_str().to_string());
            } else {
                keys.insert(
                    backend.as_str().to_string(),
                    HashSet::from([key.as_str().to_string()]),
                );
            }
        }
    });
}

/// Replaces `SECRET[backend.key]` references in `input` with values from `secrets`.
///
/// # Errors
///
/// Returns an error message for each reference that has no matching entry in `secrets`.
///
/// # Panics
///
/// Panics if a regex match has no overall capture group, which cannot happen in practice.
// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::implicit_hasher,
    reason = "Preserve collection type and API bounds"
)]
pub fn interpolate(input: &str, secrets: &HashMap<String, String>) -> Result<String, Vec<String>> {
    let mut errors = Vec::<String>::new();
    let output = COLLECTOR
        .replace_all(input, |caps: &Captures<'_>| {
            caps.get(1)
                .zip(caps.get(2))
                .and_then(|(b, k)| secrets.get(&format!("{}.{}", b.as_str(), k.as_str())))
                .cloned()
                .unwrap_or_else(|| {
                    errors.push(format!(
                        "Unable to find secret replacement for {}.",
                        caps.get(0).unwrap().as_str()
                    ));
                    String::new()
                })
        })
        .into_owned();
    if errors.is_empty() {
        Ok(output)
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use indoc::indoc;

    use super::{
        ConfigNode, RefreshableValue, ResolvedSecrets, SecretBackends, SecretFormat, SecretValue,
        collect_secret_keys, collect_secret_keys_from_map, interpolate,
        interpolate_config_map_with_secrets,
    };

    #[test]
    fn components_share_a_prepared_secret_for_the_same_reference_and_format() {
        struct RawString;

        impl SecretFormat for RawString {
            type Value = String;

            fn prepare(
                value: &vector_lib::sensitive_string::SensitiveString,
            ) -> crate::Result<String> {
                Ok(value.inner().to_owned())
            }
        }

        let backend: SecretBackends =
            serde_json::from_value(serde_json::json!({"type": "test", "replacement": "value"}))
                .unwrap();
        let mut secrets = ResolvedSecrets::default();
        secrets.refreshable.insert(
            "backend.key".into(),
            RefreshableValue {
                backend: std::sync::Arc::new(tokio::sync::Mutex::new(backend)),
                key: "key".into(),
                initial: SecretValue {
                    refresh_at: Some(chrono::Utc::now()),
                    ..SecretValue::from("value".to_owned())
                },
                prepared: HashMap::new(),
            },
        );
        let mut first = ConfigNode::from(serde_json::json!({"field": "SECRET[backend.key]"}));
        let mut second =
            ConfigNode::from(serde_json::json!({"nested": {"field": "SECRET[backend.key]"}}));
        first.remember_secret_references(super::whole_reference);
        second.remember_secret_references(super::whole_reference);
        let (signals, _) = crate::signal::SignalHandler::new();
        let mut first_binding = None;
        secrets
            .bind_component(&first, &signals, |bindings| {
                first_binding = bindings.bind::<RawString>(&["field"])?;
                Ok(())
            })
            .unwrap();
        let mut second_binding = None;
        secrets
            .bind_component(&second, &signals, |bindings| {
                second_binding = bindings.scoped("nested").bind::<RawString>(&["field"])?;
                Ok(())
            })
            .unwrap();

        assert!(first_binding.is_some());
        assert_eq!(first_binding, second_binding);
    }

    #[test]
    fn assembly_observes_overwritten_secrets_but_not_shadowed_folders() {
        const FIRST: &str = indoc! {"
            value: SECRET[backend.first]
        "};
        const SECOND: &str = indoc! {"
            value: SECRET[backend.second]
        "};
        const INLINE: &str = indoc! {"
            source: SECRET[backend.inline]
        "};
        const SHADOWED: &str = indoc! {"
            value: SECRET[backend.shadowed]
        "};
        let directory = tempfile::tempdir().unwrap();
        let transforms = directory.path().join("transforms");
        let shadowed = transforms.join("mapper/source");
        std::fs::create_dir_all(&shadowed).unwrap();
        std::fs::write(directory.path().join("fragment.yaml"), FIRST).unwrap();
        std::fs::write(directory.path().join("fragment.yml"), SECOND).unwrap();
        std::fs::write(transforms.join("mapper.yaml"), INLINE).unwrap();
        std::fs::write(shadowed.join("ignored.yaml"), SHADOWED).unwrap();

        let loader = super::SecretBackendLoader::default()
            .load_from_paths(&[crate::config::ConfigPath::Dir(directory.path().to_owned())])
            .unwrap();
        assert_eq!(
            loader.secret_keys,
            HashMap::from([(
                "backend".into(),
                ["first", "second", "inline"]
                    .map(str::to_owned)
                    .into_iter()
                    .collect(),
            )])
        );
    }

    #[test]
    fn tree_secret_collection_and_interpolation_agree() {
        let input = serde_json::json!({
            "SECRET[unused.key]": ["SECRET[backend.key]", {"nested": "SECRET[backend.key]"}],
            "typed": [42, true, null]
        });
        let map = input.as_object().unwrap();
        let mut keys = HashMap::new();
        collect_secret_keys_from_map(map, &mut keys);
        assert_eq!(
            keys,
            HashMap::from([(
                "backend".into(),
                std::collections::HashSet::from(["key".into()])
            )])
        );
        let secrets = HashMap::from([("backend.key".into(), "42\n\"quoted\"".into())]);
        let result = interpolate_config_map_with_secrets(map, &secrets).unwrap();
        assert_eq!(
            serde_json::Value::Object(result),
            serde_json::json!({
                "SECRET[unused.key]": ["42\n\"quoted\"", {"nested": "42\n\"quoted\""}],
                "typed": [42, true, null]
            })
        );
        assert_eq!(input["SECRET[unused.key]"][0], "SECRET[backend.key]");
        let errors = interpolate_config_map_with_secrets(map, &HashMap::new()).unwrap_err();
        assert_eq!(errors.len(), 2);
    }

    #[test]
    fn replacement() {
        let secrets: HashMap<String, String> = vec![
            ("a.secret.key".into(), "value".into()),
            ("a...key".into(), "a...value".into()),
            ("backend.path/to/secret".into(), "secret_value".into()),
            ("backend.nested/dir/file".into(), "nested_value".into()),
            ("my-backend.secret.key".into(), "hyphenated_value".into()),
        ]
        .into_iter()
        .collect();

        assert_eq!(
            Ok("value".into()),
            interpolate("SECRET[a.secret.key]", &secrets)
        );
        assert_eq!(
            Ok("value value".into()),
            interpolate("SECRET[a.secret.key] SECRET[a.secret.key]", &secrets)
        );

        assert_eq!(
            Ok("xxxvalueyyy".into()),
            interpolate("xxxSECRET[a.secret.key]yyy", &secrets)
        );
        assert_eq!(
            Ok("a...value".into()),
            interpolate("SECRET[a...key]", &secrets)
        );
        assert_eq!(
            Ok("secret_value".into()),
            interpolate("SECRET[backend.path/to/secret]", &secrets)
        );
        assert_eq!(
            Ok("nested_value".into()),
            interpolate("SECRET[backend.nested/dir/file]", &secrets)
        );
        assert_eq!(
            Ok("hyphenated_value".into()),
            interpolate("SECRET[my-backend.secret.key]", &secrets)
        );
        assert_eq!(
            Ok("xxxSECRET[non_matching_syntax]yyy".into()),
            interpolate("xxxSECRET[non_matching_syntax]yyy", &secrets)
        );
        assert_eq!(
            Err(vec![
                "Unable to find secret replacement for SECRET[a.non.existing.key].".into()
            ]),
            interpolate("xxxSECRET[a.non.existing.key]yyy", &secrets)
        );
    }

    #[test]
    fn collection() {
        let mut keys = HashMap::new();
        collect_secret_keys(
            indoc! {r"
            SECRET[first_backend.secret_key]
            SECRET[first_backend.secret-key]
            SECRET[first_backend.another_secret_key]
            SECRET[second_backend.secret_key]
            SECRET[second_backend.secret.key]
            SECRET[first_backend.a_third.secret_key]
            SECRET[first_backend...an_extra_secret_key]
            SECRET[third-backend.secret_key]
            SECRET[first_backend.path/to/secret]
            SECRET[second_backend.nested/dir/secret]
            SECRET[third-backend.another-secret]
            SECRET[non_matching_syntax]
            SECRET[.non.matching.syntax]
        "},
            &mut keys,
        );
        assert_eq!(keys.len(), 3);
        assert!(keys.contains_key("first_backend"));
        assert!(keys.contains_key("second_backend"));
        assert!(keys.contains_key("third-backend"));

        let first_backend_keys = keys.get("first_backend").unwrap();
        assert_eq!(first_backend_keys.len(), 6);
        assert!(first_backend_keys.contains("secret_key"));
        assert!(first_backend_keys.contains("secret-key"));
        assert!(first_backend_keys.contains("another_secret_key"));
        assert!(first_backend_keys.contains("a_third.secret_key"));
        assert!(first_backend_keys.contains("..an_extra_secret_key"));
        assert!(first_backend_keys.contains("path/to/secret"));

        let second_backend_keys = keys.get("second_backend").unwrap();
        assert_eq!(second_backend_keys.len(), 3);
        assert!(second_backend_keys.contains("secret_key"));
        assert!(second_backend_keys.contains("secret.key"));
        assert!(second_backend_keys.contains("nested/dir/secret"));

        let third_backend_keys = keys.get("third-backend").unwrap();
        assert_eq!(third_backend_keys.len(), 2);
        assert!(third_backend_keys.contains("secret_key"));
        assert!(third_backend_keys.contains("another-secret"));
    }

    #[test]
    fn collection_duplicates() {
        let mut keys = HashMap::new();
        collect_secret_keys(
            indoc! {r"
            SECRET[first_backend.secret_key]
            SECRET[first_backend.secret_key]
        "},
            &mut keys,
        );

        let first_backend_keys = keys.get("first_backend").unwrap();
        assert_eq!(first_backend_keys.len(), 1);
        assert!(first_backend_keys.contains("secret_key"));
    }
}
