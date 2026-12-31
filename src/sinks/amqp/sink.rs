//! The sink for the `AMQP` sink that wires together the main stream that takes the
//! event and sends it to `AMQP`.
use lapin::BasicProperties;
use serde::Serialize;

use super::{
    BuildError,
    channel::AmqpSinkChannels,
    config::{AmqpPropertiesConfig, AmqpSinkConfig},
    encoder::AmqpEncoder,
    request_builder::AmqpRequestBuilder,
    service::AmqpService,
};
use crate::sinks::{prelude::*, util::partitioner::render_partition_value};

/// Stores the event together with the rendered exchange and `routing_key` values.
/// This is passed into the `RequestBuilder` which then splits it out into the event
/// and metadata containing the exchange and `routing_key`.
/// This event needs to be created prior to building the request so we can filter out
/// any events that error whilst rendering the templates.
#[derive(Serialize)]
pub(super) struct AmqpEvent {
    pub(super) event: Event,
    pub(super) exchange: String,
    pub(super) routing_key: String,
    pub(super) properties: BasicProperties,
}

pub(super) struct AmqpSink {
    pub(super) channels: AmqpSinkChannels,
    exchange: ConfinedTemplate,
    routing_key: Option<ConfinedTemplate>,
    properties: Option<AmqpPropertiesConfig>,
    transformer: Transformer,
    encoder: vector_lib::codecs::Encoder<()>,
}

impl AmqpSink {
    pub(super) fn new(
        config: AmqpSinkConfig,
        exchange: ConfinedTemplate,
        routing_key: Option<ConfinedTemplate>,
    ) -> crate::Result<Self> {
        let channels = super::channel::new_channel_pool(&config)
            .map_err(|e| BuildError::AmqpCreateFailed { source: e })?;

        let transformer = config.encoding.transformer();
        let serializer = config.encoding.build()?;
        let encoder = vector_lib::codecs::Encoder::<()>::new(serializer);

        Ok(AmqpSink {
            channels,
            exchange,
            routing_key,
            properties: config.properties,
            transformer,
            encoder,
        })
    }

    async fn run_inner(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        let request_builder = AmqpRequestBuilder {
            encoder: AmqpEncoder {
                encoder: self.encoder.clone(),
                transformer: self.transformer.clone(),
            },
        };
        // Bound pending requests as well as active channels. Each sink owns its
        // limit, so a stalled broker cannot consume another sink's capacity.
        let service = ServiceBuilder::new()
            .concurrency_limit(self.channels.status().max_size)
            .service(AmqpService {
                channels: self.channels.clone(),
            });
        let properties = self.properties;

        input
            .partitioned(AmqpPartitioner {
                exchange: self.exchange,
                routing_key: self.routing_key,
            })
            .filter_map(|result| async move { result.ok() })
            .map(move |((exchange, routing_key), event)| {
                let properties = match &properties {
                    None => BasicProperties::default(),
                    Some(prop) => prop.build(&event),
                };
                AmqpEvent {
                    event,
                    exchange,
                    routing_key,
                    properties,
                }
            })
            .request_builder(default_request_builder_concurrency_limit(), request_builder)
            .filter_map(|request| async move {
                match request {
                    Err(e) => {
                        error!("Failed to build AMQP request: {e:?}.");
                        None
                    }
                    Ok(req) => Some(req),
                }
            })
            .into_driver(service)
            .protocol("amqp_0_9_1")
            .run()
            .await
    }
}

#[async_trait]
impl StreamSink<Event> for AmqpSink {
    async fn run(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        self.run_inner(input).await
    }
}

struct AmqpPartitioner {
    exchange: ConfinedTemplate,
    routing_key: Option<ConfinedTemplate>,
}

impl Partitioner for AmqpPartitioner {
    type Item = Event;
    type Key = (String, String);
    type Error = crate::template::TemplateRenderingError;

    fn partition(
        &self,
        item: &Self::Item,
    ) -> Result<PartitionDecision<Self::Key>, PreparationError<Self::Error>> {
        let PartitionDecision::Route(exchange) =
            render_partition_value(self.exchange.render_string(item), "exchange")?
        else {
            return Ok(PartitionDecision::Discard);
        };

        let routing_key = match &self.routing_key {
            None => String::new(),
            Some(key) => {
                let PartitionDecision::Route(routing_key) =
                    render_partition_value(key.render_string(item), "routing_key")?
                else {
                    return Ok(PartitionDecision::Discard);
                };
                routing_key
            }
        };

        Ok(PartitionDecision::Route((exchange, routing_key)))
    }
}

#[cfg(test)]
mod tests {
    use futures::stream;
    use vector_lib::event::{BatchNotifier, BatchStatus, LogEvent};
    use vrl::event_path;

    use super::*;
    use crate::template::ConfinementConfig;

    async fn run_partitioner(
        exchange: &str,
        routing_key: Option<&str>,
        log: LogEvent,
        expect_err: bool,
    ) -> BatchStatus {
        let exchange = Template::try_from(exchange.to_owned())
            .unwrap()
            .confine(&ConfinementConfig::default(), "amqp", "exchange")
            .unwrap();
        let routing_key = routing_key.map(|key| {
            Template::try_from(key.to_owned())
                .unwrap()
                .confine(&ConfinementConfig::default(), "amqp", "routing_key")
                .unwrap()
        });
        let (batch, receiver) = BatchNotifier::new_with_receiver();
        let event = Event::Log(log.with_batch_notifier(&batch));
        drop(batch);
        let mut output = stream::iter([event]).partitioned(AmqpPartitioner {
            exchange,
            routing_key,
        });
        if expect_err {
            assert!(output.next().await.unwrap().is_err());
        } else {
            assert!(output.next().await.is_none());
        }
        receiver.await
    }

    #[tokio::test]
    async fn missing_field_in_exchange_rejects_event() {
        let status = run_partitioner("ex-{{ missing }}", None, LogEvent::default(), true).await;
        assert_eq!(status, BatchStatus::Rejected);
    }

    #[tokio::test]
    async fn missing_field_in_routing_key_rejects_event() {
        let status =
            run_partitioner("ex", Some("rk-{{ missing }}"), LogEvent::default(), true).await;
        assert_eq!(status, BatchStatus::Rejected);
    }

    #[tokio::test]
    async fn confined_exchange_is_intentional_discard() {
        let mut log = LogEvent::default();
        log.insert(event_path!("tenant"), "../../etc");
        let status = run_partitioner("ex/{{ tenant }}", None, log, false).await;
        assert_eq!(status, BatchStatus::Delivered);
    }

    #[tokio::test]
    async fn confined_routing_key_is_intentional_discard() {
        let mut log = LogEvent::default();
        log.insert(event_path!("tenant"), "../../etc");
        let status = run_partitioner("ex", Some("rk/{{ tenant }}"), log, false).await;
        assert_eq!(status, BatchStatus::Delivered);
    }
}
