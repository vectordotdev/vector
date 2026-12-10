use std::{collections::HashMap, convert::TryFrom};

use aws_config::Region;
use aws_sdk_cloudwatchlogs::Client as CloudwatchLogsClient;
use aws_sdk_cloudwatchlogs::types::LogGroupClass;
use aws_sdk_kms::Client as KMSClient;
use chrono::Duration;
use futures::{StreamExt, stream};
use similar_asserts::assert_eq;
use vector_lib::{codecs::TextSerializerConfig, lookup};
use vrl::event_path;

use super::*;
use crate::{
    aws::{AwsAuthentication, ClientBuilder, RegionOrEndpoint, create_client},
    config::{AcknowledgementsConfig, ProxyConfig, SinkConfig, SinkContext, log_schema},
    event::{Event, LogEvent, Value},
    sinks::{
        aws_cloudwatch_logs::{
            config::{CloudwatchLogsClientBuilder, Retention},
            healthcheck::healthcheck,
        },
        util::{BatchConfig, Compression, http::RequestConfig},
    },
    template::{ConfinementConfig, Template, UnconfinedTemplate},
    test_util::{
        components::{AWS_SINK_TAGS, run_and_assert_sink_compliance},
        random_lines, random_lines_with_stream, random_string, trace_init,
    },
};

const GROUP_NAME: &str = "vector-cw";

fn cloudwatch_address() -> String {
    std::env::var("CLOUDWATCH_ADDRESS").unwrap_or_else(|_| "http://localhost:4566".into())
}

fn kms_address() -> String {
    std::env::var("KMS_ADDRESS").unwrap_or_else(|_| "http://localhost:4566".into())
}

struct KMSClientBuilder;

impl ClientBuilder for KMSClientBuilder {
    type Client = aws_sdk_kms::client::Client;

    fn build(&self, config: &aws_types::SdkConfig) -> Self::Client {
        aws_sdk_kms::client::Client::new(config)
    }
}

#[tokio::test]
async fn cloudwatch_insert_log_event() {
    trace_init();

    ensure_group().await;

    let stream_name = gen_name();
    let config = CloudwatchLogsSinkConfig {
        stream_name: UnconfinedTemplate::try_from(stream_name.as_str()).unwrap(),
        group_name: Template::try_from(GROUP_NAME).unwrap(),
        region: RegionOrEndpoint::with_both("us-east-1", cloudwatch_address().as_str()),
        encoding: TextSerializerConfig::default().into(),
        create_missing_group: true,
        create_missing_stream: true,
        retention: Retention::default(),
        compression: Compression::default(),
        batch: BatchConfig::default(),
        request: RequestConfig::default(),
        tls: None,
        assume_role: None,
        auth: AwsAuthentication::default(),
        acknowledgements: AcknowledgementsConfig::default(),
        kms_key: None,
        tags: None,
        confinement: ConfinementConfig::default(),
        log_group_class: None,
    };

    let (sink, _) = config.build(SinkContext::default()).await.unwrap();

    let timestamp = chrono::Utc::now();

    let (mut input_lines, events) = random_lines_with_stream(100, 11, None);
    run_and_assert_sink_compliance(sink, events, &AWS_SINK_TAGS).await;

    let response = create_client_test()
        .await
        .get_log_events()
        .log_stream_name(stream_name)
        .log_group_name(GROUP_NAME)
        .start_time(timestamp.timestamp_millis())
        .send()
        .await
        .unwrap();

    let events = response.events.unwrap();

    let mut output_lines = events
        .into_iter()
        .map(|e| e.message.unwrap())
        .collect::<Vec<_>>();

    assert_eq!(output_lines.sort(), input_lines.sort());
}

#[tokio::test]
async fn cloudwatch_insert_log_events_sorted() {
    trace_init();

    ensure_group().await;

    let stream_name = gen_name();
    let config = CloudwatchLogsSinkConfig {
        stream_name: UnconfinedTemplate::try_from(stream_name.as_str()).unwrap(),
        group_name: Template::try_from(GROUP_NAME).unwrap(),
        region: RegionOrEndpoint::with_both("us-east-1", cloudwatch_address().as_str()),
        encoding: TextSerializerConfig::default().into(),
        create_missing_group: true,
        create_missing_stream: true,
        retention: Retention::default(),
        compression: Compression::default(),
        batch: BatchConfig::default(),
        request: RequestConfig::default(),
        tls: None,
        assume_role: None,
        auth: AwsAuthentication::default(),
        acknowledgements: AcknowledgementsConfig::default(),
        kms_key: None,
        tags: None,
        confinement: ConfinementConfig::default(),
        log_group_class: None,
    };

    let (sink, _) = config.build(SinkContext::default()).await.unwrap();

    let timestamp = chrono::Utc::now() - Duration::days(1);

    let (mut input_lines, events) = random_lines_with_stream(100, 11, None);

    // add a historical timestamp to all but the first event, to simulate
    // out-of-order timestamps.
    let mut doit = false;
    let events = events.map(move |mut events| {
        if doit {
            let timestamp = chrono::Utc::now() - Duration::days(1);

            events.iter_logs_mut().for_each(|log| {
                log.insert(
                    (
                        lookup::PathPrefix::Event,
                        log_schema().timestamp_key().unwrap(),
                    ),
                    Value::Timestamp(timestamp),
                );
            });
        }
        doit = true;

        events
    });
    run_and_assert_sink_compliance(sink, events, &AWS_SINK_TAGS).await;

    let response = create_client_test()
        .await
        .get_log_events()
        .log_stream_name(stream_name)
        .log_group_name(GROUP_NAME)
        .start_time(timestamp.timestamp_millis())
        .send()
        .await
        .unwrap();

    let events = response.events.unwrap();

    let mut output_lines = events
        .into_iter()
        .map(|e| e.message.unwrap())
        .collect::<Vec<_>>();

    // readjust input_lines in the same way we have readjusted timestamps.
    let first = input_lines.remove(0);
    input_lines.push(first);
    assert_eq!(output_lines.sort(), input_lines.sort());
}

#[tokio::test]
async fn cloudwatch_insert_out_of_range_timestamp() {
    trace_init();

    ensure_group().await;

    let stream_name = gen_name();
    let config = CloudwatchLogsSinkConfig {
        stream_name: UnconfinedTemplate::try_from(stream_name.as_str()).unwrap(),
        group_name: Template::try_from(GROUP_NAME).unwrap(),
        region: RegionOrEndpoint::with_both("us-east-1", cloudwatch_address().as_str()),
        encoding: TextSerializerConfig::default().into(),
        create_missing_group: true,
        create_missing_stream: true,
        retention: Retention::default(),
        compression: Compression::default(),
        batch: BatchConfig::default(),
        request: RequestConfig::default(),
        tls: None,
        assume_role: None,
        auth: AwsAuthentication::default(),
        acknowledgements: AcknowledgementsConfig::default(),
        kms_key: None,
        tags: None,
        confinement: ConfinementConfig::default(),
        log_group_class: None,
    };

    let (sink, _) = config.build(SinkContext::default()).await.unwrap();

    let now = chrono::Utc::now();

    let mut input_lines = random_lines(100);
    let mut events = Vec::new();
    let mut lines = Vec::new();

    let mut add_event = |offset: Duration| {
        let line = input_lines.next().unwrap();
        let mut event = LogEvent::from(line.clone());
        event.insert(
            log_schema().timestamp_key_target_path().unwrap(),
            now + offset,
        );
        events.push(Event::Log(event));
        line
    };

    // Too old event (> 14 days)
    add_event(Duration::days(-15));
    // Too new event (> 2 hours)
    add_event(Duration::minutes(125));
    // Right now and future in +2h limit
    lines.push(add_event(Duration::zero()));
    lines.push(add_event(Duration::hours(1)));
    lines.push(add_event(Duration::minutes(110)));
    // In 14 days limit
    lines.push(add_event(Duration::days(-1)));
    lines.push(add_event(Duration::days(-13)));

    run_and_assert_sink_compliance(sink, stream::iter(events), &AWS_SINK_TAGS).await;

    let response = create_client_test()
        .await
        .get_log_events()
        .log_stream_name(stream_name)
        .log_group_name(GROUP_NAME)
        .start_time((now - Duration::days(30)).timestamp_millis())
        .send()
        .await
        .unwrap();

    let events = response.events.unwrap();

    let mut output_lines = events
        .into_iter()
        .map(|e| e.message.unwrap())
        .collect::<Vec<_>>();

    assert_eq!(output_lines.sort(), lines.sort());
}

#[tokio::test]
async fn cloudwatch_dynamic_group_and_stream_creation() {
    trace_init();

    let stream_name = gen_name();
    let group_name = gen_name();

    let config = CloudwatchLogsSinkConfig {
        stream_name: UnconfinedTemplate::try_from(stream_name.as_str()).unwrap(),
        group_name: Template::try_from(group_name.as_str()).unwrap(),
        region: RegionOrEndpoint::with_both("us-east-1", cloudwatch_address().as_str()),
        encoding: TextSerializerConfig::default().into(),
        create_missing_group: true,
        create_missing_stream: true,
        retention: Retention::default(),
        compression: Compression::default(),
        batch: BatchConfig::default(),
        request: RequestConfig::default(),
        tls: None,
        assume_role: None,
        auth: AwsAuthentication::default(),
        acknowledgements: AcknowledgementsConfig::default(),
        kms_key: None,
        tags: None,
        confinement: ConfinementConfig::default(),
        log_group_class: None,
    };

    let (sink, _) = config.build(SinkContext::default()).await.unwrap();

    let timestamp = chrono::Utc::now();

    let (mut input_lines, events) = random_lines_with_stream(100, 11, None);
    run_and_assert_sink_compliance(sink, events, &AWS_SINK_TAGS).await;

    let response = create_client_test()
        .await
        .get_log_events()
        .log_stream_name(stream_name)
        .log_group_name(group_name)
        .start_time(timestamp.timestamp_millis())
        .send()
        .await
        .unwrap();

    let events = response.events.unwrap();

    let mut output_lines = events
        .into_iter()
        .map(|e| e.message.unwrap())
        .collect::<Vec<_>>();

    assert_eq!(output_lines.sort(), input_lines.sort());
}

/// CloudWatch Logs can only encrypt a log group with a key whose policy lets it use the key.
const LOGS_KMS_KEY_POLICY: &str = r#"{
    "Version": "2012-10-17",
    "Statement": [
        {
            "Effect": "Allow",
            "Principal": { "AWS": "arn:aws:iam::000000000000:root" },
            "Action": "kms:*",
            "Resource": "*"
        },
        {
            "Effect": "Allow",
            "Principal": { "Service": "logs.us-east-1.amazonaws.com" },
            "Action": ["kms:Encrypt*", "kms:Decrypt*", "kms:ReEncrypt*", "kms:GenerateDataKey*", "kms:Describe*"],
            "Resource": "*"
        }
    ]
}"#;

#[tokio::test]
async fn cloudwatch_dynamic_group_and_stream_creation_with_kms_key_and_tags() {
    trace_init();

    let stream_name = gen_name();
    let group_name = gen_name();

    let config = CloudwatchLogsSinkConfig {
        stream_name: UnconfinedTemplate::try_from(stream_name.as_str()).unwrap(),
        group_name: Template::try_from(group_name.as_str()).unwrap(),
        region: RegionOrEndpoint::with_both("us-east-1", cloudwatch_address().as_str()),
        encoding: TextSerializerConfig::default().into(),
        create_missing_group: true,
        create_missing_stream: true,
        retention: Retention::default(),
        compression: Compression::default(),
        batch: BatchConfig::default(),
        request: RequestConfig::default(),
        tls: None,
        assume_role: None,
        auth: AwsAuthentication::default(),
        acknowledgements: AcknowledgementsConfig::default(),
        kms_key: Some(
            create_kms_client_test()
                .await
                .create_key()
                .policy(LOGS_KMS_KEY_POLICY)
                .send()
                .await
                .unwrap()
                .key_metadata()
                .unwrap()
                .key_id()
                .parse()
                .unwrap(),
        ),
        tags: Some(HashMap::from_iter(vec![(
            "key".to_string(),
            "value".to_string(),
        )])),
        confinement: ConfinementConfig::default(),
        log_group_class: None,
    };

    let (sink, _) = config.build(SinkContext::default()).await.unwrap();

    let timestamp = chrono::Utc::now();

    let (mut input_lines, events) = random_lines_with_stream(100, 11, None);
    run_and_assert_sink_compliance(sink, events, &AWS_SINK_TAGS).await;

    let response = create_client_test()
        .await
        .get_log_events()
        .log_stream_name(stream_name)
        .log_group_name(group_name.clone())
        .start_time(timestamp.timestamp_millis())
        .send()
        .await
        .unwrap();

    let events = response.events.unwrap();

    let mut output_lines = events
        .into_iter()
        .map(|e| e.message.unwrap())
        .collect::<Vec<_>>();

    assert_eq!(output_lines.sort(), input_lines.sort());

    // Search by prefix, not by pattern: with `logGroupNamePattern`, DescribeLogGroups returns only
    // `arn`, `creationTime`, and `logGroupName`, so `kmsKeyId` would be missing.
    let log_group = create_client_test()
        .await
        .describe_log_groups()
        .log_group_name_prefix(group_name.clone())
        .limit(1)
        .send()
        .await
        .unwrap()
        .log_groups()
        .first()
        .unwrap()
        .clone();

    let kms_key = log_group.kms_key_id().unwrap();
    assert_eq!(kms_key, config.kms_key.unwrap());
}

#[tokio::test]
async fn cloudwatch_dynamic_group_with_log_group_class_default() {
    trace_init();

    let stream_name = gen_name();
    let group_name = gen_name();

    let config = CloudwatchLogsSinkConfig {
        stream_name: UnconfinedTemplate::try_from(stream_name.as_str()).unwrap(),
        group_name: Template::try_from(group_name.as_str()).unwrap(),
        region: RegionOrEndpoint::with_both("us-east-1", cloudwatch_address().as_str()),
        encoding: TextSerializerConfig::default().into(),
        create_missing_group: true,
        create_missing_stream: true,
        retention: Retention::default(),
        compression: Compression::default(),
        batch: BatchConfig::default(),
        request: RequestConfig::default(),
        tls: None,
        assume_role: None,
        auth: AwsAuthentication::default(),
        acknowledgements: AcknowledgementsConfig::default(),
        kms_key: None,
        tags: None,
        confinement: ConfinementConfig::default(),
        log_group_class: None,
    };

    let (sink, _) = config.build(SinkContext::default()).await.unwrap();
    let (_, events) = random_lines_with_stream(1, 1, None);
    run_and_assert_sink_compliance(sink, events, &AWS_SINK_TAGS).await;

    let log_group = create_client_test()
        .await
        .describe_log_groups()
        .log_group_name_pattern(group_name.clone())
        .limit(1)
        .send()
        .await
        .unwrap()
        .log_groups()
        .first()
        .unwrap()
        .clone();

    let log_class = log_group.log_group_class().unwrap();
    assert_eq!(log_class, &LogGroupClass::Standard);
}

#[tokio::test]
async fn cloudwatch_dynamic_group_with_log_group_class_set() {
    trace_init();

    let stream_name = gen_name();
    let group_name = gen_name();

    let config = CloudwatchLogsSinkConfig {
        stream_name: UnconfinedTemplate::try_from(stream_name.as_str()).unwrap(),
        group_name: Template::try_from(group_name.as_str()).unwrap(),
        region: RegionOrEndpoint::with_both("us-east-1", cloudwatch_address().as_str()),
        encoding: TextSerializerConfig::default().into(),
        create_missing_group: true,
        create_missing_stream: true,
        retention: Retention::default(),
        compression: Compression::default(),
        batch: BatchConfig::default(),
        request: RequestConfig::default(),
        tls: None,
        assume_role: None,
        auth: AwsAuthentication::default(),
        acknowledgements: AcknowledgementsConfig::default(),
        kms_key: None,
        tags: None,
        confinement: ConfinementConfig::default(),
        log_group_class: Some(super::config::LogGroupClass::InfrequentAccess),
    };

    let (sink, _) = config.build(SinkContext::default()).await.unwrap();
    let (_, events) = random_lines_with_stream(1, 1, None);
    run_and_assert_sink_compliance(sink, events, &AWS_SINK_TAGS).await;

    let log_group = create_client_test()
        .await
        .describe_log_groups()
        .log_group_name_pattern(group_name.clone())
        .limit(1)
        .send()
        .await
        .unwrap()
        .log_groups()
        .first()
        .unwrap()
        .clone();

    let log_class = log_group.log_group_class().unwrap();
    assert_eq!(log_class, &LogGroupClass::InfrequentAccess);
}

#[tokio::test]
async fn cloudwatch_insert_log_event_batched() {
    trace_init();

    ensure_group().await;

    let stream_name = gen_name();
    let group_name = gen_name();

    let mut batch = BatchConfig::default();
    batch.max_events = Some(2);

    let config = CloudwatchLogsSinkConfig {
        stream_name: UnconfinedTemplate::try_from(stream_name.as_str()).unwrap(),
        group_name: Template::try_from(group_name.as_str()).unwrap(),
        region: RegionOrEndpoint::with_both("us-east-1", cloudwatch_address().as_str()),
        encoding: TextSerializerConfig::default().into(),
        create_missing_group: true,
        create_missing_stream: true,
        retention: Retention::default(),
        compression: Compression::default(),
        batch,
        request: RequestConfig::default(),
        tls: None,
        assume_role: None,
        auth: AwsAuthentication::default(),
        acknowledgements: AcknowledgementsConfig::default(),
        kms_key: None,
        tags: None,
        confinement: ConfinementConfig::default(),
        log_group_class: None,
    };

    let (sink, _) = config.build(SinkContext::default()).await.unwrap();

    let timestamp = chrono::Utc::now();

    let (mut input_lines, events) = random_lines_with_stream(100, 11, None);
    run_and_assert_sink_compliance(sink, events, &AWS_SINK_TAGS).await;

    let response = create_client_test()
        .await
        .get_log_events()
        .log_stream_name(stream_name)
        .log_group_name(group_name)
        .start_time(timestamp.timestamp_millis())
        .send()
        .await
        .unwrap();

    let events = response.events.unwrap();

    let mut output_lines = events
        .into_iter()
        .map(|e| e.message.unwrap())
        .collect::<Vec<_>>();

    assert_eq!(output_lines.sort(), input_lines.sort());
}

#[tokio::test]
async fn cloudwatch_insert_log_event_partitioned() {
    trace_init();

    ensure_group().await;

    let stream_name = gen_name();
    let config = CloudwatchLogsSinkConfig {
        group_name: Template::try_from(GROUP_NAME).unwrap(),
        stream_name: UnconfinedTemplate::try_from(format!("{stream_name}-{{{{key}}}}")).unwrap(),
        region: RegionOrEndpoint::with_both("us-east-1", cloudwatch_address().as_str()),
        encoding: TextSerializerConfig::default().into(),
        create_missing_group: true,
        create_missing_stream: true,
        retention: Retention::default(),
        compression: Compression::default(),
        batch: BatchConfig::default(),
        request: RequestConfig::default(),
        tls: None,
        assume_role: None,
        auth: AwsAuthentication::default(),
        acknowledgements: AcknowledgementsConfig::default(),
        kms_key: None,
        tags: None,
        confinement: ConfinementConfig::default(),
        log_group_class: None,
    };

    let (sink, _) = config.build(SinkContext::default()).await.unwrap();

    let timestamp = chrono::Utc::now();

    let (input_lines, _events) = random_lines_with_stream(100, 10, None);

    let events = input_lines
        .clone()
        .into_iter()
        .enumerate()
        .map(|(i, e)| {
            let mut event = LogEvent::from(e);
            let stream = (i % 2).to_string();
            event.insert(event_path!("key"), stream);
            Event::Log(event)
        })
        .collect::<Vec<_>>();
    run_and_assert_sink_compliance(sink, stream::iter(events), &AWS_SINK_TAGS).await;

    let response = create_client_test()
        .await
        .get_log_events()
        .log_stream_name(format!("{stream_name}-0"))
        .log_group_name(GROUP_NAME)
        .start_time(timestamp.timestamp_millis())
        .send()
        .await
        .unwrap();
    let events = response.events.unwrap();
    let mut output_lines = events
        .into_iter()
        .map(|e| e.message.unwrap())
        .collect::<Vec<_>>();
    let mut expected_output = input_lines
        .clone()
        .into_iter()
        .enumerate()
        .filter(|(i, _)| i % 2 == 0)
        .map(|(_, e)| e)
        .collect::<Vec<_>>();

    assert_eq!(output_lines.sort(), expected_output.sort());

    let response = create_client_test()
        .await
        .get_log_events()
        .log_stream_name(format!("{stream_name}-1"))
        .log_group_name(GROUP_NAME)
        .start_time(timestamp.timestamp_millis())
        .send()
        .await
        .unwrap();

    let events = response.events.unwrap();
    let mut output_lines = events
        .into_iter()
        .map(|e| e.message.unwrap())
        .collect::<Vec<_>>();
    let mut expected_output = input_lines
        .clone()
        .into_iter()
        .enumerate()
        .filter(|(i, _)| i % 2 == 1)
        .map(|(_, e)| e)
        .collect::<Vec<_>>();

    assert_eq!(output_lines.sort(), expected_output.sort());
}

#[tokio::test]
async fn cloudwatch_healthcheck() {
    trace_init();

    ensure_group().await;

    let config = CloudwatchLogsSinkConfig {
        stream_name: UnconfinedTemplate::try_from("test-stream").unwrap(),
        group_name: Template::try_from(GROUP_NAME).unwrap(),
        region: RegionOrEndpoint::with_both("us-east-1", cloudwatch_address().as_str()),
        encoding: TextSerializerConfig::default().into(),
        create_missing_group: true,
        create_missing_stream: true,
        retention: Retention::default(),
        compression: Compression::default(),
        batch: BatchConfig::default(),
        request: RequestConfig::default(),
        tls: None,
        assume_role: None,
        auth: AwsAuthentication::default(),
        acknowledgements: AcknowledgementsConfig::default(),
        kms_key: None,
        tags: None,
        confinement: ConfinementConfig::default(),
        log_group_class: None,
    };

    let client = config.create_client(&ProxyConfig::default()).await.unwrap();
    healthcheck(config, client).await.unwrap();
}

#[tokio::test]
async fn cloudwatch_healthcheck_without_create_nonexistent_log_group() {
    use super::healthcheck::healthcheck;

    trace_init();

    let mut config: CloudwatchLogsSinkConfig = serde_yaml::from_str(
        r"
        stream_name: test-stream
        group_name: nonexistent-group-name
        create_missing_group: false
        encoding:
          codec: text
        ",
    )
    .unwrap();
    config.region = RegionOrEndpoint::with_both("us-east-1", cloudwatch_address());

    let client = config.create_client(&ProxyConfig::default()).await.unwrap();
    let err = healthcheck(config, client).await.unwrap_err();
    assert_eq!(err.to_string(), "No log group found");
}

#[tokio::test]
async fn cloudwatch_healthcheck_skips_network_for_dynamic_group_name() {
    use super::healthcheck::healthcheck;

    trace_init();

    // If the healthcheck tries to dispatch to CloudWatch, this endpoint should fail fast.
    let mut config: CloudwatchLogsSinkConfig = serde_yaml::from_str(
        r#"
        stream_name: test-stream
        group_name: "{{ file }}"
        region: us-east-1
        endpoint: http://127.0.0.1:1
        encoding:
          codec: text
        "#,
    )
    .unwrap();
    config.auth = AwsAuthentication::test_auth();

    let client = config.create_client(&ProxyConfig::default()).await.unwrap();
    healthcheck(config, client).await.unwrap();
}

async fn create_client_test() -> CloudwatchLogsClient {
    let auth = AwsAuthentication::test_auth();
    let region = Some(Region::new("us-east-1"));
    let endpoint = Some(cloudwatch_address());
    let proxy = ProxyConfig::default();

    create_client::<CloudwatchLogsClientBuilder>(
        &CloudwatchLogsClientBuilder {},
        &auth,
        region,
        endpoint,
        &proxy,
        None,
        None,
    )
    .await
    .unwrap()
}

async fn create_kms_client_test() -> KMSClient {
    let auth = AwsAuthentication::test_auth();
    let region = Some(Region::new("us-east-1"));
    let endpoint = Some(kms_address());
    let proxy = ProxyConfig::default();

    create_client::<KMSClientBuilder>(
        &KMSClientBuilder {},
        &auth,
        region,
        endpoint,
        &proxy,
        None,
        None,
    )
    .await
    .unwrap()
}

async fn ensure_group() {
    let client = create_client_test().await;
    _ = client
        .create_log_group()
        .log_group_name(GROUP_NAME)
        .send()
        .await;
}

fn gen_name() -> String {
    format!("test-{}", random_string(10).to_lowercase())
}
