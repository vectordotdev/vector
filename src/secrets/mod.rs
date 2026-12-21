#![allow(missing_docs)]
use std::collections::{HashMap, HashSet};

use enum_dispatch::enum_dispatch;
use vector_lib::configurable::configurable_component;

use crate::{
    config::{GenerateConfig, SecretBackend},
    signal,
};

#[cfg(feature = "secrets-aws_secrets_manager")]
mod aws_secrets_manager;
mod directory;
mod exec;
mod file;
#[cfg_attr(
    not(feature = "sinks-http"),
    allow(
        dead_code,
        reason = "Runtime secret refresh is consumed by the HTTP sink."
    )
)]
mod refresh;
mod test;

#[doc(hidden)]
pub use refresh::RefreshableSecret;
pub(crate) use refresh::{SecretSubscription, SecretValue};

///	Configuration options to retrieve secrets from external backend in order to avoid storing secrets in plaintext
/// in Vector config. Multiple backends can be configured. Use `SECRET[<backend_name>.<secret_key>]` to tell Vector to retrieve the secret. This placeholder is replaced by the secret
/// retrieved from the relevant backend.
///
/// When `type` is `exec`, the provided command will be run and provided a list of
/// secrets to fetch, determined from the configuration file, on stdin as JSON in the format:
///
/// ```json
/// {"version": "1.0", "secrets": ["secret1", "secret2"]}
/// ```
///
/// The executable is expected to respond with the values of these secrets on stdout, also as JSON, in the format:
///
/// ```json
/// {
///     "secret1": {"value": "secret_value", "error": null},
///     "secret2": {"value": null, "error": "could not fetch the secret"}
/// }
/// ```
/// If an `error` is returned for any secrets, or if the command exits with a non-zero status code,
/// Vector will log the errors and exit.
///
/// Otherwise, the secret must be a JSON text string with key/value pairs. For example:
/// ```json
/// {
///     "username": "test",
///     "password": "example-password"
/// }
/// ```
///
/// If an error occurred while reading the file or retrieving the secrets, Vector logs the error and exits.
///
/// Secrets are loaded at startup and on configuration reload. An exec response for a whole-value
/// `SECRET[...]` reference in an HTTP or OTLP/HTTP bearer token can include optional RFC 3339
/// `refresh_at` and `expires_at` timestamps. Vector refreshes those tokens at runtime.
#[allow(clippy::large_enum_variant)]
#[configurable_component]
#[derive(Clone, Debug)]
#[enum_dispatch(SecretBackend)]
#[serde(tag = "type", rename_all = "snake_case")]
#[configurable(metadata(docs::enum_tag_description = "secret type"))]
pub enum SecretBackends {
    /// File.
    File(file::FileBackend),

    /// Directory.
    Directory(directory::DirectoryBackend),

    /// Exec.
    Exec(exec::ExecBackend),

    /// AWS Secrets Manager.
    #[cfg(feature = "secrets-aws_secrets_manager")]
    AwsSecretsManager(aws_secrets_manager::AwsSecretsManagerBackend),

    /// Test.
    #[configurable(metadata(docs::hidden))]
    Test(test::TestBackend),
}

// Manual NamedComponent impl required because enum_dispatch doesn't support it yet.
impl vector_lib::configurable::NamedComponent for SecretBackends {
    fn get_component_name(&self) -> &'static str {
        match self {
            Self::File(config) => config.get_component_name(),
            Self::Directory(config) => config.get_component_name(),
            Self::Exec(config) => config.get_component_name(),
            #[cfg(feature = "secrets-aws_secrets_manager")]
            Self::AwsSecretsManager(config) => config.get_component_name(),
            Self::Test(config) => config.get_component_name(),
        }
    }
}

impl SecretBackends {
    pub(crate) async fn retrieve_values(
        &mut self,
        keys: HashSet<String>,
        signal_rx: &mut signal::SignalRx,
    ) -> crate::Result<HashMap<String, SecretValue>> {
        match self {
            Self::Exec(backend) => backend.retrieve_values(keys, signal_rx).await,
            _ => Ok(self
                .retrieve(keys, signal_rx)
                .await?
                .into_iter()
                .map(|(key, value)| (key, value.into()))
                .collect()),
        }
    }
}

impl GenerateConfig for SecretBackends {
    fn generate_config() -> serde_json::Value {
        serde_json::to_value(Self::File(file::FileBackend {
            path: "path/to/file".into(),
        }))
        .unwrap()
    }
}
