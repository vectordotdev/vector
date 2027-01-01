use std::task::{Context, Poll};

use super::{
    DataType, RedisRequest, RedisSinkError,
    config::{ListMethod, SortedSetMethod},
    sink::{ConnectionState, RedisConnection},
};
use crate::sinks::prelude::*;

#[derive(Clone)]
pub(super) struct RedisService {
    pub(super) conn: RedisConnection,
    pub(super) data_type: super::DataType,
}

impl Service<RedisRequest> for RedisService {
    type Response = RedisResponse;
    type Error = RedisSinkError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    // Emission of an internal event in case of errors is handled upstream by the caller.
    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    // Emission of internal events for errors and dropped events is handled upstream by the caller.
    fn call(&mut self, kvs: RedisRequest) -> Self::Future {
        let count = kvs.request.len();

        let mut redis_conn = self.conn.clone();
        let mut pipe = redis::pipe();

        for kv in kvs.request {
            match self.data_type {
                super::DataType::List(method) => match method {
                    ListMethod::LPush => {
                        if count > 1 {
                            pipe.atomic().lpush(kv.key, kv.value.as_ref());
                        } else {
                            pipe.lpush(kv.key, kv.value.as_ref());
                        }
                    }
                    ListMethod::RPush => {
                        if count > 1 {
                            pipe.atomic().rpush(kv.key, kv.value.as_ref());
                        } else {
                            pipe.rpush(kv.key, kv.value.as_ref());
                        }
                    }
                },
                super::DataType::SortedSet(method) => match method {
                    SortedSetMethod::ZAdd => {
                        // https://github.com/vectordotdev/vector/issues/23659
                        #[allow(
                            clippy::cast_precision_loss,
                            reason = "Preserve Redis score rounding."
                        )]
                        let score = kv.score.unwrap_or(0) as f64;
                        if count > 1 {
                            pipe.atomic().zadd(kv.key, kv.value.as_ref(), score);
                        } else {
                            pipe.zadd(kv.key, kv.value.as_ref(), score);
                        }
                    }
                },
                super::DataType::Channel => {
                    if count > 1 {
                        pipe.atomic().publish(kv.key, kv.value.as_ref());
                    } else {
                        pipe.publish(kv.key, kv.value.as_ref());
                    }
                }
                super::DataType::String => {
                    if count > 1 {
                        pipe.atomic().set(kv.key, kv.value.as_ref());
                    } else {
                        pipe.set(kv.key, kv.value.as_ref());
                    }
                }
            }
        }

        let byte_size = kvs.metadata.events_byte_size();
        let data_type = self.data_type;

        Box::pin(async move {
            let ConnectionState {
                connection: mut conn,
                generation,
            } = redis_conn.get_connection_manager().await?;

            match pipe.query_async(&mut conn).await {
                Ok(event_status) => Ok(RedisResponse {
                    event_status,
                    data_type,
                    events_byte_size: kvs.metadata.into_events_estimated_json_encoded_byte_size(),
                    byte_size,
                }),
                Err(error) => Err(RedisSinkError::SendError {
                    source: error,
                    generation,
                }),
            }
        })
    }
}

pub(super) struct RedisResponse {
    pub event_status: Vec<bool>,
    pub data_type: DataType,
    pub events_byte_size: GroupedCountByteSize,
    pub byte_size: usize,
}

impl RedisResponse {
    pub(super) fn is_successful(&self) -> bool {
        // For Channel (pub/sub), PUBLISH returns the number of subscribers that received the
        // message. Zero subscribers is valid — the consumer may have momentarily dropped its
        // subscription — so we never treat it as a failure.
        matches!(self.data_type, DataType::Channel) || self.event_status.iter().all(|x| *x)
    }
}

impl DriverResponse for RedisResponse {
    fn event_status(&self) -> EventStatus {
        if self.is_successful() {
            EventStatus::Delivered
        } else {
            EventStatus::Errored
        }
    }

    fn events_sent(&self) -> &GroupedCountByteSize {
        &self.events_byte_size
    }

    fn bytes_sent(&self) -> Option<usize> {
        Some(self.byte_size)
    }
}
