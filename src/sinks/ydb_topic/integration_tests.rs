use std::{panic::AssertUnwindSafe, time::Duration};

use bytes::Bytes;
use futures::FutureExt;
use tokio::time::{sleep, timeout};
use tower::Service;
use vector_lib::{finalization::EventFinalizers, request_metadata::RequestMetadata};
use ydb::{
    AnonymousCredentials, Client, ClientBuilder, Codec, ConsumerBuilder, CreateTopicOptionsBuilder,
};

use super::{
    config::{YdbAuthConfig, YdbTopicCodec, YdbTopicSinkConfig, parse_endpoint},
    service::YdbTopicRequest,
};
use crate::{
    config::{SinkConfig, SinkContext},
    test_util::{
        components::{SINK_TAGS, run_and_assert_sink_compliance},
        random_lines_with_stream, random_string, trace_init,
    },
};

const CONSUMER: &str = "vector-test-consumer";

fn ydb_endpoint() -> String {
    std::env::var("YDB_ENDPOINT").unwrap_or_else(|_| "grpc://ydb:2136/local".into())
}

// Discovery can succeed before the topic storage pool is online. Bound
// setup retries separately from the operation being tested and retain the
// last server error for diagnostics on a cold CI runner.
async fn wait_for_startup<T>(mut operation: impl AsyncFnMut() -> ydb::YdbResult<T>) -> T {
    let mut last_error = None;
    let result = timeout(Duration::from_secs(60), async {
        loop {
            match operation().await {
                Ok(value) => return value,
                Err(error) => last_error = Some(error),
            }
            sleep(Duration::from_millis(500)).await;
        }
    })
    .await;
    result.unwrap_or_else(|_| panic!("YDB fixture did not become ready: {last_error:?}"))
}

async fn client() -> Client {
    wait_for_startup(async || {
        ClientBuilder::new_from_connection_string(ydb_endpoint())
            .expect("valid connection string")
            .with_credentials(AnonymousCredentials::new())
            .build()
            .await
    })
    .await
}

async fn create_topic(client: &Client, topic: &str) {
    create_topic_with_codecs(client, topic, &[]).await;
}

async fn create_topic_with_codecs(client: &Client, topic: &str, codecs: &[Codec]) {
    let consumer = ConsumerBuilder::default()
        .name(CONSUMER.to_owned())
        .build()
        .expect("consumer");
    let mut options = CreateTopicOptionsBuilder::default();
    options
        .consumers(vec![consumer])
        .supported_codecs(codecs.to_vec());
    wait_for_startup(async || {
        client
            .topic_client()
            .create_topic(topic.to_owned(), options.build().expect("topic options"))
            .await
    })
    .await;
}

async fn read_messages(client: &Client, topic: &str, count: usize) -> Vec<String> {
    let mut reader = client
        .topic_client()
        .create_reader(CONSUMER, topic.to_owned())
        .await
        .expect("topic reader");

    let mut result = Vec::with_capacity(count);
    while result.len() < count {
        let batch = tokio::time::timeout(Duration::from_secs(30), reader.read_batch())
            .await
            .expect("timed out waiting for messages")
            .expect("read batch");
        let commit_marker = batch.get_commit_marker();
        for mut message in batch.messages {
            let data = message
                .read_and_take()
                .await
                .expect("message data")
                .unwrap_or_default();
            result.push(String::from_utf8(data).expect("utf-8 message"));
        }
        reader.commit(commit_marker).expect("commit");
    }
    result
}

fn random_topic() -> String {
    format!("vector-test-{}", random_string(10).to_lowercase())
}

/// Small batches exercise repeated writes through the same session.
fn sink_config(topic: &str, extra: &str) -> YdbTopicSinkConfig {
    serde_yaml::from_str(&format!(
        r#"
        endpoint: "{}"
        topic: "{topic}"
        producer_id: "vector-integration-test"
        encoding:
          codec: "text"
        batch:
          max_events: 100
        {extra}
        "#,
        ydb_endpoint()
    ))
    .expect("config")
}

async fn write_and_read(config: YdbTopicSinkConfig, num_events: usize) {
    trace_init();

    let client = client().await;
    create_topic(&client, &config.topic).await;
    check_delivery(&client, &config, num_events).await;
    client
        .topic_client()
        .drop_topic(config.topic)
        .await
        .expect("drop topic");
}

async fn check_delivery(client: &Client, config: &YdbTopicSinkConfig, num_events: usize) {
    let (sink, healthcheck) = config
        .build(SinkContext::default())
        .await
        .expect("sink should build");
    healthcheck.await.expect("healthcheck should pass");

    let (lines, events) = random_lines_with_stream(100, num_events, None);
    run_and_assert_sink_compliance(sink, events, &SINK_TAGS).await;

    let received = read_messages(client, &config.topic, num_events).await;
    assert_eq!(
        received, lines,
        "messages must be delivered once and in order"
    );
}

async fn write_and_read_with_codec(codec: YdbTopicCodec) {
    let config = YdbTopicSinkConfig {
        codec,
        ..sink_config(&random_topic(), "")
    };
    write_and_read(config, 10_000).await;
}

#[tokio::test]
async fn ydb_topic_raw() {
    write_and_read_with_codec(YdbTopicCodec::Raw).await;
}

#[tokio::test]
async fn ydb_topic_gzip() {
    write_and_read_with_codec(YdbTopicCodec::Gzip).await;
}

#[tokio::test]
async fn ydb_topic_auto_codec() {
    write_and_read_with_codec(YdbTopicCodec::Auto).await;
}

#[tokio::test]
async fn ydb_topic_single_request_in_flight() {
    let config = sink_config(&random_topic(), "request:\n          concurrency: none");
    write_and_read(config, 1_000).await;
}

#[tokio::test]
async fn ydb_topic_static_auth() {
    check_static_auth(true).await;
}

#[tokio::test]
async fn ydb_topic_static_auth_wrong_password() {
    check_static_auth(false).await;
}

async fn check_static_auth(valid_password: bool) {
    trace_init();
    let endpoint = url::Url::parse(&ydb_endpoint()).unwrap();
    assert!(
        matches!(
            endpoint.host_str(),
            Some("localhost" | "127.0.0.1" | "[::1]" | "ydb")
        ) && endpoint.path() == "/local"
            && endpoint.query().is_none(),
        "user management tests require a disposable local-ydb database"
    );
    let client = client().await;
    let topic = random_topic();
    create_topic(&client, &topic).await;
    let user = format!("vector{}", random_string(16).to_lowercase());
    let password = random_string(32);
    let mut query = client.query_client();
    query
        .exec(format!("CREATE USER {user} PASSWORD '{password}';"))
        .await
        .expect("create user");

    // Clean up even when a grant or an assertion fails.
    let check = AssertUnwindSafe(async {
        query
            .exec(format!(
                "GRANT CONNECT ON `/local` TO {user};
                 GRANT 'ydb.granular.describe_schema', 'ydb.granular.update_row'
                 ON `/local/{topic}` TO {user};"
            ))
            .await
            .expect("grant write access to the test topic");
        let mut config = sink_config(&topic, "");
        config.auth = YdbAuthConfig::Static {
            user: user.clone(),
            password: if valid_password {
                password
            } else {
                random_string(32)
            }
            .into(),
        };
        if valid_password {
            check_delivery(&client, &config, 100).await;
        } else {
            let (_sink, healthcheck) = config.build(SinkContext::default()).await.unwrap();
            let error = healthcheck.await.expect_err("healthcheck should fail");
            assert!(
                error.to_string().contains("Unauthorized"),
                "unexpected error: {error}"
            );
        }
    })
    .catch_unwind();
    let result = timeout(Duration::from_secs(60), check).await;
    let drop_topic = client.topic_client().drop_topic(topic).await;
    query
        .exec(format!("DROP USER {user};"))
        .await
        .expect("drop user");
    drop_topic.expect("drop topic");
    if let Err(panic) = result.expect("static authentication check timed out") {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn healthcheck_checks_the_selected_codec_and_partition() {
    let client = client().await;
    let topic = random_topic();
    create_topic_with_codecs(&client, &topic, &[Codec::RAW]).await;
    for (codec, partition_id, expected) in [
        (YdbTopicCodec::Raw, Some(0), true),
        (YdbTopicCodec::Auto, None, true),
        (YdbTopicCodec::Gzip, None, false),
        (YdbTopicCodec::Raw, Some(7), false),
    ] {
        let config = YdbTopicSinkConfig {
            partition_id,
            codec,
            ..sink_config(&topic, "")
        };
        let (_sink, healthcheck) = config.build(SinkContext::default()).await.unwrap();
        let result = healthcheck.await;
        assert_eq!(
            result.is_ok(),
            expected,
            "{codec:?} {partition_id:?}: {result:?}"
        );
    }
    client.topic_client().drop_topic(topic).await.unwrap();
}

#[tokio::test]
async fn missing_topic_fails_healthcheck_and_rejects_the_batch() {
    use vector_lib::event::{BatchNotifier, BatchStatus, Event, LogEvent};

    let mut config = sink_config(&random_topic(), "");
    config.request.retry_attempts = 0;
    let (sink, healthcheck) = config.build(SinkContext::default()).await.unwrap();
    assert!(healthcheck.await.is_err());

    // A definitive failure must not ask the upstream agent to redeliver.
    let (batch, status) = BatchNotifier::new_with_receiver();
    let event = Event::Log(LogEvent::from("missing topic")).with_batch_notifier(&batch);
    drop(batch);
    timeout(
        Duration::from_secs(15),
        sink.run(futures::stream::iter([event.into()])),
    )
    .await
    .expect("missing topic should fail promptly")
    .unwrap();
    assert_eq!(status.await, BatchStatus::Rejected);
}

fn request(body: &'static str) -> YdbTopicRequest {
    YdbTopicRequest::new(
        vec![Bytes::from_static(body.as_bytes())],
        EventFinalizers::default(),
        RequestMetadata::default(),
    )
}

#[tokio::test]
async fn retry_after_cancelled_wait_reuses_the_original_write() {
    let client = client().await;
    let topic = random_topic();
    create_topic(&client, &topic).await;
    let config = sink_config(&topic, "");
    let mut writer = config
        .build_writer(parse_endpoint(&config.endpoint).unwrap())
        .await
        .unwrap();

    let first = request("first");
    let outstanding = writer.call(first.clone());
    // The marker is acknowledged after the writer enqueues the first message.
    writer.call(request("before retry")).await.unwrap();
    drop(outstanding);
    writer.call(first).await.unwrap();
    writer.call(request("after retry")).await.unwrap();
    writer.shutdown().await;

    let received = read_messages(&client, &topic, 3).await;
    assert_eq!(received, ["first", "before retry", "after retry"]);
    client.topic_client().drop_topic(topic).await.unwrap();
}

#[tokio::test]
async fn retry_keeps_its_position_before_session_setup() {
    let client = client().await;
    let topic = random_topic();
    create_topic(&client, &topic).await;
    let config = sink_config(&topic, "");
    let mut writer = config
        .build_writer(parse_endpoint(&config.endpoint).unwrap())
        .await
        .unwrap();

    // Drop the first waiter immediately, before awaiting either response.
    let first = request("first");
    drop(writer.call(first.clone()));
    writer.call(request("second")).await.unwrap();
    writer.call(first).await.unwrap();
    writer.call(request("marker")).await.unwrap();
    writer.shutdown().await;
    assert_eq!(
        read_messages(&client, &topic, 3).await,
        ["first", "second", "marker"]
    );
    client.topic_client().drop_topic(topic).await.unwrap();
}

#[tokio::test]
async fn writes_json_metric_and_confirms_delivery() {
    use vector_lib::event::{BatchNotifier, BatchStatus, Event, Metric, MetricKind, MetricValue};

    let client = client().await;
    let topic = random_topic();
    create_topic(&client, &topic).await;
    let config = YdbTopicSinkConfig {
        encoding: serde_yaml::from_str("codec: json").unwrap(),
        ..sink_config(&topic, "")
    };
    let (sink, healthcheck) = config.build(SinkContext::default()).await.unwrap();
    healthcheck.await.unwrap();
    let (batch, status) = BatchNotifier::new_with_receiver();
    let event = Event::Metric(Metric::new(
        "requests",
        MetricKind::Incremental,
        MetricValue::Counter { value: 42.0 },
    ))
    .with_batch_notifier(&batch);
    drop(batch);
    run_and_assert_sink_compliance(sink, futures::stream::iter([event]), &SINK_TAGS).await;
    assert_eq!(status.await, BatchStatus::Delivered);
    let messages = read_messages(&client, &topic, 1).await;
    let metric: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
    assert_eq!(metric["name"], "requests");
    assert_eq!(metric["counter"]["value"], 42.0);
    client.topic_client().drop_topic(topic).await.unwrap();
}
