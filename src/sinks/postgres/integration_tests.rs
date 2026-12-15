use std::future::ready;

use chrono::{DateTime, Utc};
use futures::stream;
use ordered_float::NotNan;
use serde::{Deserialize, Serialize};
use sqlx::{Connection, FromRow, PgConnection, Row};
use vector_lib::event::{
    BatchNotifier, BatchStatus, BatchStatusReceiver, Event, LogEvent, Metric, MetricKind,
    MetricValue,
};
use vrl::event_path;

use crate::{
    config::{SinkConfig, SinkContext},
    event::{ObjectMap, TraceEvent, Value},
    sinks::{postgres::PostgresConfig, util::test::load_sink},
    test_util::{
        addr::next_addr,
        components::{
            COMPONENT_ERROR_TAGS, run_and_assert_sink_compliance, run_and_assert_sink_error,
        },
        integration::postgres::pg_url,
        random_table_name, trace_init,
    },
};

const POSTGRES_SINK_TAGS: [&str; 2] = ["endpoint", "protocol"];

fn timestamp() -> DateTime<Utc> {
    let timestamp = Utc::now();
    // Postgres does not support nanosecond-resolution, so we truncate the timestamp to microsecond-resolution.
    // https://www.postgresql.org/docs/current/datatype-datetime.html
    DateTime::from_timestamp_micros(timestamp.timestamp_micros()).unwrap()
}

fn create_event_with_host(id: i64, host: &str) -> Event {
    let mut event = LogEvent::from("raw log line");
    event.insert(event_path!("id"), id);
    event.insert(event_path!("host"), host);
    let event_payload = event.clone().into_parts().0;
    event.insert(event_path!("payload"), event_payload);
    event.insert(event_path!("timestamp"), timestamp());
    event.into()
}

fn create_event(id: i64) -> Event {
    create_event_with_host(id, "example.com")
}

fn create_event_with_notifier(id: i64) -> (Event, BatchStatusReceiver) {
    let (batch, receiver) = BatchNotifier::new_with_receiver();
    let event = create_event(id).with_batch_notifier(&batch);
    (event, receiver)
}

fn create_events(count: usize) -> (Vec<Event>, BatchStatusReceiver) {
    let count = i64::try_from(count).expect("test event count fits in i64");
    let mut events = (0..count).map(create_event).collect::<Vec<_>>();
    let receiver = BatchNotifier::apply_to(&mut events);
    (events, receiver)
}

fn create_metric(name: &str) -> Metric {
    Metric::new(
        name,
        MetricKind::Absolute,
        MetricValue::Counter { value: 1.0 },
    )
    .with_namespace(Some("vector"))
    .with_tags(Some(metric_tags!("some_tag" => "some_value")))
    .with_timestamp(Some(timestamp()))
}

fn create_span(resource: &str) -> ObjectMap {
    ObjectMap::from([
        ("service".into(), Value::from("a_service")),
        ("name".into(), Value::from("a_name")),
        ("resource".into(), Value::from(resource)),
        ("type".into(), Value::from("a_type")),
        ("trace_id".into(), Value::Integer(123)),
        ("span_id".into(), Value::Integer(456)),
        ("parent_id".into(), Value::Integer(789)),
        ("start".into(), Value::from(timestamp())),
        ("duration".into(), Value::Integer(1_000_000)),
        ("error".into(), Value::Integer(404)),
        (
            "meta".into(),
            Value::Object(ObjectMap::from([
                ("foo".into(), Value::from("bar")),
                ("bar".into(), Value::from("baz")),
            ])),
        ),
        (
            "metrics".into(),
            Value::Object(ObjectMap::from([
                ("a_metric".into(), Value::Float(NotNan::new(0.577).unwrap())),
                ("_top_level".into(), Value::Float(NotNan::new(1.0).unwrap())),
            ])),
        ),
    ])
}

fn create_trace(resource: &str) -> TraceEvent {
    let mut t = TraceEvent::default();
    t.insert(event_path!("trace_id"), Value::Integer(123));
    t.insert(
        event_path!("spans"),
        Value::Array(vec![Value::from(create_span(resource))]),
    );
    t
}

#[derive(Debug, Serialize, Deserialize, FromRow)]
struct TestEvent {
    id: i64,
    host: String,
    timestamp: DateTime<Utc>,
    message: String,
    payload: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize, FromRow)]
struct TestCounterMetric {
    name: String,
    namespace: String,
    tags: serde_json::Value,
    timestamp: DateTime<Utc>,
    kind: String,
    counter: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize, FromRow)]
struct TestTrace {
    trace_id: i64,
    spans: Vec<TestTraceSpan>,
}

#[derive(Debug, Serialize, Deserialize, sqlx::Type, FromRow)]
#[sqlx(type_name = "trace_span")]
struct TestTraceSpan {
    service: String,
    name: String,
    resource: String,
    r#type: String,
    trace_id: i64,
    span_id: i64,
    parent_id: i64,
    start: DateTime<Utc>,
    duration: i64,
    error: i64,
    meta: serde_json::Value,
    metrics: serde_json::Value,
}

async fn prepare_config() -> (PostgresConfig, String, PgConnection) {
    let table = random_table_name();
    let endpoint = pg_url();
    let config_str = format!(
        r#"
            endpoint = "{endpoint}"
            table = "{table}"
            batch.max_events = 1
        "#,
    );
    let (config, _) = load_sink::<PostgresConfig>(&config_str).unwrap();

    let connection = PgConnection::connect(endpoint.as_str())
        .await
        .expect("Failed to connect to Postgres");

    (config, table, connection)
}

async fn prepare_upsert_config(
    primary_keys: Vec<&str>,
    update_columns: Vec<&str>,
    order_columns: Vec<(&str, &str)>,
    max_events: usize,
) -> (PostgresConfig, String, PgConnection) {
    let table = random_table_name();
    let endpoint = pg_url();

    let mut order_columns_str = String::new();
    for (nth, (column, order)) in order_columns.iter().enumerate() {
        if nth != 0 {
            order_columns_str.push('\n');
        }

        order_columns_str.push_str("[[do_update.order_columns]]\n");
        order_columns_str.push_str(column);
        order_columns_str.push_str(" = \"");
        order_columns_str.push_str(order);
        order_columns_str.push('"');
    }

    let config_str = format!(
        r#"
            endpoint = "{endpoint}"
            table = "{table}"
            batch.max_events = {max_events}

            on_conflict = "do_update"
            do_update.primary_keys = {primary_keys:?}
            do_update.update_columns = {update_columns:?}
            {order_columns_str}
        "#
    );

    let (config, _) = load_sink::<PostgresConfig>(&config_str).unwrap();

    let connection = PgConnection::connect(endpoint.as_str())
        .await
        .expect("Failed to connect to Postgres");

    (config, table, connection)
}

#[tokio::test]
async fn healthcheck_passes() {
    trace_init();
    let (config, _table, _connection) = prepare_config().await;
    let (_sink, healthcheck) = config
        .build(SinkContext::default())
        .await
        .expect("sink should build successfully");
    assert!(healthcheck.await.is_ok());
}

#[tokio::test]
async fn healthcheck_fails_unknown_host() {
    trace_init();

    let table = random_table_name();
    let endpoint = "postgres://unknown_host".to_string();
    let config_str = format!(
        r#"
            endpoint = "{endpoint}"
            table = "{table}"
        "#,
    );
    let (config, cx) = load_sink::<PostgresConfig>(&config_str).unwrap();

    let (_sink, healthcheck) = config
        .build(cx)
        .await
        .expect("sink should build successfully");
    assert!(healthcheck.await.is_err());
}

#[tokio::test(start_paused = true)]
async fn healthcheck_fails_timed_out() {
    trace_init();

    let (_guard, free_addr) = next_addr();
    let endpoint = format!("postgres://{free_addr}");
    let table = random_table_name();
    let config_str = format!(
        r#"
            endpoint = "{endpoint}"
            table = "{table}"
        "#,
    );
    let (config, cx) = load_sink::<PostgresConfig>(&config_str).unwrap();

    let (_sink, healthcheck) = config
        .build(cx)
        .await
        .expect("sink should build successfully");
    assert!(healthcheck.await.is_err());
}

#[tokio::test]
async fn insert_single_event() {
    trace_init();

    let (config, table, mut connection) = prepare_config().await;
    let (sink, _hc) = config.build(SinkContext::default()).await.unwrap();
    let create_table_sql = format!(
        "CREATE TABLE {table} (id BIGINT, host TEXT, timestamp TIMESTAMPTZ, message TEXT, payload JSONB)"
    );
    sqlx::query(&create_table_sql)
        .execute(&mut connection)
        .await
        .unwrap();

    let (input_event, mut receiver) = create_event_with_notifier(0);
    let input_log_event = input_event.clone().into_log();
    let expected_value = serde_json::to_value(&input_log_event).unwrap();

    run_and_assert_sink_compliance(sink, stream::once(ready(input_event)), &POSTGRES_SINK_TAGS)
        .await;
    // We drop the event to notify the receiver that the batch was delivered.
    std::mem::drop(input_log_event);
    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

    let select_all_sql = format!("SELECT * FROM {table}");
    let actual_event: TestEvent = sqlx::query_as(&select_all_sql)
        .fetch_one(&mut connection)
        .await
        .unwrap();
    let actual_value = serde_json::to_value(actual_event).unwrap();
    assert_eq!(expected_value, actual_value);
}

#[tokio::test]
async fn upsert_single_event_without_conflict() {
    trace_init();

    let (config, table, mut connection) = prepare_upsert_config(
        vec!["id"],
        vec!["host", "timestamp", "message", "payload"],
        vec![("id", "asc"), ("timestamp", "asc")],
        1,
    )
    .await;

    let (sink, _hc) = config.build(SinkContext::default()).await.unwrap();
    let create_table_sql = format!(
        "CREATE TABLE {table} (id BIGINT PRIMARY KEY, host TEXT, timestamp TIMESTAMPTZ, message TEXT, payload JSONB)"
    );
    sqlx::query(&create_table_sql)
        .execute(&mut connection)
        .await
        .unwrap();

    let (input_event, mut receiver) = create_event_with_notifier(0);
    let input_log_event = input_event.clone().into_log();
    let expected_value = serde_json::to_value(&input_log_event).unwrap();

    run_and_assert_sink_compliance(sink, stream::once(ready(input_event)), &POSTGRES_SINK_TAGS)
        .await;
    // We drop the event to notify the receiver that the batch was delivered.
    std::mem::drop(input_log_event);
    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

    let select_all_sql = format!("SELECT * FROM {table}");
    let actual_event: TestEvent = sqlx::query_as(&select_all_sql)
        .fetch_one(&mut connection)
        .await
        .unwrap();
    let actual_value = serde_json::to_value(actual_event).unwrap();
    assert_eq!(expected_value, actual_value);
}

#[tokio::test]
async fn insert_multiple_events() {
    trace_init();

    let (config, table, mut connection) = prepare_config().await;
    let (sink, _hc) = config.build(SinkContext::default()).await.unwrap();
    let create_table_sql = format!(
        "CREATE TABLE {table} (id BIGINT, host TEXT, timestamp TIMESTAMPTZ, message TEXT, payload JSONB)"
    );
    sqlx::query(&create_table_sql)
        .execute(&mut connection)
        .await
        .unwrap();

    let (input_events, mut receiver) = create_events(100);
    let input_log_events = input_events
        .clone()
        .into_iter()
        .map(Event::into_log)
        .collect::<Vec<_>>();
    let expected_values = input_log_events
        .iter()
        .map(|event| serde_json::to_value(event).unwrap())
        .collect::<Vec<_>>();
    run_and_assert_sink_compliance(sink, stream::iter(input_events), &POSTGRES_SINK_TAGS).await;
    // We drop the event to notify the receiver that the batch was delivered.
    std::mem::drop(input_log_events);
    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

    let select_all_sql = format!("SELECT * FROM {table} ORDER BY id");
    let actual_events: Vec<TestEvent> = sqlx::query_as(&select_all_sql)
        .fetch_all(&mut connection)
        .await
        .unwrap();
    let actual_values = actual_events
        .iter()
        .map(|event| serde_json::to_value(event).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(expected_values, actual_values);
}

#[tokio::test]
async fn upsert_multiple_events_without_conflict() {
    trace_init();

    let (config, table, mut connection) = prepare_upsert_config(
        vec!["id"],
        vec!["host", "timestamp", "message", "payload"],
        vec![("id", "asc"), ("timestamp", "asc")],
        1,
    )
    .await;

    let (sink, _hc) = config.build(SinkContext::default()).await.unwrap();
    let create_table_sql = format!(
        "CREATE TABLE {table} (id BIGINT PRIMARY KEY, host TEXT, timestamp TIMESTAMPTZ, message TEXT, payload JSONB)"
    );
    sqlx::query(&create_table_sql)
        .execute(&mut connection)
        .await
        .unwrap();

    let (input_events, mut receiver) = create_events(100);
    let input_log_events = input_events
        .clone()
        .into_iter()
        .map(Event::into_log)
        .collect::<Vec<_>>();
    let expected_values = input_log_events
        .iter()
        .map(|event| serde_json::to_value(event).unwrap())
        .collect::<Vec<_>>();
    run_and_assert_sink_compliance(sink, stream::iter(input_events), &POSTGRES_SINK_TAGS).await;
    // We drop the event to notify the receiver that the batch was delivered.
    std::mem::drop(input_log_events);
    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

    let select_all_sql = format!("SELECT * FROM {table} ORDER BY id");
    let actual_events: Vec<TestEvent> = sqlx::query_as(&select_all_sql)
        .fetch_all(&mut connection)
        .await
        .unwrap();
    let actual_values = actual_events
        .iter()
        .map(|event| serde_json::to_value(event).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(expected_values, actual_values);
}

#[tokio::test]
async fn insert_metric() {
    trace_init();

    let (config, table, mut connection) = prepare_config().await;
    let (sink, _hc) = config.build(SinkContext::default()).await.unwrap();
    let create_table_sql = format!(
        "CREATE TABLE {table} (name TEXT, namespace TEXT, tags JSONB, timestamp TIMESTAMPTZ,
        kind TEXT, counter JSONB)"
    );
    sqlx::query(&create_table_sql)
        .execute(&mut connection)
        .await
        .unwrap();

    let metric = create_metric("counter");
    let expected_metric_value = serde_json::to_value(&metric).unwrap();
    let input_event = Event::from(metric);

    run_and_assert_sink_compliance(sink, stream::once(ready(input_event)), &POSTGRES_SINK_TAGS)
        .await;

    let select_all_sql = format!("SELECT * FROM {table}");
    let inserted_metric: TestCounterMetric = sqlx::query_as(&select_all_sql)
        .fetch_one(&mut connection)
        .await
        .unwrap();
    let inserted_metric_value = serde_json::to_value(&inserted_metric).unwrap();
    assert_eq!(inserted_metric_value, expected_metric_value);
}

#[tokio::test]
async fn insert_trace() {
    trace_init();

    let (config, table, mut connection) = prepare_config().await;
    let (sink, _hc) = config.build(SinkContext::default()).await.unwrap();
    let drop_type_sql = "DROP TYPE IF EXISTS trace_span CASCADE";
    sqlx::query(drop_type_sql)
        .execute(&mut connection)
        .await
        .unwrap();
    let create_trace_span_type_sql = "CREATE TYPE trace_span AS
        (service TEXT, name TEXT, resource TEXT, type TEXT, trace_id BIGINT,
        span_id BIGINT, parent_id BIGINT, start TIMESTAMPTZ, duration BIGINT,
        error BIGINT, meta JSONB, metrics JSONB)";
    sqlx::query(create_trace_span_type_sql)
        .execute(&mut connection)
        .await
        .unwrap();
    let create_table_sql = format!("CREATE TABLE {table} (trace_id BIGINT, spans trace_span[])");
    sqlx::query(&create_table_sql)
        .execute(&mut connection)
        .await
        .unwrap();

    let trace = create_trace("a_resource");
    let expected_trace_value = serde_json::to_value(&trace).unwrap();
    let input_event = Event::from(trace);

    run_and_assert_sink_compliance(sink, stream::once(ready(input_event)), &POSTGRES_SINK_TAGS)
        .await;

    let select_all_sql = format!("SELECT * FROM {table}");
    let inserted_trace: TestTrace = sqlx::query_as(&select_all_sql)
        .fetch_one(&mut connection)
        .await
        .unwrap();
    let inserted_trace_value = serde_json::to_value(&inserted_trace).unwrap();
    assert_eq!(inserted_trace_value, expected_trace_value);
}

// Using null::{table} with jsonb_populate_recordset does not work well with default values,
// it is like inserting null values explicitly, it doesn't use table's default values.
#[tokio::test]
async fn default_columns_are_not_populated() {
    trace_init();

    let (config, table, mut connection) = prepare_config().await;
    let (sink, _hc) = config.build(SinkContext::default()).await.unwrap();
    let create_table_sql = format!(
        "CREATE TABLE {table} (id BIGINT, not_existing_field TEXT DEFAULT 'default_value')"
    );
    sqlx::query(&create_table_sql)
        .execute(&mut connection)
        .await
        .unwrap();

    let (input_event, mut receiver) = create_event_with_notifier(0);
    run_and_assert_sink_compliance(
        sink,
        stream::once(ready(input_event.clone())),
        &POSTGRES_SINK_TAGS,
    )
    .await;
    // We drop the event to notify the receiver that the batch was delivered.
    std::mem::drop(input_event);
    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

    let select_all_sql = format!("SELECT not_existing_field FROM {table}");
    let inserted_not_existing_field: (Option<String>,) = sqlx::query_as(&select_all_sql)
        .fetch_one(&mut connection)
        .await
        .unwrap();
    assert_eq!(inserted_not_existing_field.0, None);
}

#[tokio::test]
async fn extra_fields_are_ignored() {
    trace_init();

    let (config, table, mut connection) = prepare_config().await;
    let (sink, _hc) = config.build(SinkContext::default()).await.unwrap();
    let create_table_sql = format!("CREATE TABLE {table} (message TEXT)");
    sqlx::query(&create_table_sql)
        .execute(&mut connection)
        .await
        .unwrap();

    let (input_event, mut receiver) = create_event_with_notifier(0);
    let input_log_event = input_event.clone().into_log();
    let expected_value = input_log_event
        .get_message()
        .unwrap()
        .to_str_lossy()
        .unwrap()
        .into_owned();

    run_and_assert_sink_compliance(sink, stream::once(ready(input_event)), &POSTGRES_SINK_TAGS)
        .await;
    // We drop the event to notify the receiver that the batch was delivered.
    std::mem::drop(input_log_event);
    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

    let select_all_sql = format!("SELECT * FROM {table}");
    let actual_value: (String,) = sqlx::query_as(&select_all_sql)
        .fetch_one(&mut connection)
        .await
        .unwrap();
    assert_eq!(expected_value, actual_value.0);
}

#[tokio::test]
async fn insertion_fails_required_field_is_not_present() {
    trace_init();

    let (config, table, mut connection) = prepare_config().await;
    let (sink, _hc) = config.build(SinkContext::default()).await.unwrap();
    let create_table_sql =
        format!("CREATE TABLE {table} (message TEXT, not_existing_field TEXT NOT NULL)");
    sqlx::query(&create_table_sql)
        .execute(&mut connection)
        .await
        .unwrap();

    let (input_event, mut receiver) = create_event_with_notifier(0);

    run_and_assert_sink_error(
        sink,
        stream::once(ready(input_event.clone())),
        &COMPONENT_ERROR_TAGS,
    )
    .await;
    // We drop the event to notify the receiver that the batch was delivered.
    std::mem::drop(input_event);
    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Rejected));

    // We ensure that the event was not inserted.
    let select_all_sql = format!("SELECT * FROM {table}");
    let first_row: Option<(String, String)> = sqlx::query_as(&select_all_sql)
        .fetch_optional(&mut connection)
        .await
        .unwrap();
    assert_eq!(first_row, None);
}

#[tokio::test]
async fn insertion_fails_missing_table() {
    trace_init();

    let table = "missing_table".to_string();
    let (mut config, _, _) = prepare_config().await;
    config.table = table.clone();

    let (sink, _hc) = config.build(SinkContext::default()).await.unwrap();
    let (input_event, mut receiver) = create_event_with_notifier(0);

    run_and_assert_sink_error(
        sink,
        stream::once(ready(input_event)),
        &COMPONENT_ERROR_TAGS,
    )
    .await;
    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Rejected));
}

#[tokio::test]
async fn insertion_fails_primary_key_violation() {
    trace_init();

    let (config, table, mut connection) = prepare_config().await;
    let (sink, _hc) = config.build(SinkContext::default()).await.unwrap();
    let create_table_sql = format!(
        "CREATE TABLE {table} (id BIGINT PRIMARY KEY, host TEXT, timestamp TIMESTAMPTZ, message TEXT, payload JSONB)"
    );
    sqlx::query(&create_table_sql)
        .execute(&mut connection)
        .await
        .unwrap();

    let event = create_event(0);
    run_and_assert_sink_error(
        sink,
        // We send the same event twice to trigger a primary key violation on column `id`.
        stream::iter(vec![event.clone(), event]),
        &COMPONENT_ERROR_TAGS,
    )
    .await;
}

#[tokio::test]
async fn insertion_skips_conflicting_rows_with_on_conflict_do_nothing() {
    trace_init();

    let table = random_table_name();
    let endpoint = pg_url();
    let config_str = format!(
        r#"
            endpoint = "{endpoint}"
            table = "{table}"
            on_conflict = "do_nothing"
        "#,
    );
    let (config, _) = load_sink::<PostgresConfig>(&config_str).unwrap();
    let mut connection = PgConnection::connect(endpoint.as_str())
        .await
        .expect("Failed to connect to Postgres");
    let (sink, _hc) = config.build(SinkContext::default()).await.unwrap();
    let create_table_sql = format!(
        "CREATE TABLE {table} (id BIGINT PRIMARY KEY, host TEXT, timestamp TIMESTAMPTZ, message TEXT, payload JSONB)"
    );
    sqlx::query(&create_table_sql)
        .execute(&mut connection)
        .await
        .unwrap();
    let insert_existing_sql = format!("INSERT INTO {table} (id, host) VALUES (1, 'existing')");
    sqlx::query(&insert_existing_sql)
        .execute(&mut connection)
        .await
        .unwrap();

    let mut events = [0, 1, 2, 2].map(create_event).to_vec();
    let mut receiver = BatchNotifier::apply_to(&mut events);

    run_and_assert_sink_compliance(sink, stream::iter(events), &POSTGRES_SINK_TAGS).await;
    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

    let select_sql = format!("SELECT id, host FROM {table} ORDER BY id");
    let rows: Vec<(i64, Option<String>)> = sqlx::query_as(&select_sql)
        .fetch_all(&mut connection)
        .await
        .unwrap();
    assert_eq!(
        rows,
        vec![
            (0, Some("example.com".to_owned())),
            (1, Some("existing".to_owned())),
            (2, Some("example.com".to_owned())),
        ]
    );
}

#[tokio::test]
async fn upsert_two_events_with_primary_key_violation_succeeds() {
    trace_init();

    let (config, table, mut connection) = prepare_upsert_config(
        vec!["id"],
        vec!["host", "timestamp", "message", "payload"],
        vec![("id", "asc"), ("timestamp", "asc")],
        1,
    )
    .await;

    let (sink, _hc) = config.build(SinkContext::default()).await.unwrap();
    let create_table_sql = format!(
        "CREATE TABLE {table} (id BIGINT PRIMARY KEY, host TEXT, timestamp TIMESTAMPTZ, message TEXT, payload JSONB)"
    );
    sqlx::query(&create_table_sql)
        .execute(&mut connection)
        .await
        .unwrap();

    let (accept_event, mut accept_receiver) = create_event_with_notifier(0);
    let (replace_event, mut replace_receiver) = create_event_with_notifier(0);

    let input_events = vec![accept_event, replace_event];

    let input_log_events = input_events
        .clone()
        .into_iter()
        .map(Event::into_log)
        .collect::<Vec<_>>();

    let expected_value = serde_json::to_value(&input_log_events[1]).unwrap();

    run_and_assert_sink_compliance(sink, stream::iter(input_events), &POSTGRES_SINK_TAGS).await;

    // We drop the event to notify the receivers that the batch was delivered.
    std::mem::drop(input_log_events);
    assert_eq!(accept_receiver.try_recv(), Ok(BatchStatus::Delivered));
    assert_eq!(replace_receiver.try_recv(), Ok(BatchStatus::Delivered));

    let select_all_sql = format!("SELECT * FROM {table}");
    let actual_event: TestEvent = sqlx::query_as(&select_all_sql)
        .fetch_one(&mut connection)
        .await
        .unwrap();
    let actual_value = serde_json::to_value(actual_event).unwrap();
    assert_eq!(expected_value, actual_value);
}

#[tokio::test]
async fn upsert_two_events_with_primary_key_violation_within_same_batch() {
    trace_init();

    let (config, table, mut connection) = prepare_upsert_config(
        vec!["id"],
        vec!["host", "timestamp", "message", "payload"],
        vec![("id", "asc"), ("timestamp", "asc")],
        2,
    )
    .await;

    let (sink, _hc) = config.build(SinkContext::default()).await.unwrap();
    let create_table_sql = format!(
        "CREATE TABLE {table} (id BIGINT PRIMARY KEY, host TEXT, timestamp TIMESTAMPTZ, message TEXT, payload JSONB)"
    );
    sqlx::query(&create_table_sql)
        .execute(&mut connection)
        .await
        .unwrap();

    let mut input_events = vec![
        create_event_with_host(0, "host-stored.com"),
        create_event_with_host(0, "host-ignored.com"),
    ];
    let mut receiver = BatchNotifier::apply_to(&mut input_events);

    let input_log_events = input_events
        .clone()
        .into_iter()
        .map(Event::into_log)
        .collect::<Vec<_>>();

    let expected_value = serde_json::to_value(&input_log_events[0]).unwrap();

    run_and_assert_sink_compliance(sink, stream::iter(input_events), &POSTGRES_SINK_TAGS).await;

    // We drop the event to notify the receiver that the batch was delivered.
    std::mem::drop(input_log_events);
    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

    let select_all_sql = format!("SELECT * FROM {table}");
    let actual_event: TestEvent = sqlx::query_as(&select_all_sql)
        .fetch_one(&mut connection)
        .await
        .unwrap();
    let actual_value = serde_json::to_value(actual_event).unwrap();
    assert_eq!(expected_value, actual_value);
}

#[tokio::test]
async fn upsert_fails_on_unquoted_field() {
    trace_init();

    let (config, table, mut connection) = prepare_upsert_config(
        vec!["id"],
        vec!["column with spaces"],
        vec![("id", "asc"), ("timestamp", "asc")],
        1,
    )
    .await;

    let (sink, _hc) = config.build(SinkContext::default()).await.unwrap();
    let create_table_sql = format!(
        r#"CREATE TABLE {table} (id BIGINT PRIMARY KEY, host TEXT, timestamp TIMESTAMPTZ, message TEXT, payload JSONB, "column with spaces" TEXT NOT NULL)"#
    );
    sqlx::query(&create_table_sql)
        .execute(&mut connection)
        .await
        .unwrap();

    let (mut fail_event, mut fail_receiver) = create_event_with_notifier(0);
    fail_event
        .as_mut_log()
        .insert(event_path!("column with spaces"), "bad");

    let fail_log = fail_event.clone().into_log();

    run_and_assert_sink_error(sink, stream::once(ready(fail_event)), &COMPONENT_ERROR_TAGS).await;

    // We drop the event to notify the receivers that the batch was delivered.
    std::mem::drop(fail_log);

    assert_eq!(fail_receiver.try_recv(), Ok(BatchStatus::Rejected));
}

#[tokio::test]
async fn upsert_success_on_quoted_field() {
    trace_init();

    let (config, table, mut connection) = prepare_upsert_config(
        vec!["id"],
        vec![r#""column with spaces""#],
        vec![("id", "asc"), ("timestamp", "asc")],
        1,
    )
    .await;

    let (sink, _hc) = config.build(SinkContext::default()).await.unwrap();
    let create_table_sql = format!(
        r#"CREATE TABLE {table} (id BIGINT PRIMARY KEY, host TEXT, timestamp TIMESTAMPTZ, message TEXT, payload JSONB, "column with spaces" TEXT NOT NULL)"#
    );
    sqlx::query(&create_table_sql)
        .execute(&mut connection)
        .await
        .unwrap();

    let (mut accept_event, mut accept_receiver) = create_event_with_notifier(0);
    accept_event
        .as_mut_log()
        .insert(event_path!("column with spaces"), "good");

    let accept_log = accept_event.clone().into_log();

    run_and_assert_sink_compliance(sink, stream::once(ready(accept_event)), &POSTGRES_SINK_TAGS)
        .await;

    // We drop the event to notify the receivers that the batch was delivered.
    std::mem::drop(accept_log);

    assert_eq!(accept_receiver.try_recv(), Ok(BatchStatus::Delivered));

    let select_all_sql = format!("SELECT * FROM {table}");
    let actual_event = sqlx::query(&select_all_sql)
        .fetch_one(&mut connection)
        .await
        .unwrap();

    let column_with_spaces_value: String = actual_event
        .try_get("column with spaces")
        .expect("column does exist");

    assert_eq!(column_with_spaces_value, "good");
}

#[tokio::test]
async fn upsert_with_multi_column_primary_key_succeeds() {
    fn custom_create_event_with_notifier(
        id1: i64,
        id2: i64,
        host: &str,
    ) -> (Event, BatchStatusReceiver) {
        let mut event = LogEvent::from("raw log line");
        event.insert(event_path!("id1"), id1);
        event.insert(event_path!("id2"), id2);
        event.insert(event_path!("host"), host);
        let event_payload = event.clone().into_parts().0;
        event.insert(event_path!("payload"), event_payload);
        event.insert(event_path!("timestamp"), timestamp());

        let (batch, receiver) = BatchNotifier::new_with_receiver();
        let event = Into::<Event>::into(event).with_batch_notifier(&batch);
        (event, receiver)
    }

    trace_init();

    let (config, table, mut connection) = prepare_upsert_config(
        vec!["id1", "id2"],
        vec!["host", "timestamp", "message", "payload"],
        vec![("id1", "asc"), ("id2", "asc"), ("timestamp", "asc")],
        1,
    )
    .await;

    let (sink, _hc) = config.build(SinkContext::default()).await.unwrap();
    let create_table_sql = format!(
        "CREATE TABLE {table} (id1 BIGINT, id2 BIGINT, host TEXT, timestamp TIMESTAMPTZ, message TEXT, payload JSONB, PRIMARY KEY (id1, id2))"
    );
    sqlx::query(&create_table_sql)
        .execute(&mut connection)
        .await
        .unwrap();

    let (accept_event, mut accept_receiver) = custom_create_event_with_notifier(0, 1, "original");
    let (replace_event, mut replace_receiver) =
        custom_create_event_with_notifier(0, 1, "replacement");

    let input_events = vec![accept_event, replace_event];

    let input_log_events = input_events
        .clone()
        .into_iter()
        .map(Event::into_log)
        .collect::<Vec<_>>();

    run_and_assert_sink_compliance(sink, stream::iter(input_events), &POSTGRES_SINK_TAGS).await;

    // We drop the event to notify the receivers that the batch was delivered.
    std::mem::drop(input_log_events);
    assert_eq!(accept_receiver.try_recv(), Ok(BatchStatus::Delivered));
    assert_eq!(replace_receiver.try_recv(), Ok(BatchStatus::Delivered));

    let select_all_sql = format!("SELECT * FROM {table}");
    let actual_event = sqlx::query(&select_all_sql)
        .fetch_one(&mut connection)
        .await
        .unwrap();

    let host: String = actual_event.try_get("host").expect("column does exist");

    assert_eq!(host, "replacement");
}
