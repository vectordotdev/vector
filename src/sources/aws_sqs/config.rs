use std::num::NonZeroUsize;

use vector_lib::{
    codecs::decoding::{DeserializerConfig, FramingConfig},
    config::{LegacyKey, LogNamespace},
    configurable::configurable_component,
    lookup::owned_value_path,
};
use vrl::value::Kind;

use crate::{
    aws::{auth::AwsAuthentication, create_client, region::RegionOrEndpoint},
    codecs::DecodingConfig,
    common::sqs::SqsClientBuilder,
    config::{SourceAcknowledgementsConfig, SourceConfig, SourceContext, SourceOutput},
    serde::{default_decoding, default_framing_message_based},
    sources::aws_sqs::source::SqsSource,
    tls::TlsConfig,
};

const TIMESTAMP_KEY: &str = "timestamp";

/// Configuration for the `aws_sqs` source.
#[configurable_component(source("aws_sqs", "Collect logs from AWS SQS."))]
#[derive(Clone, Debug, Derivative)]
#[derivative(Default)]
#[serde(deny_unknown_fields)]
pub struct AwsSqsConfig {
    #[serde(flatten)]
    pub region: RegionOrEndpoint,

    #[serde(default)]
    pub auth: AwsAuthentication,

    /// The URL of the SQS queue to poll for messages.
    #[configurable(metadata(
        docs::examples = "https://sqs.us-east-2.amazonaws.com/123456789012/MyQueue"
    ))]
    pub queue_url: String,

    /// How long to wait while polling the queue for new messages, in seconds.
    ///
    /// Generally, this should not be changed unless instructed to do so, as if messages are available,
    /// they are always consumed, regardless of the value of `poll_secs`.
    // NOTE: We restrict this to u32 for safe conversion to i32 later.
    // NOTE: This value isn't used as a `Duration` downstream, so we don't bother using `serde_with`
    #[serde(default = "default_poll_secs")]
    #[derivative(Default(value = "default_poll_secs()"))]
    #[configurable(metadata(docs::type_unit = "seconds"))]
    #[configurable(metadata(docs::human_name = "Poll Wait Time"))]
    pub poll_secs: u32,

    /// The visibility timeout to use for messages, in seconds.
    ///
    /// This controls how long a message is left unavailable after it is received. If a message is received, and
    /// takes longer than `visibility_timeout_secs` to process and delete the message from the queue, it is made available again for another consumer.
    ///
    /// This can happen if there is an issue between consuming a message and deleting it.
    /// With `auto_visibility_renewal` enabled, Vector extends this timeout while
    /// acknowledgements are pending.
    // NOTE: We restrict this to u32 for safe conversion to i32 later.
    // NOTE: This value isn't used as a `Duration` downstream, so we don't bother using `serde_with`
    #[serde(default = "default_visibility_timeout_secs")]
    #[derivative(Default(value = "default_visibility_timeout_secs()"))]
    #[configurable(metadata(docs::type_unit = "seconds"))]
    #[configurable(metadata(docs::human_name = "Visibility Timeout"))]
    pub(super) visibility_timeout_secs: u32,

    /// Renew message visibility while waiting for end-to-end acknowledgements.
    ///
    /// Requires acknowledgements, `delete_message = true`, a visibility timeout
    /// between 1 and 43200 seconds, and `sqs:ChangeMessageVisibility` permission.
    /// Renewal covers downstream backpressure and retries, but cannot exceed
    /// SQS's 12-hour limit from receipt. Failures can still cause redelivery;
    /// destinations must tolerate duplicates. Disk buffers acknowledge durable
    /// acceptance, not destination delivery; use memory buffers to wait for the sink.
    #[serde(default)]
    pub auto_visibility_renewal: bool,

    /// Whether to delete the message once it is processed.
    ///
    /// It can be useful to set this to `false` for debugging or during the initial setup.
    #[serde(default = "default_true")]
    #[derivative(Default(value = "default_true()"))]
    pub(super) delete_message: bool,

    /// Number of concurrent tasks to create for polling the queue for messages.
    ///
    /// Defaults to the number of available CPUs on the system.
    ///
    /// Should not typically need to be changed, but it can sometimes be beneficial to raise this
    /// value when there is a high rate of messages being pushed into the queue and the messages
    /// being fetched are small. In these cases, system resources may not be fully utilized without
    /// fetching more messages per second, as it spends more time fetching the messages than
    /// processing them.
    pub client_concurrency: Option<NonZeroUsize>,

    #[serde(default = "default_framing_message_based")]
    #[derivative(Default(value = "default_framing_message_based()"))]
    pub framing: FramingConfig,

    #[serde(default = "default_decoding")]
    #[derivative(Default(value = "default_decoding()"))]
    pub decoding: DeserializerConfig,

    #[serde(default, deserialize_with = "crate::serde::bool_or_struct")]
    pub acknowledgements: SourceAcknowledgementsConfig,

    pub tls: Option<TlsConfig>,

    /// The namespace to use for logs. This overrides the global setting.
    #[configurable(metadata(docs::hidden))]
    #[serde(default)]
    pub log_namespace: Option<bool>,
}

#[async_trait::async_trait]
#[typetag::serde(name = "aws_sqs")]
impl SourceConfig for AwsSqsConfig {
    async fn build(&self, cx: SourceContext) -> crate::Result<crate::sources::Source> {
        let log_namespace = cx.log_namespace(self.log_namespace);

        let acknowledgements = cx.do_acknowledgements(self.acknowledgements);
        self.validate_renewal(acknowledgements)?;
        let client = self.build_client(&cx).await?;
        let decoder =
            DecodingConfig::new(self.framing.clone(), self.decoding.clone(), log_namespace)
                .build()?;
        Ok(crate::sources::opaque_source(
            SqsSource {
                client,
                queue_url: self.queue_url.clone(),
                decoder,
                poll_secs: self.poll_secs,
                concurrency: self
                    .client_concurrency
                    .map_or_else(vector_lib::num_threads, NonZeroUsize::get),
                visibility_timeout_secs: self.visibility_timeout_secs,
                delete_message: self.delete_message,
                auto_visibility_renewal: self.auto_visibility_renewal,
                acknowledgements,
                log_namespace,
            }
            .run(cx.out, cx.shutdown),
        ))
    }

    fn outputs(&self, global_log_namespace: LogNamespace) -> Vec<SourceOutput> {
        let schema_definition = self
            .decoding
            .schema_definition(global_log_namespace.merge(self.log_namespace))
            .with_standard_vector_source_metadata()
            .with_source_metadata(
                Self::NAME,
                Some(LegacyKey::Overwrite(owned_value_path!(TIMESTAMP_KEY))),
                &owned_value_path!(TIMESTAMP_KEY),
                Kind::timestamp().or_undefined(),
                Some(TIMESTAMP_KEY),
            );

        vec![SourceOutput::new_maybe_logs(
            self.decoding.output_type(),
            schema_definition,
        )]
    }

    fn can_acknowledge(&self) -> bool {
        true
    }
}

impl AwsSqsConfig {
    fn validate_renewal(&self, acknowledgements: bool) -> crate::Result<()> {
        if self.auto_visibility_renewal
            && (!acknowledgements
                || !self.delete_message
                || !(1..=43200).contains(&self.visibility_timeout_secs))
        {
            return Err("auto_visibility_renewal requires acknowledgements, delete_message=true, and visibility_timeout_secs in 1..=43200".into());
        }
        Ok(())
    }

    async fn build_client(&self, cx: &SourceContext) -> crate::Result<aws_sdk_sqs::Client> {
        create_client::<SqsClientBuilder>(
            &SqsClientBuilder {},
            &self.auth,
            self.region.region(),
            self.region.endpoint(),
            &cx.proxy,
            self.tls.as_ref(),
            None,
        )
        .await
    }
}

const fn default_poll_secs() -> u32 {
    15
}

const fn default_visibility_timeout_secs() -> u32 {
    300
}

const fn default_true() -> bool {
    true
}

impl_generate_config_from_default!(AwsSqsConfig);

#[cfg(test)]
mod renewal_tests {
    use super::*;

    #[test]
    fn renewal_requires_acknowledged_deletion_and_a_bounded_timeout() {
        let mut config = AwsSqsConfig {
            auto_visibility_renewal: true,
            ..Default::default()
        };
        assert!(config.validate_renewal(true).is_ok());
        assert!(config.validate_renewal(false).is_err());
        for timeout in [0, 43201, u32::MAX] {
            config.visibility_timeout_secs = timeout;
            assert!(config.validate_renewal(true).is_err());
        }
        for timeout in [1, 43200] {
            config.visibility_timeout_secs = timeout;
            assert!(config.validate_renewal(true).is_ok());
        }
        config.delete_message = false;
        assert!(config.validate_renewal(true).is_err());
        config.auto_visibility_renewal = false;
        assert!(config.validate_renewal(false).is_ok());
    }
}
