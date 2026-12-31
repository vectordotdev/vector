use std::time::Duration;

use tokio::{net::TcpListener, time::timeout};
use vector_lib::codecs::TextSerializerConfig;
use ydb::YdbError;

use super::{
    config::{
        ParsedEndpoint, YdbAuthConfig, YdbTopicCodec, YdbTopicSinkConfig,
        has_environment_credentials, parse_endpoint,
    },
    encoder::YdbTopicEncoder,
    service::{
        MAX_WRITE_BYTES, YdbTopicRequest, YdbTopicRetryLogic, YdbTopicService, is_retriable,
        split_write,
    },
};
use crate::{
    config::{SinkConfig, SinkContext, ValidatedSink},
    sinks::prelude::*,
};

#[test]
fn generate_config() {
    crate::test_util::test_generate_config::<YdbTopicSinkConfig>();
}

fn config(yaml: &str) -> YdbTopicSinkConfig {
    serde_yaml::from_str(yaml).expect("config should parse")
}

#[test]
fn parses_minimal_config() {
    let config = config(
        r#"
        endpoint: "grpc://localhost:2136/local"
        topic: "vector"
        encoding:
          codec: "json"
        "#,
    );
    assert_eq!(config.codec, YdbTopicCodec::Raw);
    assert!(matches!(config.auth, YdbAuthConfig::Anonymous {}));
    assert!(config.validate().is_ok());
}

#[test]
fn parses_auth_strategies() {
    let config = config(
        r#"
        endpoint: "grpcs://ydb.example.com:2135/?database=/ru-central1/b1g/etn"
        topic: "vector"
        codec: "gzip"
        producer_id: "vector-1"
        auth:
          strategy: "static"
          user: "root"
          password: "secret"
        encoding:
          codec: "text"
        "#,
    );
    assert_eq!(config.codec, YdbTopicCodec::Gzip);
    assert!(matches!(config.auth, YdbAuthConfig::Static { .. }));

    let config = self::config(
        r#"
        endpoint: "grpc://localhost:2136/local"
        topic: "vector"
        auth:
          strategy: "access_token"
          token: "t1.abc"
        encoding:
          codec: "json"
        "#,
    );
    assert!(matches!(config.auth, YdbAuthConfig::AccessToken { .. }));
}

#[test]
fn rejects_unknown_or_misplaced_credentials() {
    for yaml in [
        "strategy: anonymous\ntoken: ignored",
        "strategy: metadata\nuser: ignored",
        "strategy: environment\npassword: ignored",
        "strategy: access_token\ntoken: token\ntypo: value",
    ] {
        assert!(
            serde_yaml::from_str::<YdbAuthConfig>(yaml).is_err(),
            "{yaml}"
        );
    }
}

#[test]
fn environment_auth_requires_an_explicit_provider() {
    assert!(!has_environment_credentials(|_| None));
    for (name, value, enabled) in [
        ("YDB_SERVICE_ACCOUNT_KEY_FILE_CREDENTIALS", "key.json", true),
        ("YDB_ANONYMOUS_CREDENTIALS", "1", true),
        ("YDB_METADATA_CREDENTIALS", "1", true),
        ("YDB_METADATA_CREDENTIALS", "0", false),
        ("YDB_ANONYMOUS_CREDENTIALS", "false", false),
        ("YDB_ACCESS_TOKEN_CREDENTIALS", "token", true),
    ] {
        assert_eq!(
            has_environment_credentials(|key| (key == name).then(|| value.to_owned())),
            enabled,
            "{name}"
        );
    }
}

#[test]
fn parses_go_sdk_connection_strings() {
    assert_eq!(
        parse_endpoint("grpc://localhost:2136/local").unwrap(),
        ParsedEndpoint {
            endpoint: "grpc://localhost:2136".to_owned(),
            database: "/local".to_owned(),
        }
    );
    assert_eq!(
        parse_endpoint(
            "grpcs://ydb.serverless.yandexcloud.net:2135/?database=/ru-central1/b1g/etn"
        )
        .unwrap(),
        ParsedEndpoint {
            endpoint: "grpcs://ydb.serverless.yandexcloud.net:2135".to_owned(),
            database: "/ru-central1/b1g/etn".to_owned(),
        }
    );
}

#[test]
fn rejects_invalid_connection_strings() {
    for endpoint in [
        "localhost:2136",
        "http://localhost:2136/local",
        "grpc://localhost/local",
        "grpc://localhost:0/local",
        "grpc://localhost:2136/?database=relative",
        "grpc://localhost:2136",
        "grpc://localhost:2136/",
        "grpc://localhost:2136/local?database=/other",
        "grpc://localhost:2136/?database=/one&database=/two",
        "grpc://localhost:2136/local?token_file=ignored",
        "grpc://user:pass@localhost:2136/local",
        "grpc://localhost:2136/local#fragment",
    ] {
        assert!(
            parse_endpoint(endpoint).is_err(),
            "`{endpoint}` should be rejected"
        );
    }
}

#[test]
fn validate_rejects_invalid_settings() {
    for extra in [
        r#"topic: """#,
        r#"topic: "vector"
        producer_id: """#,
        r#"topic: "vector"
        partition_id: -1"#,
        r#"topic: "vector"
        auth: {strategy: access_token, token: ""}"#,
        r#"topic: "vector"
        auth: {strategy: static, user: " ", password: "value"}"#,
        r#"topic: "vector"
        tls:
          ca_file: ca.pem"#,
    ] {
        let config = config(&format!(
            r#"
        endpoint: "grpc://localhost:2136/local"
        {extra}
        encoding:
          codec: "json"
        "#
        ));
        assert!(config.validate().is_err(), "`{extra}` should be rejected");
    }
}

#[test]
fn confirms_only_written_or_deduplicated_messages() {
    use ydb::{TopicWriter, TopicWriterMessage, YdbResult};
    use ydb_grpc::ydb_proto::topic::stream_write_message::write_response::write_ack::{
        MessageWriteStatus, Skipped, Written, WrittenInTx, skipped::Reason,
    };

    // Infer the actual SDK return type, which ydb does not re-export.
    fn check<S>(_: impl AsyncFnOnce(&TopicWriter, TopicWriterMessage) -> YdbResult<S>)
    where
        S: From<Option<MessageWriteStatus>> + std::fmt::Debug,
    {
        let confirmed = |status| super::service::confirms_write(&S::from(status));
        let skipped = |reason| Some(MessageWriteStatus::Skipped(Skipped { reason }));
        assert!(confirmed(Some(MessageWriteStatus::Written(Written {
            offset: 75
        }))));
        assert!(confirmed(skipped(Reason::AlreadyWritten as i32)));
        assert!(!confirmed(skipped(Reason::Unspecified as i32)));
        assert!(!confirmed(skipped(42)));
        assert!(!confirmed(None));
        assert!(!confirmed(Some(MessageWriteStatus::WrittenInTx(
            WrittenInTx {}
        ))));
    }
    check(TopicWriter::write_with_ack);
}

#[test]
fn retriable_errors() {
    assert!(is_retriable(&YdbError::DeadlineExceeded));
    assert!(is_retriable(&YdbError::Transport("broken pipe".to_owned())));
    assert!(is_retriable(&YdbError::Custom(
        "message writer was closed".to_owned()
    )));
    assert!(is_retriable(&YdbError::Custom(
        "message queue is closed for new messages".to_owned()
    )));
    assert!(!is_retriable(&YdbError::TransportGRPCStatus(
        tonic::Status::permission_denied("write denied").into()
    )));
    assert!(!is_retriable(&YdbError::Convert("bad value".to_owned())));
    assert!(!is_retriable(&YdbError::Custom(
        "codec is not supported".to_owned()
    )));
}

#[test]
fn encodes_one_message_per_event() {
    let encoding = EncodingConfig::from(TextSerializerConfig::default());
    let encoder = YdbTopicEncoder {
        transformer: encoding.transformer(),
        encoder: Encoder::<()>::new(encoding.build().unwrap()),
    };
    let events = ["first", "second", "third"]
        .into_iter()
        .map(|message| Event::Log(LogEvent::from(message)))
        .collect();

    let request = encoder.encode_batch(events).expect("request");

    assert_eq!(request.messages.as_ref(), ["first", "second", "third"]);
    assert_eq!(request.get_metadata().event_count(), 3);
    assert_eq!(
        request.get_metadata().request_encoded_size(),
        "firstsecondthird".len()
    );
}

#[test]
fn encodes_empty_batch_to_nothing() {
    let encoding = EncodingConfig::from(TextSerializerConfig::default());
    let encoder = YdbTopicEncoder {
        transformer: encoding.transformer(),
        encoder: Encoder::<()>::new(encoding.build().unwrap()),
    };
    assert!(encoder.encode_batch(Vec::new()).is_none());
}

/// Vector must start even if YDB is down: connecting is deferred to the first
/// request, and only the healthcheck reports the problem.
#[tokio::test]
async fn builds_while_ydb_is_unreachable() {
    let config = config(
        r#"
        endpoint: "grpc://127.0.0.1:1/local"
        topic: "vector"
        encoding:
          codec: "json"
        "#,
    );
    let (_sink, healthcheck) = SinkConfig::build(&config, SinkContext::default())
        .await
        .expect("sink should build without connecting to YDB");
    assert!(healthcheck.await.is_err());
}

#[tokio::test]
async fn cancelled_connect_does_not_block_shutdown() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = config(&format!(
        r#"
        endpoint: "grpc://{}/local"
        topic: "vector"
        encoding:
          codec: "text"
        "#,
        listener.local_addr().unwrap()
    ));
    let mut writer = config
        .build_writer(parse_endpoint(&config.endpoint).unwrap())
        .await
        .unwrap();
    let request = YdbTopicRequest::new(
        vec![bytes::Bytes::from_static(b"first")],
        EventFinalizers::default(),
        RequestMetadata::default(),
    );
    let pending = writer.call(request);
    // Keep the connection open without answering the SDK's discovery request.
    let (_socket, _) = timeout(Duration::from_secs(5), listener.accept())
        .await
        .expect("the client should connect")
        .unwrap();
    let queued = YdbTopicRequest::new(
        vec![bytes::Bytes::from_static(b"second")],
        EventFinalizers::default(),
        RequestMetadata::default(),
    );
    let payload = std::sync::Arc::downgrade(&queued.messages);
    drop(writer.call(queued));
    assert!(
        payload.upgrade().is_none(),
        "cancelled batch retained in queue"
    );
    drop(pending);
    timeout(Duration::from_secs(2), writer.shutdown())
        .await
        .expect("shutdown should not wait for a cancelled connection");
}

#[test]
fn limits_outstanding_encoded_bytes_and_message_count() {
    let mib = 1024 * 1024;
    let messages = vec![bytes::Bytes::from(vec![0; mib]); MAX_WRITE_BYTES / mib + 1];
    let (first, rest) = split_write(&messages);
    assert_eq!(first.len() * mib, MAX_WRITE_BYTES);
    assert_eq!(rest.len(), 1);
    let empty = vec![bytes::Bytes::new(); 1001];
    assert_eq!(split_write(&empty).0.len(), 1000);
}

#[test]
fn rejects_only_the_oversized_message() {
    use vector_lib::event::{BatchNotifier, BatchStatus};

    let encoding = EncodingConfig::from(TextSerializerConfig::default());
    let encoder = YdbTopicEncoder {
        transformer: encoding.transformer(),
        encoder: Encoder::<()>::new(encoding.build().unwrap()),
    };
    let (batch, mut status) = BatchNotifier::new_with_receiver();
    let large =
        Event::Log(LogEvent::from("x".repeat(MAX_WRITE_BYTES + 1))).with_batch_notifier(&batch);
    drop(batch);
    let valid = Event::Log(LogEvent::from("valid"));
    let request = encoder.encode_batch(vec![large, valid]).unwrap();
    assert_eq!(request.messages.as_ref(), ["valid"]);
    assert_eq!(status.try_recv().unwrap(), BatchStatus::Rejected);
}

#[tokio::test]
async fn cancelled_stream_init_closes_the_sdk_stream() {
    use ydb::{AnonymousCredentials, ClientBuilder, StaticDiscovery, TopicWriterOptions};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("grpc://{}", listener.local_addr().unwrap());
    let mut writer = YdbTopicService::new(
        move || {
            Ok(ClientBuilder::new_from_connection_string(&endpoint)?
                .with_database("/local")
                .with_credentials(AnonymousCredentials::new())
                .with_discovery(StaticDiscovery::new_from_str(endpoint.as_str())?))
        },
        TopicWriterOptions::builder().topic_path("vector").build(),
        Duration::from_secs(60),
    )
    .await
    .unwrap();
    // Withhold the StreamWrite init response twice. A cancelled SDK task
    // must release the first stream before the next handshake is started.
    for _ in 0..2 {
        let pending = writer.call(YdbTopicRequest::new(
            vec![bytes::Bytes::from_static(b"event")],
            EventFinalizers::default(),
            RequestMetadata::default(),
        ));
        timeout(Duration::from_secs(5), async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut connection = h2::server::handshake(socket).await.unwrap();
            let (mut request, mut respond) = connection.accept().await.unwrap().unwrap();
            assert!(request.uri().path().ends_with("/StreamWrite"));
            let response = http::Response::builder()
                .header("content-type", "application/grpc")
                .body(())
                .unwrap();
            let mut stream = respond.send_response(response, false).unwrap();
            let driver = tokio::spawn(async move { connection.accept().await });
            request.body_mut().data().await.unwrap().unwrap();
            tokio::task::yield_now().await;
            drop(pending);
            // An RST_STREAM or connection shutdown both release the RPC.
            _ = future::poll_fn(|cx| stream.poll_reset(cx)).await;
            driver.abort();
        })
        .await
        .expect("cancelled StreamWrite stayed open");
    }
    writer.shutdown().await;
}

#[tokio::test]
async fn applies_backpressure_before_starting_the_next_timeout() {
    use tower::ServiceExt;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = config(&format!(
        r#"
        endpoint: "grpc://{}/local"
        topic: "vector"
        encoding:
          codec: text
        request:
          concurrency: 2
          retry_attempts: 0
    "#,
        listener.local_addr().unwrap()
    ));
    let settings = config.validate().unwrap().request_settings;
    let writer = config
        .build_writer(parse_endpoint(&config.endpoint).unwrap())
        .await
        .unwrap();
    let mut service = ServiceBuilder::new()
        .settings(settings, YdbTopicRetryLogic)
        .service(writer.clone());
    let first = service.ready().await.unwrap().call(YdbTopicRequest::new(
        vec![bytes::Bytes::from_static(b"first")],
        EventFinalizers::default(),
        RequestMetadata::default(),
    ));
    assert!(futures::poll!(service.ready()).is_pending());
    drop(first);
    timeout(Duration::from_secs(2), service.ready())
        .await
        .unwrap()
        .unwrap();
    writer.shutdown().await;
}

#[tokio::test]
async fn custom_ca_preserves_the_discovery_hostname() {
    use tokio::io::AsyncReadExt;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = config(&format!(
        r#"
        endpoint: "grpcs://localhost:{port}/local"
        topic: vector
        encoding: {{ codec: text }}
        tls: {{ ca_file: "{}" }}
        "#,
        crate::tls::TEST_PEM_CA_PATH
    ));
    let writer = config
        .build_writer(parse_endpoint(&config.endpoint).unwrap())
        .await
        .unwrap();

    // IP addresses have no SNI. Read the actual ClientHello to make sure
    // the SDK still uses the configured name after resolving localhost.
    let check_sni = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut acceptor = rustls::server::Acceptor::default();
        let mut buf = [0; 4096];
        loop {
            let count = socket.read(&mut buf).await.unwrap();
            assert_ne!(count, 0, "discovery closed before the TLS handshake");
            acceptor.read_tls(&mut &buf[..count]).unwrap();
            if let Some(hello) = acceptor.accept().unwrap() {
                assert_eq!(hello.client_hello().server_name(), Some("localhost"));
                break;
            }
        }
    };
    tokio::select! {
        () = check_sni => {}
        _ = writer.client() => panic!("discovery finished before ClientHello"),
        () = tokio::time::sleep(Duration::from_secs(5)) => panic!("missing ClientHello"),
    }
    writer.shutdown().await;
}

#[tokio::test]
async fn cancelled_static_login_closes_the_sdk_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = config(&format!(
        r#"
        endpoint: "grpc://{}/local"
        topic: vector
        encoding:
          codec: text
        auth:
          strategy: static
          user: test
          password: test
        "#,
        listener.local_addr().unwrap()
    ));
    let mut writer = config
        .build_writer(parse_endpoint(&config.endpoint).unwrap())
        .await
        .unwrap();

    // Do not reply to Login. The blocking credential callback must release
    // the connection on cancellation, including after a runtime restart.
    for _ in 0..2 {
        let pending = writer.call(YdbTopicRequest::new(
            vec![bytes::Bytes::from_static(b"event")],
            EventFinalizers::default(),
            RequestMetadata::default(),
        ));
        timeout(Duration::from_secs(5), async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut connection = h2::server::handshake(socket).await.unwrap();
            let (request, _respond) = connection.accept().await.unwrap().unwrap();
            assert!(request.uri().path().ends_with("/Login"));
            drop(pending);
            // A dropped runtime can close the socket with either EOF or RST.
            match connection.accept().await {
                None => {}
                Some(Err(error)) if error.is_io() => {}
                _ => panic!("expected the login connection to close"),
            }
        })
        .await
        .expect("cancelled Login stayed open");
    }
    writer.shutdown().await;
}

#[tokio::test]
async fn writer_thread_spawn_failure_returns_an_error() {
    // When the OS refuses to create a thread, spawn drops the closure here
    // on the async caller. This must not drop a Tokio runtime.
    let result = YdbTopicService::new_with_spawn(
        || unreachable!("startup must not connect to YDB"),
        ydb::TopicWriterOptions::builder()
            .topic_path("vector")
            .build(),
        Duration::from_secs(60),
        |worker| {
            drop(worker);
            Err(std::io::ErrorKind::WouldBlock.into())
        },
    )
    .await;
    let error = result.err().expect("thread creation should fail");
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn writer_must_signal_readiness_before_startup_succeeds() {
    let result = YdbTopicService::new_with_spawn(
        || unreachable!("startup must not connect to YDB"),
        ydb::TopicWriterOptions::builder()
            .topic_path("vector")
            .build(),
        Duration::from_secs(60),
        // The thread was spawned but exited before signaling readiness.
        |_worker| Ok(()),
    )
    .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn timeout_allows_upstream_redelivery() {
    use vector_lib::event::{BatchNotifier, BatchStatus};

    // Accept a TCP connection but never complete YDB discovery.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = config(&format!(
        r#"
        endpoint: "grpc://{}/local"
        topic: "vector"
        encoding:
          codec: text
        acknowledgements:
          enabled: true
        request:
          timeout_secs: 1
          retry_attempts: 0
        "#,
        listener.local_addr().unwrap()
    ));
    let (sink, _healthcheck) = SinkConfig::build(&config, SinkContext::default())
        .await
        .unwrap();
    let (batch, status) = BatchNotifier::new_with_receiver();
    let event = Event::Log(LogEvent::from("retry me")).with_batch_notifier(&batch);
    drop(batch);
    let input = futures::stream::iter([event.into()]);
    timeout(Duration::from_secs(5), sink.run(input))
        .await
        .expect("the sink should close after the request times out")
        .unwrap();
    assert_eq!(status.await, BatchStatus::Errored);
}

#[tokio::test]
async fn retry_replaces_an_unresponsive_session() {
    use ydb::{AnonymousCredentials, ClientBuilder, StaticDiscovery, TopicWriterOptions};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("grpc://{}", listener.local_addr().unwrap());
    let mut writer = YdbTopicService::new(
        move || {
            Ok(ClientBuilder::new_from_connection_string(&endpoint)?
                .with_database("/local")
                .with_credentials(AnonymousCredentials::new())
                .with_discovery(StaticDiscovery::new_from_str(endpoint.as_str())?))
        },
        TopicWriterOptions::builder().topic_path("vector").build(),
        Duration::from_millis(100),
    )
    .await
    .unwrap();
    let request = YdbTopicRequest::new(
        vec![bytes::Bytes::from_static(b"first")],
        EventFinalizers::default(),
        RequestMetadata::default(),
    );
    // Keep ownership through backoff, as Tower does. The first HTTP/2
    // handshake never completes even though its TCP socket is still open.
    let first = writer.call(request.clone());
    let (_socket, _) = timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    assert!(timeout(Duration::from_millis(100), first).await.is_err());
    let second = writer.call(request);
    let (_next, _) = timeout(Duration::from_secs(5), listener.accept())
        .await
        .expect("retry should open a new connection")
        .unwrap();
    drop(second);
    timeout(Duration::from_secs(2), writer.shutdown())
        .await
        .unwrap();
}
