//! The `vector` source. See [`VectorConfig`].
use std::net::SocketAddr;
use vector_lib::internal_event::{emit, register};

use chrono::Utc;
use futures::TryFutureExt;
use tonic::{Request, Response, Status, service::RoutesBuilder};
use tonic_health::server::health_reporter;
use tower::layer::util::Identity;
use vector_lib::{
    EstimatedJsonEncodedSizeOf,
    codecs::NativeDeserializerConfig,
    config::LogNamespace,
    configurable::configurable_component,
    event::{BatchNotifier, BatchStatus, BatchStatusReceiver, Event},
    internal_event::{CountByteSize, InternalEventHandle as _},
};

use crate::{
    SourceSender,
    config::{DataType, GenerateConfig, Resource, SourceConfig, SourceContext, SourceOutput},
    internal_events::{EventsReceived, GrpcEventDecodeError, StreamClosedError},
    proto::vector as proto,
    sources::{
        Source,
        util::{
            decompression::max_decompressed_size_bytes,
            grpc::{GrpcKeepaliveConfig, run_grpc_server_with_routes},
        },
    },
    tls::{MaybeTlsSettings, TlsAcceptorReloader, TlsEnableableConfig, TlsError},
};

/// Marker type for version two of the configuration for the `vector` source.
#[configurable_component]
#[derive(Clone, Debug)]
enum VectorConfigVersion {
    /// Marker value for version two.
    #[serde(rename = "2")]
    V2,
}

#[derive(Debug, Clone)]
struct Service {
    pipeline: SourceSender,
    acknowledgements: bool,
    log_namespace: LogNamespace,
}

#[tonic::async_trait]
impl proto::Service for Service {
    async fn push_events(
        &self,
        request: Request<proto::PushEventsRequest>,
    ) -> Result<Response<proto::PushEventsResponse>, Status> {
        let request = request.into_inner();
        let mut events = Vec::with_capacity(request.events.len());
        for wrapper in request.events {
            match Event::try_from(wrapper) {
                Ok(event) => events.push(event),
                Err(error) => {
                    emit(GrpcEventDecodeError { error: &error });
                    return Err(Status::invalid_argument(error.to_string()));
                }
            }
        }
        if events.is_empty() {
            return Ok(Response::new(proto::PushEventsResponse {}));
        }

        let now = Utc::now();
        for event in &mut events {
            if let Event::Log(log) = event {
                self.log_namespace.insert_standard_vector_source_metadata(
                    log,
                    VectorConfig::NAME,
                    now,
                );
            }
        }

        let count = events.len();
        let byte_size = events.estimated_json_encoded_size_of();
        let events_received = register(EventsReceived);
        events_received.emit(CountByteSize(count, byte_size));

        let receiver = BatchNotifier::maybe_apply_to(self.acknowledgements, &mut events);

        self.pipeline
            .clone()
            .send_batch(events)
            .map_err(|error| {
                let message = error.to_string();
                emit(StreamClosedError { count });
                Status::unavailable(message)
            })
            .and_then(|()| handle_batch_status(receiver))
            .await?;

        Ok(Response::new(proto::PushEventsResponse {}))
    }

    // TODO: figure out a way to determine if the current Vector instance is "healthy".
    async fn health_check(
        &self,
        _: Request<proto::HealthCheckRequest>,
    ) -> Result<Response<proto::HealthCheckResponse>, Status> {
        let message = proto::HealthCheckResponse {
            status: proto::ServingStatus::Serving.into(),
        };

        Ok(Response::new(message))
    }
}

async fn handle_batch_status(receiver: Option<BatchStatusReceiver>) -> Result<(), Status> {
    let status = match receiver {
        Some(receiver) => receiver.await,
        None => BatchStatus::Delivered,
    };

    match status {
        BatchStatus::Errored => Err(Status::internal("Delivery error")),
        BatchStatus::Rejected => Err(Status::data_loss("Delivery failed")),
        BatchStatus::Delivered => Ok(()),
    }
}

/// Configuration for the `vector` source.
#[configurable_component(source("vector", "Collect observability data from a Vector instance."))]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct VectorConfig {
    /// Version of the configuration.
    version: Option<VectorConfigVersion>,

    /// The socket address to listen for connections on.
    ///
    /// It _must_ include a port.
    pub address: SocketAddr,

    #[serde(default)]
    tls: Option<TlsEnableableConfig>,

    #[serde(default)]
    keepalive: GrpcKeepaliveConfig,

    /// The namespace to use for logs. This overrides the global setting.
    #[serde(default)]
    #[configurable(metadata(docs::hidden))]
    pub log_namespace: Option<bool>,
}

impl VectorConfig {
    /// Creates a `VectorConfig` with the given address.
    #[must_use]
    pub fn from_address(addr: SocketAddr) -> Self {
        Self {
            address: addr,
            ..Default::default()
        }
    }

    /// The source's TLS configuration, if any. Exposed so a wrapping source can build a
    /// [`TlsAcceptorReloader`] and watch the certificate files for rotation.
    #[must_use]
    pub const fn tls_config(&self) -> Option<&TlsEnableableConfig> {
        self.tls.as_ref()
    }

    /// Build the source serving a runtime-swappable TLS acceptor when `tls_reloader` is set.
    ///
    /// # Errors
    ///
    /// Returns an error if TLS cannot be configured, or if `tls_reloader` is set but TLS is
    /// disabled.
    pub async fn build_with_tls_reloader(
        &self,
        cx: SourceContext,
        tls_reloader: Option<TlsAcceptorReloader>,
    ) -> crate::Result<Source> {
        let tls_settings = MaybeTlsSettings::from_config(self.tls.as_ref(), true)?;
        // Binding would catch this too, but only once the source runs.
        if tls_reloader.is_some() && tls_settings.is_raw() {
            return Err(TlsError::ReloaderWithoutTls.into());
        }
        let acknowledgements = cx.acknowledgements;
        let log_namespace = cx.log_namespace(self.log_namespace);

        // Create the custom Vector service (existing).
        //
        // Compression negotiation (gzip, zstd) is handled centrally by
        // `DecompressionAndMetricsLayer` in `sources::util::grpc`, so we
        // deliberately do not call `.accept_compressed(..)` here.
        let vector_service = proto::Server::new(Service {
            pipeline: cx.out,
            acknowledgements,
            log_namespace,
        })
        // Tonic added a default of 4MB in 0.9. Bound this by the global decompressed-size
        // cap rather than `usize::MAX` so a single oversized message cannot drive unbounded
        // allocation on this unauthenticated listener.
        .max_decoding_message_size(max_decompressed_size_bytes());

        // Create the standard gRPC health service
        let (health_reporter, health_service) = health_reporter();

        // Register the Vector service as serving in the health reporter
        health_reporter
            .set_service_status("vector.Vector", tonic_health::ServingStatus::Serving)
            .await;

        // Combine both services using RoutesBuilder
        let mut builder = RoutesBuilder::default();
        builder
            .add_service(health_service)
            .add_service(vector_service);

        let source = run_grpc_server_with_routes(
            self.address,
            tls_settings,
            tls_reloader,
            builder.routes(),
            self.keepalive.clone(),
            cx.shutdown,
            Identity::new(),
        )
        .map_err(|error| {
            error!(message = "Source future failed.", %error);
            crate::sources::SourceError::from(error)
        });

        Ok(Box::pin(source))
    }
}

impl Default for VectorConfig {
    fn default() -> Self {
        Self {
            version: None,
            address: "0.0.0.0:6000".parse().unwrap(),
            tls: None,
            keepalive: GrpcKeepaliveConfig::default(),
            log_namespace: None,
        }
    }
}

impl GenerateConfig for VectorConfig {
    fn generate_config() -> serde_json::Value {
        serde_json::to_value(VectorConfig::default()).unwrap()
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "vector")]
impl SourceConfig for VectorConfig {
    async fn build(&self, cx: SourceContext) -> crate::Result<Source> {
        self.build_with_tls_reloader(cx, None).await
    }

    fn outputs(&self, global_log_namespace: LogNamespace) -> Vec<SourceOutput> {
        let log_namespace = global_log_namespace.merge(self.log_namespace);

        let schema_definition = NativeDeserializerConfig
            .schema_definition(log_namespace)
            .with_standard_vector_source_metadata();

        vec![SourceOutput::new_maybe_logs(
            DataType::all_bits(),
            schema_definition,
        )]
    }

    fn resources(&self) -> Vec<Resource> {
        vec![Resource::tcp(self.address)]
    }

    fn can_acknowledge(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod test {
    use vector_lib::{config::LogNamespace, lookup::owned_value_path, schema::Definition};
    use vrl::value::{Kind, kind::Collection};

    use super::VectorConfig;
    use crate::{
        SourceSender,
        config::{SourceConfig, SourceContext},
        test_util,
    };

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<super::VectorConfig>();
    }

    #[test]
    fn config_keepalive() {
        let config: VectorConfig = toml::from_str(
            r#"
                address = "0.0.0.0:6000"

                [keepalive]
                max_connection_age_secs = 300
                max_connection_age_grace_secs = 30
            "#,
        )
        .unwrap();

        assert_eq!(config.keepalive.max_connection_age_secs, Some(300));
        assert_eq!(config.keepalive.max_connection_age_grace_secs, Some(30));
    }

    #[tokio::test]
    async fn max_connection_age_closes_idle_connection() {
        use tokio::{
            io::AsyncReadExt,
            net::TcpStream,
            time::{Duration, sleep, timeout},
        };

        let (_guard, addr) = test_util::addr::next_addr();
        let source_config = format!(
            r#"
                address = "{addr}"

                [keepalive]
                max_connection_age_secs = 1
                max_connection_age_grace_secs = 1
            "#
        );
        let source: VectorConfig = toml::from_str(&source_config).unwrap();

        let (tx, _rx) = SourceSender::new_test();
        let server = source
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();
        tokio::spawn(server);
        test_util::wait_for_tcp(addr).await;

        let mut stream = TcpStream::connect(addr).await.unwrap();
        sleep(Duration::from_millis(1500)).await;

        let mut buf = [0; 32];
        let read = timeout(Duration::from_secs(2), async {
            loop {
                if stream.read(&mut buf).await.unwrap() == 0 {
                    break 0;
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(read, 0);
    }

    #[tokio::test]
    async fn max_connection_age_grace_closes_open_stream() {
        use tokio::time::{Duration, timeout};
        use tonic::transport::Channel;
        use tonic_health::pb::{HealthCheckRequest, health_client::HealthClient};

        let (_guard, addr) = test_util::addr::next_addr();
        let source: VectorConfig = toml::from_str(&format!(
            "address = \"{addr}\"\n[keepalive]\nmax_connection_age_secs = 1\nmax_connection_age_grace_secs = 2"
        ))
        .unwrap();
        let (tx, _rx) = SourceSender::new_test();
        let server = source
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();
        tokio::spawn(server);
        test_util::wait_for_tcp(addr).await;

        let channel = Channel::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut watch = HealthClient::new(channel)
            .watch(HealthCheckRequest {
                service: String::new(),
            })
            .await
            .unwrap()
            .into_inner();
        assert!(watch.message().await.unwrap().is_some());

        // The GOAWAY at the age leaves the stream open; the grace then closes the connection.
        assert!(
            timeout(Duration::from_secs(2), watch.message())
                .await
                .is_err()
        );
        assert!(
            timeout(Duration::from_secs(3), watch.message())
                .await
                .expect("connection should close at age + grace")
                .is_err()
        );
    }

    #[tokio::test]
    async fn max_connection_age_sends_goaway_and_finishes_in_flight_request() {
        use bytes::Bytes;
        use tokio::{
            net::TcpStream,
            time::{Duration, sleep, timeout},
        };

        let (_guard, addr) = test_util::addr::next_addr();
        let source: VectorConfig = toml::from_str(&format!(
            "address = \"{addr}\"\n[keepalive]\nmax_connection_age_secs = 1"
        ))
        .unwrap();
        let (tx, _rx) = SourceSender::new_test();
        let server = source
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();
        tokio::spawn(server);
        test_util::wait_for_tcp(addr).await;

        let tcp = TcpStream::connect(addr).await.unwrap();
        let (client, connection) = h2::client::handshake(tcp).await.unwrap();
        let connection = tokio::spawn(connection);
        let mut client = client.ready().await.unwrap();

        let request = || {
            http::Request::post(format!("http://{addr}/vector.Vector/HealthCheck"))
                .header("content-type", "application/grpc")
                .header("te", "trailers")
                .body(())
                .unwrap()
        };
        // Open the request but hold back its body until the connection has passed its max age.
        let (response, mut request_body) = client.send_request(request(), false).unwrap();
        sleep(Duration::from_millis(1500)).await;

        let error = client
            .send_request(request(), true)
            .expect_err("server should refuse new streams after GOAWAY");
        assert!(error.is_go_away() && error.is_remote(), "{error:?}");
        assert_eq!(error.reason(), Some(h2::Reason::NO_ERROR));

        // An empty `HealthCheckRequest` is a bare 5-byte gRPC message header.
        request_body
            .send_data(Bytes::from_static(&[0; 5]), true)
            .unwrap();
        let mut response_body = timeout(Duration::from_secs(2), response)
            .await
            .unwrap()
            .unwrap()
            .into_body();
        while let Some(chunk) = response_body.data().await {
            let chunk = chunk.unwrap();
            response_body
                .flow_control()
                .release_capacity(chunk.len())
                .unwrap();
        }
        let trailers = response_body.trailers().await.unwrap().unwrap();
        assert_eq!(trailers["grpc-status"], "0");

        // With no streams left, the server closes the connection cleanly.
        drop(client);
        timeout(Duration::from_secs(2), connection)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[test]
    fn output_schema_definition_vector_namespace() {
        let config = VectorConfig::default();

        let definitions = config
            .outputs(LogNamespace::Vector)
            .remove(0)
            .schema_definition(true);

        let expected_definition =
            Definition::new_with_default_metadata(Kind::any(), [LogNamespace::Vector])
                .with_metadata_field(
                    &owned_value_path!("vector", "source_type"),
                    Kind::bytes(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!("vector", "ingest_timestamp"),
                    Kind::timestamp(),
                    None,
                );

        assert_eq!(definitions, Some(expected_definition));
    }

    #[test]
    fn output_schema_definition_legacy_namespace() {
        let config = VectorConfig::default();

        let definitions = config
            .outputs(LogNamespace::Legacy)
            .remove(0)
            .schema_definition(true);

        let expected_definition = Definition::new_with_default_metadata(
            Kind::object(Collection::empty()),
            [LogNamespace::Legacy],
        )
        .with_event_field(&owned_value_path!("source_type"), Kind::bytes(), None)
        .with_event_field(&owned_value_path!("timestamp"), Kind::timestamp(), None);

        assert_eq!(definitions, Some(expected_definition));
    }

    #[tokio::test]
    async fn tls_reloader_requires_tls() {
        use crate::tls::{MaybeTlsSettings, TlsEnableableConfig, TlsError};

        assert!(VectorConfig::default().tls_config().is_none());

        let reloader =
            MaybeTlsSettings::from_config(Some(&TlsEnableableConfig::test_config()), true)
                .unwrap()
                .reloadable_acceptor()
                .unwrap();
        assert!(reloader.is_some());

        let (tx, _rx) = SourceSender::new_test();
        let result = VectorConfig::default()
            .build_with_tls_reloader(SourceContext::new_test(tx, None), reloader)
            .await;
        let error = result.err().expect("must not silently serve plaintext");
        assert!(
            matches!(error.downcast_ref(), Some(TlsError::ReloaderWithoutTls)),
            "unexpected error: {error}"
        );
    }

    fn self_signed_cert(
        common_name: &str,
    ) -> (
        openssl::x509::X509,
        openssl::pkey::PKey<openssl::pkey::Private>,
    ) {
        use openssl::{
            asn1::Asn1Time,
            bn::{BigNum, MsbOption},
            hash::MessageDigest,
            pkey::PKey,
            rsa::Rsa,
            x509::{X509, X509NameBuilder},
        };

        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();

        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", common_name).unwrap();
        let name = name.build();

        let mut serial = BigNum::new().unwrap();
        serial.rand(128, MsbOption::MAYBE_ZERO, false).unwrap();

        let mut builder = X509::builder().unwrap();
        builder.set_version(2).unwrap();
        builder
            .set_serial_number(&serial.to_asn1_integer().unwrap())
            .unwrap();
        builder.set_subject_name(&name).unwrap();
        builder.set_issuer_name(&name).unwrap();
        builder.set_pubkey(&key).unwrap();
        builder
            .set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        builder
            .set_not_after(&Asn1Time::days_from_now(1).unwrap())
            .unwrap();
        builder.sign(&key, MessageDigest::sha256()).unwrap();

        (builder.build(), key)
    }

    fn inline_tls_config(
        crt: &openssl::x509::X509Ref,
        key: &openssl::pkey::PKeyRef<openssl::pkey::Private>,
    ) -> crate::tls::TlsEnableableConfig {
        use crate::tls::{TlsConfig, TlsEnableableConfig};

        let crt_pem = String::from_utf8(crt.to_pem().unwrap()).unwrap();
        let key_pem = String::from_utf8(key.private_key_to_pem_pkcs8().unwrap()).unwrap();
        TlsEnableableConfig {
            enabled: Some(true),
            options: TlsConfig {
                crt_file: Some(crt_pem.into()),
                key_file: Some(key_pem.into()),
                ..Default::default()
            },
        }
    }

    async fn served_common_name(addr: std::net::SocketAddr) -> String {
        use std::pin::Pin;

        use openssl::{
            nid::Nid,
            ssl::{SslConnector, SslMethod, SslVerifyMode},
        };
        use tokio::net::TcpStream;
        use tokio_openssl::SslStream;

        let tcp = TcpStream::connect(addr).await.unwrap();
        let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
        builder.set_verify(SslVerifyMode::NONE);
        let mut config = builder.build().configure().unwrap();
        config.set_verify_hostname(false);
        let ssl = config.into_ssl("localhost").unwrap();

        let mut stream = SslStream::new(ssl, tcp).unwrap();
        Pin::new(&mut stream).connect().await.unwrap();

        let cert = stream
            .ssl()
            .peer_certificate()
            .expect("server presents a certificate");
        cert.subject_name()
            .entries_by_nid(Nid::COMMONNAME)
            .next()
            .unwrap()
            .data()
            .to_string()
            .unwrap()
    }

    #[tokio::test]
    async fn tls_reloader_swaps_served_certificate() {
        use vector_lib::tls::MaybeTls;

        use crate::tls::MaybeTlsSettings;

        let (crt_a, key_a) = self_signed_cert("old.example");
        let (crt_b, key_b) = self_signed_cert("new.example");

        let (_guard, addr) = test_util::addr::next_addr();
        let source = VectorConfig {
            address: addr,
            tls: Some(inline_tls_config(&crt_a, &key_a)),
            ..Default::default()
        };

        let reloader = MaybeTlsSettings::from_config(source.tls_config(), true)
            .unwrap()
            .reloadable_acceptor()
            .unwrap()
            .expect("tls enabled, so an acceptor should exist");

        let (tx, _rx) = SourceSender::new_test();
        let server = source
            .build_with_tls_reloader(SourceContext::new_test(tx, None), Some(reloader.clone()))
            .await
            .unwrap();
        let server_handle = tokio::spawn(server);
        test_util::wait_for_tcp(addr).await;

        assert_eq!(served_common_name(addr).await, "old.example");

        let new_tls_config = inline_tls_config(&crt_b, &key_b);
        let new_settings = MaybeTlsSettings::from_config(Some(&new_tls_config), true).unwrap();
        let new_tls = match &new_settings {
            MaybeTls::Tls(tls) => tls,
            MaybeTls::Raw(()) => unreachable!(),
        };
        reloader.reload(new_tls).unwrap();

        assert_eq!(served_common_name(addr).await, "new.example");

        server_handle.abort();
    }
}

#[cfg(feature = "sinks-vector")]
#[cfg(test)]
mod tests {
    use vector_lib::{assert_event_data_eq, config::log_schema};

    use super::*;
    use crate::{
        SourceSender,
        config::{SinkConfig as _, SinkContext},
        sinks::vector::VectorConfig as SinkConfig,
        test_util,
    };

    async fn run_test(compression: Option<&str>) {
        let (_guard, addr) = test_util::addr::next_addr();

        let source_config = format!("address: \"{addr}\"");
        let source: VectorConfig = serde_yaml::from_str(&source_config).unwrap();

        let (tx, rx) = SourceSender::new_test();
        let server = source
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();
        tokio::spawn(server);
        test_util::wait_for_tcp(addr).await;

        // Ideally, this would be a fully custom agent to send the data,
        // but the sink side already does such a test and this is good
        // to ensure interoperability.
        let sink_config = match compression {
            Some(c) => indoc::formatdoc! {r#"
                address: "http://{addr}"
                compression: "{c}"
            "#},
            None => format!("address: \"http://{addr}\"\n"),
        };
        let sink: SinkConfig = serde_yaml::from_str(&sink_config).unwrap();
        let cx = SinkContext::default();
        let (sink, _) = sink.build(cx).await.unwrap();

        let (mut events, stream) = test_util::random_events_with_stream(100, 100, None);
        sink.run(stream).await.unwrap();

        for event in &mut events {
            event.as_mut_log().insert(
                log_schema().source_type_key_target_path().unwrap(),
                "vector",
            );
        }

        let output = test_util::collect_ready(rx);
        assert_event_data_eq!(events, output);
    }

    #[tokio::test]
    async fn receive_message() {
        run_test(None).await;
    }

    #[tokio::test]
    async fn receive_gzip_compressed_message() {
        run_test(Some("gzip")).await;
    }

    #[tokio::test]
    async fn receive_zstd_compressed_message() {
        run_test(Some("zstd")).await;
    }

    #[tokio::test]
    async fn rejects_deeply_nested_protobuf() {
        use vector_lib::event::proto::{
            EventWrapper, Log, Value, ValueArray, ValueMap, event_wrapper, value,
        };

        let (_guard, addr) = test_util::addr::next_addr();
        let source: VectorConfig = serde_yaml::from_str(&format!("address: \"{addr}\"\n")).unwrap();
        let (tx, rx) = SourceSender::new_test();
        let server = tokio::spawn(
            source
                .build(SourceContext::new_test(tx, None))
                .await
                .unwrap(),
        );
        test_util::wait_for_tcp(addr).await;
        let mut client = proto::Client::connect(format!("http://{addr}"))
            .await
            .unwrap();

        let request = |depth| {
            let mut nested = Value {
                kind: Some(value::Kind::Integer(1)),
            };
            for _ in 0..depth {
                nested = Value {
                    kind: Some(value::Kind::Array(ValueArray {
                        items: vec![nested],
                    })),
                };
            }
            proto::PushEventsRequest {
                events: vec![EventWrapper {
                    event: Some(event_wrapper::Event::Log(Log {
                        value: Some(Value {
                            kind: Some(value::Kind::Map(ValueMap {
                                fields: [("nested".to_owned(), nested)].into(),
                            })),
                        }),
                        ..Default::default()
                    })),
                }],
            }
        };

        // Each array adds two Protobuf message levels. This exceeds Prost's depth
        // budget while remaining well below the request-size limit.
        let error = client.push_events(request(64)).await.unwrap_err();
        assert_eq!(error.code(), tonic::Code::Internal);
        assert!(error.message().contains("recursion limit reached"));

        client.push_events(request(1)).await.unwrap();
        assert_eq!(test_util::collect_ready(rx).len(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn custom_health_check_works() {
        use tonic::transport::Channel;

        let (_guard, addr) = test_util::addr::next_addr();

        let config = format!("address: \"{addr}\"");
        let source: VectorConfig = serde_yaml::from_str(&config).unwrap();

        let (tx, _rx) = SourceSender::new_test();
        let server = source
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();
        tokio::spawn(server);
        test_util::wait_for_tcp(addr).await;

        // Test the custom Vector health check endpoint
        let endpoint = format!("http://{addr}");
        let channel = Channel::from_shared(endpoint)
            .unwrap()
            .connect()
            .await
            .unwrap();

        let mut client = proto::Client::new(channel);
        let response = client
            .health_check(proto::HealthCheckRequest {})
            .await
            .unwrap();

        assert_eq!(
            response.into_inner().status,
            proto::ServingStatus::Serving as i32
        );
    }

    #[tokio::test]
    async fn standard_grpc_health_check_works() {
        use tonic_health::pb::health_check_response::ServingStatus;

        use tonic::transport::Channel;
        use tonic_health::pb::{HealthCheckRequest, health_client::HealthClient};

        let (_guard, addr) = test_util::addr::next_addr();

        let config = format!("address: \"{addr}\"");
        let source: VectorConfig = serde_yaml::from_str(&config).unwrap();

        let (tx, _rx) = SourceSender::new_test();
        let server = source
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();
        tokio::spawn(server);
        test_util::wait_for_tcp(addr).await;

        // Test the standard gRPC health check protocol
        let endpoint = format!("http://{addr}");
        let channel = Channel::from_shared(endpoint)
            .unwrap()
            .connect()
            .await
            .unwrap();

        let mut client = HealthClient::new(channel);

        // Check aggregate server health (empty service string)
        let response = client
            .check(HealthCheckRequest {
                service: String::new(),
            })
            .await
            .unwrap();

        assert_eq!(response.into_inner().status, ServingStatus::Serving as i32);

        // Check the named Vector service health
        let response = client
            .check(HealthCheckRequest {
                service: "vector.Vector".to_string(),
            })
            .await
            .unwrap();

        assert_eq!(response.into_inner().status, ServingStatus::Serving as i32);
    }

    #[tokio::test]
    async fn sink_reconnects_after_source_max_connection_age() {
        use futures::StreamExt;
        use tokio::time::{Duration, sleep};

        let (_guard, addr) = test_util::addr::next_addr();
        let source: VectorConfig = toml::from_str(&format!(
            "address = \"{addr}\"\n[keepalive]\nmax_connection_age_secs = 1"
        ))
        .unwrap();
        let (tx, _rx) = SourceSender::new_test();
        let server = source
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();
        tokio::spawn(server);
        test_util::wait_for_tcp(addr).await;

        // Retries are disabled, so the second batch must succeed on a new connection.
        let sink: SinkConfig = toml::from_str(&format!(
            "address = \"http://{addr}\"\nbatch.timeout_secs = 0.1\nrequest.retry_attempts = 0"
        ))
        .unwrap();
        let (sink, _) = sink.build(SinkContext::default()).await.unwrap();

        let (first_batch, first_receiver) = BatchNotifier::new_with_receiver();
        let (_, first_stream) = test_util::random_events_with_stream(16, 5, Some(first_batch));
        let (second_batch, second_receiver) = BatchNotifier::new_with_receiver();
        let (_, second_stream) = test_util::random_events_with_stream(16, 5, Some(second_batch));
        let wait_for_max_age = futures::stream::once(async move {
            assert_eq!(first_receiver.await, BatchStatus::Delivered);
            sleep(Duration::from_millis(1500)).await;
        })
        .filter_map(|()| std::future::ready(None));

        sink.run(first_stream.chain(wait_for_max_age).chain(second_stream))
            .await
            .unwrap();

        assert_eq!(second_receiver.await, BatchStatus::Delivered);
    }
}
