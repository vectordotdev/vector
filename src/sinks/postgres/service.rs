use std::{
    num::NonZeroUsize,
    task::{Context, Poll},
};

use futures::future::BoxFuture;
use snafu::{ResultExt, Snafu};
use sqlx::{Pool, Postgres, types::Json};
use tower::Service;
use vector_lib::{
    EstimatedJsonEncodedSizeOf,
    codecs::JsonSerializerConfig,
    event::{Event, EventFinalizers, EventStatus, Finalizable},
    internal_event::{ComponentEventsDropped, INTENTIONAL, emit},
    request_metadata::{GroupedCountByteSize, MetaDescriptive, RequestMetadata},
    stream::DriverResponse,
};

use crate::{
    internal_events::EndpointBytesSent,
    sinks::prelude::{RequestMetadataBuilder, RetryLogic},
};

const POSTGRES_PROTOCOL: &str = "postgres";

#[derive(Clone)]
pub(super) struct PostgresRetryLogic;

impl RetryLogic for PostgresRetryLogic {
    type Error = PostgresServiceError;
    type Request = PostgresRequest;
    type Response = PostgresResponse;

    fn is_retriable_error(&self, error: &Self::Error) -> bool {
        let PostgresServiceError::Postgres {
            source: postgres_error,
        } = error
        else {
            return false;
        };

        matches!(
            postgres_error,
            sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum OnConflict {
    Error,

    DoNothing,

    DoUpdate {
        primary_keys: String,

        update_columns: String,

        order_columns: String,

        ordering_direction: String,
    },
}

#[derive(Clone)]
pub(super) struct PostgresService {
    connection_pool: Pool<Postgres>,
    table: String,
    endpoint: String,
    on_conflict: OnConflict,
}

impl PostgresService {
    pub(super) const fn new(
        connection_pool: Pool<Postgres>,
        table: String,
        endpoint: String,
        on_conflict: OnConflict,
    ) -> Self {
        Self {
            connection_pool,
            table,
            endpoint,
            on_conflict,
        }
    }
}

#[derive(Clone)]
pub(super) struct PostgresRequest {
    pub events: Vec<Event>,
    pub finalizers: EventFinalizers,
    pub metadata: RequestMetadata,
}

impl TryFrom<Vec<Event>> for PostgresRequest {
    type Error = String;

    fn try_from(mut events: Vec<Event>) -> Result<Self, Self::Error> {
        let finalizers = events.take_finalizers();
        let metadata_builder = RequestMetadataBuilder::from_events(&events);
        let events_size = NonZeroUsize::new(events.estimated_json_encoded_size_of().get())
            .ok_or("payload should never be zero length")?;
        let metadata = metadata_builder.with_request_size(events_size);
        Ok(PostgresRequest {
            events,
            finalizers,
            metadata,
        })
    }
}

impl Finalizable for PostgresRequest {
    fn take_finalizers(&mut self) -> EventFinalizers {
        self.finalizers.take_finalizers()
    }
}

impl MetaDescriptive for PostgresRequest {
    fn get_metadata(&self) -> &RequestMetadata {
        &self.metadata
    }

    fn metadata_mut(&mut self) -> &mut RequestMetadata {
        &mut self.metadata
    }
}

pub(super) struct PostgresResponse {
    metadata: RequestMetadata,
}

impl DriverResponse for PostgresResponse {
    fn event_status(&self) -> EventStatus {
        EventStatus::Delivered
    }

    fn events_sent(&self) -> &GroupedCountByteSize {
        self.metadata.events_estimated_json_encoded_byte_size()
    }

    fn bytes_sent(&self) -> Option<usize> {
        Some(self.metadata.request_encoded_size())
    }
}

#[derive(Debug, Snafu)]
pub(super) enum PostgresServiceError {
    #[snafu(display("Database error: {source}"))]
    Postgres { source: sqlx::Error },

    #[snafu(display("Serialization error: {source}"))]
    VectorCommon { source: vector_common::Error },
}

impl Service<PostgresRequest> for PostgresService {
    type Response = PostgresResponse;
    type Error = PostgresServiceError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _cx: &mut Context) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: PostgresRequest) -> Self::Future {
        let service = self.clone();
        let future = async move {
            let table = service.table;
            let metadata = request.metadata;
            let event_count = request.events.len();
            let json_serializer = JsonSerializerConfig::default().build();
            let serialized_values = request
                .events
                .into_iter()
                .map(|event| json_serializer.to_json_value(event))
                .collect::<Result<Vec<_>, _>>()
                .context(VectorCommonSnafu)?;

            let select_clause = match &service.on_conflict {
                OnConflict::Error => "",
                OnConflict::DoNothing => "",
                OnConflict::DoUpdate { primary_keys, .. } => {
                    &format!(" DISTINCT ON ({primary_keys})")
                }
            };

            let select_clause_tail = match &service.on_conflict {
                OnConflict::Error => "",
                OnConflict::DoNothing => "",
                OnConflict::DoUpdate {
                    order_columns,
                    ordering_direction,
                    ..
                } => &format!(" ORDER BY {order_columns} {ordering_direction}"),
            };

            let conflict_clause = match &service.on_conflict {
                OnConflict::Error => "",
                OnConflict::DoNothing => " ON CONFLICT DO NOTHING",
                OnConflict::DoUpdate {
                    primary_keys,
                    update_columns,
                    ..
                } => &format!(" ON CONFLICT ({primary_keys}) DO UPDATE SET {update_columns}"),
            };

            let result = sqlx::query(&format!(
                "INSERT INTO {table} SELECT{select_clause} * FROM jsonb_populate_recordset(NULL::{table}, $1){select_clause_tail}{conflict_clause}"
            ))
            .bind(Json(serialized_values))
            .execute(&service.connection_pool)
            .await
            .context(PostgresSnafu)?;

            if matches!(
                service.on_conflict,
                OnConflict::DoNothing | OnConflict::DoUpdate { .. }
            ) {
                let inserted = usize::try_from(result.rows_affected()).unwrap_or(usize::MAX);
                let skipped = event_count.saturating_sub(inserted);
                if skipped > 0 {
                    emit(ComponentEventsDropped::<INTENTIONAL> {
                        count: skipped,
                        reason: "Row conflicts with an existing row.",
                    });
                }
            }

            emit(EndpointBytesSent {
                byte_size: metadata.request_encoded_size(),
                protocol: POSTGRES_PROTOCOL,
                endpoint: &service.endpoint,
            });

            Ok(PostgresResponse { metadata })
        };

        Box::pin(future)
    }
}
