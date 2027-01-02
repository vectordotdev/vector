use std::time::Duration;
use vector_lib::internal_event::emit;

use rdkafka::{
    ClientConfig,
    error::KafkaError,
    producer::{BaseProducer, FutureProducer, Producer},
};
use snafu::{ResultExt, Snafu};
use tower::limit::RateLimit;
use tracing::Span;
use vrl::path::OwnedTargetPath;

use super::config::KafkaSinkConfig;
use crate::{
    config::SinkHealthcheckOptions,
    kafka::KafkaStatisticsContext,
    sinks::{
        kafka::{request_builder::KafkaRequestBuilder, service::KafkaService},
        prelude::*,
        util::partitioner::render_partition_value,
    },
};

#[derive(Debug, Snafu)]
#[snafu(visibility(pub(crate)))]
pub(super) enum BuildError {
    #[snafu(display("creating kafka producer failed: {}", source))]
    KafkaCreateFailed { source: KafkaError },
}

pub(crate) struct KafkaSink {
    transformer: Transformer,
    encoder: Encoder<()>,
    service: RateLimit<KafkaService>,
    topic: ConfinedTemplate,
    key_field: Option<OwnedTargetPath>,
    headers_key: Option<OwnedTargetPath>,
}

pub(crate) fn create_producer(
    client_config: &ClientConfig,
) -> crate::Result<FutureProducer<KafkaStatisticsContext>> {
    let producer = client_config
        .create_with_context(KafkaStatisticsContext {
            expose_lag_metrics: false,
            span: Span::current(),
        })
        .context(KafkaCreateFailedSnafu)?;
    Ok(producer)
}

impl KafkaSink {
    pub(crate) fn new(config: KafkaSinkConfig, topic: ConfinedTemplate) -> crate::Result<Self> {
        let producer_config = config.to_rdkafka()?;
        config
            .auth
            .enforce_protocol_version_bounds(&producer_config)?;
        let producer = create_producer(&producer_config)?;
        let transformer = config.encoding.transformer();
        let serializer = config.encoding.build()?;
        let encoder = Encoder::<()>::new(serializer);

        Ok(KafkaSink {
            headers_key: config.headers_key.map(|key| key.0),
            transformer,
            encoder,
            service: ServiceBuilder::new()
                .rate_limit(
                    config.rate_limit_num,
                    Duration::from_secs(config.rate_limit_duration_secs),
                )
                .service(KafkaService::new(producer)),
            topic,
            key_field: config.key_field.map(|key| key.0),
        })
    }

    async fn run_inner(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        let request_builder = KafkaRequestBuilder {
            key_field: self.key_field,
            headers_key: self.headers_key,
            encoder: (self.transformer, self.encoder),
        };

        input
            .filter_map(|event| future::ready(render_topic(&self.topic, event)))
            .request_builder(default_request_builder_concurrency_limit(), request_builder)
            .filter_map(|request| async {
                match request {
                    Err(error) => {
                        emit(SinkRequestBuildError { error });
                        None
                    }
                    Ok(req) => Some(req),
                }
            })
            .into_driver(self.service)
            .protocol("kafka")
            .run()
            .await
    }
}

pub(crate) async fn healthcheck(
    config: KafkaSinkConfig,
    topic_template: ConfinedTemplate,
    healthcheck_options: SinkHealthcheckOptions,
) -> crate::Result<()> {
    trace!("Healthcheck started.");
    let client_config = config.to_rdkafka().unwrap();
    let topic: Option<String> = match config.healthcheck_topic {
        Some(topic) => Some(topic),
        _ => match topic_template.render_string(&LogEvent::from_str_legacy("")) {
            Ok(topic) => Some(topic),
            Err(error) => {
                warn!(
                    message = "Could not generate topic for healthcheck.",
                    %error,
                );
                None
            }
        },
    };

    tokio::task::spawn_blocking(move || {
        let producer: BaseProducer = client_config.create().unwrap();
        let topic = topic.as_deref();

        producer
            .client()
            .fetch_metadata(topic, healthcheck_options.timeout)
            .map(|_| ())
    })
    .await??;
    trace!("Healthcheck completed.");
    Ok(())
}

#[async_trait]
impl StreamSink<Event> for KafkaSink {
    async fn run(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        self.run_inner(input).await
    }
}

fn render_topic(topic: &ConfinedTemplate, mut event: Event) -> Option<(String, Event)> {
    match render_partition_value(topic.render_string(&event), "topic") {
        Ok(PartitionDecision::Route(topic)) => Some((topic, event)),
        Ok(PartitionDecision::Discard) => None,
        Err(error) => {
            error.record_failure(&event.take_finalizers());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use vector_lib::event::{BatchNotifier, BatchStatus, LogEvent};
    use vrl::event_path;

    use super::*;
    use crate::template::ConfinementConfig;

    async fn run_with_topic(topic: &str, log: LogEvent) -> BatchStatus {
        let topic_template = Template::try_from(topic.to_owned()).unwrap();
        let confined = topic_template
            .confine(
                &ConfinementConfig::default(),
                KafkaSinkConfig::NAME,
                "topic",
            )
            .unwrap();
        let (batch, receiver) = BatchNotifier::new_with_receiver();
        let event = Event::Log(log.with_batch_notifier(&batch));
        drop(batch);
        let rendered = render_topic(&confined, event);
        assert!(rendered.is_none());
        receiver.await
    }

    #[tokio::test]
    async fn missing_field_in_topic_template_rejects_event() {
        let status = run_with_topic("logs-{{ missing_field }}", LogEvent::default()).await;
        assert_eq!(status, BatchStatus::Rejected);
    }

    #[tokio::test]
    async fn confined_topic_value_is_intentional_discard() {
        let mut log = LogEvent::default();
        log.insert(event_path!("tenant"), "../../etc");
        let status = run_with_topic("logs/{{ tenant }}", log).await;
        assert_eq!(status, BatchStatus::Delivered);
    }
}
