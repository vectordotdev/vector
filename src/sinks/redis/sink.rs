use std::{sync::Arc, time::Duration};

use redis::{
    RedisResult,
    aio::ConnectionManager,
    sentinel::{Sentinel, SentinelNodeConnectionInfo},
};
use snafu::prelude::*;
use tokio::{
    sync::watch::{self, Receiver, Sender},
    task::JoinHandle,
    time::sleep,
};

use super::{
    RedisEvent, RedisRequest, RepairChannelSnafu,
    config::{DataTypeConfig, RedisSinkConfig, RedisTowerRequestConfigDefaults},
    request_builder::request_builder,
    service::{RedisResponse, RedisService},
};
use crate::sinks::{
    prelude::*,
    redis::RedisSinkError,
    util::{partitioner::render_partition_value, retries::RetryAction},
};

pub(super) type GenerationCount = u64;

pub(super) enum RepairState {
    Active { state: ConnectionStateInner },
    Broken,
}

impl RepairState {
    pub(super) const fn needs_repair(&self) -> bool {
        matches!(self, RepairState::Broken)
    }

    pub(super) const fn is_active(&self) -> bool {
        matches!(self, RepairState::Active { .. })
    }

    pub(super) const fn get_active_state(&self) -> Option<&ConnectionStateInner> {
        if let RepairState::Active { state } = self {
            Some(state)
        } else {
            None
        }
    }
}

#[derive(Clone)]
pub(super) struct ConnectionStateInner {
    connection: ConnectionManager,
    generation: GenerationCount,
}

impl From<ConnectionStateInner> for ConnectionState {
    fn from(value: ConnectionStateInner) -> Self {
        ConnectionState {
            connection: value.connection,
            generation: Some(value.generation),
        }
    }
}

#[derive(Clone)]
pub(super) struct ConnectionState {
    pub connection: ConnectionManager,
    pub generation: Option<GenerationCount>,
}

impl ConnectionState {
    const fn new_no_generation(conn: ConnectionManager) -> Self {
        Self {
            connection: conn,
            generation: None,
        }
    }
}

#[derive(Clone)]
pub(super) enum RedisConnection {
    Direct(ConnectionManager),
    Sentinel {
        connection_recv: Receiver<RepairState>,
        connection_send: Sender<RepairState>,
        // Background task that fixes the redis connection when it breaks
        repair_task: Arc<JoinHandle<()>>,
    },
}

impl Drop for RedisConnection {
    fn drop(&mut self) {
        // Stop repair task if all connections are dropped
        let Self::Sentinel { repair_task, .. } = self else {
            return;
        };
        let Some(repair_task) = Arc::get_mut(repair_task) else {
            return;
        };
        repair_task.abort();
    }
}

impl RedisConnection {
    pub(super) const fn new_direct(conn: ConnectionManager) -> Self {
        Self::Direct(conn)
    }

    async fn sentinel_connection_manager(
        sentinel: &mut Sentinel,
        service_name: &str,
        node_connection_info: &SentinelNodeConnectionInfo,
    ) -> RedisResult<ConnectionManager> {
        let master = sentinel
            .async_master_for(service_name, Some(node_connection_info))
            .await?;
        master.get_connection_manager().await
    }

    pub(super) async fn new_sentinel(
        mut sentinel: Sentinel,
        service_name: String,
        node_connection_info: SentinelNodeConnectionInfo,
    ) -> RedisResult<Self> {
        let conn = Self::sentinel_connection_manager(
            &mut sentinel,
            service_name.as_str(),
            &node_connection_info,
        )
        .await?;

        let (conn_tx, conn_rx) = watch::channel(RepairState::Active {
            state: ConnectionStateInner {
                connection: conn,
                generation: 0,
            },
        });

        let task_conn_tx = conn_tx.clone();

        Ok(Self::Sentinel {
            connection_send: conn_tx,
            connection_recv: conn_rx,
            repair_task: Arc::new(vector_lib::cpu_time::spawn_timed(async move {
                Self::repair_connection_manager_task(
                    sentinel,
                    service_name,
                    node_connection_info,
                    task_conn_tx,
                )
                .await;
            })),
        })
    }

    async fn repair_connection_manager_task(
        mut sentinel: Sentinel,
        service_name: String,
        node_connection_info: SentinelNodeConnectionInfo,
        conn_send: Sender<RepairState>,
    ) -> ! {
        let mut conn_recv = conn_send.subscribe();
        let mut current_generation: GenerationCount = 0;
        let mut repairing = false;

        loop {
            if !repairing {
                // Wait until a repair is needed
                if let Err(error) = conn_recv.wait_for(RepairState::needs_repair).await {
                    warn!("Connection state channel was dropped {error:?}.");
                    continue;
                }

                repairing = true;
            }

            let new_state = match Self::sentinel_connection_manager(
                &mut sentinel,
                service_name.as_str(),
                &node_connection_info,
            )
            .await
            {
                Ok(new_conn) => {
                    current_generation = current_generation.wrapping_add(1);

                    ConnectionStateInner {
                        connection: new_conn,
                        generation: current_generation,
                    }
                }
                Err(error) => {
                    warn!(
                        "Failed to repair ConnectionManager via sentinel (gen: {current_generation}): {error:?}."
                    );
                    sleep(Duration::from_millis(250)).await;
                    continue;
                }
            };

            conn_send.send_modify(|state| {
                *state = RepairState::Active { state: new_state };
                repairing = false;
                debug!("Connection manager repaired successfully (new generation: {current_generation}).");
            });
        }
    }

    pub(super) async fn get_connection_manager(
        &mut self,
    ) -> Result<ConnectionState, RedisSinkError> {
        match self {
            Self::Direct(conn) => Ok(ConnectionState::new_no_generation(conn.clone())),
            Self::Sentinel {
                connection_recv, ..
            } => {
                match connection_recv.wait_for(RepairState::is_active).await {
                    Ok(repair_state) => {
                        // SAFETY: we wait until we're in the active state before this runs
                        let state = repair_state
                            .get_active_state()
                            .expect("wait invariant broken");

                        Ok(state.clone().into())
                    }
                    Err(error) => Err(error).context(RepairChannelSnafu),
                }
            }
        }
    }

    pub(super) fn signal_broken(&self, generation: Option<GenerationCount>) {
        if let Self::Sentinel {
            connection_send, ..
        } = self
        {
            connection_send.send_if_modified(|state| {
                if let RepairState::Active { state: conn_state } = state {
                    match generation {
                        // If old generation is bad, disregard
                        Some(broken_gen) if broken_gen != conn_state.generation => false,
                        _ => {
                            *state = RepairState::Broken;
                            true
                        }
                    }
                } else {
                    // If already broken, disregard
                    false
                }
            });
        }
    }
}

pub(super) struct RedisSink {
    request: TowerRequestConfig<RedisTowerRequestConfigDefaults>,
    encoder: vector_lib::codecs::Encoder<()>,
    transformer: vector_lib::codecs::Transformer,
    conn: RedisConnection,
    data_type: super::DataType,
    key: ConfinedTemplate,
    score: Option<UnsignedIntTemplate>,
    batcher_settings: BatcherSettings,
}

impl RedisSink {
    pub(super) fn new(
        config: &RedisSinkConfig,
        conn: RedisConnection,
        key: ConfinedTemplate,
        batcher_settings: BatcherSettings,
    ) -> crate::Result<Self> {
        let list_method = config.list_option.map(|option| option.method);
        let (sorted_set_method, score) = if let Some(option) = &config.sorted_set_option {
            (option.method, option.score.clone())
        } else {
            (None, None)
        };

        let data_type = match config.data_type {
            DataTypeConfig::String => super::DataType::String,
            DataTypeConfig::Channel => super::DataType::Channel,
            DataTypeConfig::List => super::DataType::List(list_method.unwrap_or_default()),
            DataTypeConfig::SortedSet => {
                super::DataType::SortedSet(sorted_set_method.unwrap_or_default())
            }
        };

        let transformer = config.encoding.transformer();
        let serializer = config.encoding.build()?;
        let encoder = Encoder::<()>::new(serializer);
        let request = config.request;

        Ok(RedisSink {
            request,
            encoder,
            transformer,
            conn,
            data_type,
            key,
            score,
            batcher_settings,
        })
    }

    async fn run_inner(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        let request = self.request.into_settings();

        let service = RedisService {
            conn: self.conn.clone(),
            data_type: self.data_type,
        };

        let service = ServiceBuilder::new()
            .settings(
                request,
                RedisRetryLogic {
                    connection: self.conn.clone(),
                },
            )
            .service(service);

        let mut encoder = self.encoder.clone();
        let transformer = self.transformer.clone();
        let batcher_settings = self.batcher_settings.as_byte_size_config();

        input
            .partitioned(RedisPartitioner {
                key: self.key,
                score: self.score,
            })
            .filter_map(|result| async move { result.ok() })
            .map(|((key, score), event)| RedisEvent { event, key, score })
            .batched(batcher_settings)
            .map(|events| request_builder(events, &transformer, &mut encoder))
            .into_driver(service)
            .protocol("redis")
            .run()
            .await
    }
}

#[async_trait]
impl StreamSink<Event> for RedisSink {
    async fn run(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        self.run_inner(input).await
    }
}

struct RedisPartitioner {
    key: ConfinedTemplate,
    score: Option<UnsignedIntTemplate>,
}

impl Partitioner for RedisPartitioner {
    type Item = Event;
    type Key = (String, Option<u64>);
    type Error = crate::template::TemplateRenderingError;

    fn partition(
        &self,
        item: &Self::Item,
    ) -> Result<PartitionDecision<Self::Key>, PreparationError<Self::Error>> {
        let PartitionDecision::Route(key) =
            render_partition_value(self.key.render_string(item), "key")?
        else {
            return Ok(PartitionDecision::Discard);
        };

        let score = match &self.score {
            None => None,
            Some(template) => {
                let PartitionDecision::Route(score) =
                    render_partition_value(template.render(item), "score")?
                else {
                    return Ok(PartitionDecision::Discard);
                };
                Some(score)
            }
        };

        Ok(PartitionDecision::Route((key, score)))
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
        key: &str,
        score: Option<&str>,
        log: LogEvent,
        expect_err: bool,
    ) -> BatchStatus {
        let key = Template::try_from(key.to_owned())
            .unwrap()
            .confine(&ConfinementConfig::default(), "redis", "key")
            .unwrap();
        let score = score.map(|s| UnsignedIntTemplate::try_from(s.to_owned()).unwrap());
        let (batch, receiver) = BatchNotifier::new_with_receiver();
        let event = Event::Log(log.with_batch_notifier(&batch));
        drop(batch);
        let mut output = stream::iter([event]).partitioned(RedisPartitioner { key, score });
        if expect_err {
            assert!(output.next().await.unwrap().is_err());
        } else {
            assert!(output.next().await.is_none());
        }
        receiver.await
    }

    #[tokio::test]
    async fn missing_field_in_key_rejects_event() {
        let status = run_partitioner("key-{{ missing }}", None, LogEvent::default(), true).await;
        assert_eq!(status, BatchStatus::Rejected);
    }

    #[tokio::test]
    async fn missing_field_in_score_rejects_event() {
        let status = run_partitioner("key", Some("{{ missing }}"), LogEvent::default(), true).await;
        assert_eq!(status, BatchStatus::Rejected);
    }

    #[tokio::test]
    async fn confined_key_is_intentional_discard() {
        let mut log = LogEvent::default();
        log.insert(event_path!("tenant"), "../../etc");
        let status = run_partitioner("key/{{ tenant }}", None, log, false).await;
        assert_eq!(status, BatchStatus::Delivered);
    }
}

#[derive(Clone)]
pub(super) struct RedisRetryLogic {
    connection: RedisConnection,
}

impl RetryLogic for RedisRetryLogic {
    type Error = RedisSinkError;
    type Request = RedisRequest;
    type Response = RedisResponse;

    fn is_retriable_error(&self, _error: &Self::Error) -> bool {
        true
    }

    fn on_retriable_error(&self, error: &Self::Error) {
        if let RedisSinkError::SendError { source, generation } = error
            && matches!(
                source.kind(),
                redis::ErrorKind::MasterDown
                    | redis::ErrorKind::ReadOnly
                    | redis::ErrorKind::IoError
            )
        {
            self.connection.signal_broken(*generation);
        }
    }

    fn should_retry_response(&self, response: &Self::Response) -> RetryAction<Self::Request> {
        if response.is_successful() {
            RetryAction::Successful
        } else {
            RetryAction::Retry("Sending data to redis failed.".into())
        }
    }
}
