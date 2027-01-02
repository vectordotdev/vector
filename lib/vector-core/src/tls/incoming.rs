use std::{
    collections::HashMap,
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use arc_swap::ArcSwap;
use futures::{FutureExt, Stream, future::BoxFuture, stream};
use ipnet::IpNet;
use openssl::{
    ssl::{Ssl, SslAcceptor, SslMethod, SslOptions},
    x509::X509,
};
use snafu::ResultExt;
use tokio::{
    io::{self, AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore},
};
use tokio_openssl::SslStream;
use tonic::transport::{Certificate, server::Connected};

use super::{
    CreateAcceptorSnafu, IncomingListenerSnafu, MaybeTlsSettings, MaybeTlsStream, SslBuildSnafu,
    TcpBindSnafu, TlsAcceptorReloader, TlsError, TlsSettings, apply_cipher_policy,
    reload::TlsAcceptor,
};
use crate::tcp::{self, TcpKeepaliveConfig};

impl TlsSettings {
    pub fn acceptor(&self) -> crate::tls::Result<SslAcceptor> {
        if self.identity.is_none() {
            Err(TlsError::MissingRequiredIdentity)
        } else {
            let mut acceptor =
                SslAcceptor::mozilla_intermediate(SslMethod::tls()).context(CreateAcceptorSnafu)?;
            // The v4 preset disables TLS 1.3. Enable it without changing the legacy TLS policy.
            acceptor.clear_options(SslOptions::NO_TLSV1_3);
            apply_cipher_policy(&mut acceptor)?;
            self.apply_context_base(&mut acceptor, true)?;
            Ok(acceptor.build())
        }
    }
}

impl MaybeTlsSettings {
    pub async fn bind(&self, addr: &SocketAddr) -> crate::tls::Result<MaybeTlsListener> {
        self.bind_reloadable(addr, None).await
    }

    pub async fn bind_with_allowlist(
        &self,
        addr: &SocketAddr,
        allow_origin: Vec<IpNet>,
    ) -> crate::tls::Result<MaybeTlsListener> {
        Ok(self
            .bind_reloadable(addr, None)
            .await?
            .with_allowlist(Some(allow_origin)))
    }

    /// Bind a listener, optionally sharing a [`TlsAcceptorReloader`] so its acceptor can be swapped
    /// at runtime. When `reloader` is `Some`, connections accepted by the returned listener use the
    /// acceptor the reloader currently holds; otherwise the acceptor is fixed for the lifetime of
    /// the listener.
    ///
    /// Returns [`TlsError::ReloaderWithoutTls`] when `reloader` is `Some` but TLS is disabled: the
    /// caller expects TLS, so serving plaintext would silently drop it.
    pub async fn bind_reloadable(
        &self,
        addr: &SocketAddr,
        reloader: Option<TlsAcceptorReloader>,
    ) -> crate::tls::Result<MaybeTlsListener> {
        let listener = TcpListener::bind(addr).await.context(TcpBindSnafu)?;
        self.listen_reloadable(listener, reloader)
    }

    /// Like [`bind_reloadable`](Self::bind_reloadable), but for an already-bound listener.
    pub fn listen_reloadable(
        &self,
        listener: TcpListener,
        reloader: Option<TlsAcceptorReloader>,
    ) -> crate::tls::Result<MaybeTlsListener> {
        let acceptor = match (self, reloader) {
            (Self::Raw(()), Some(_)) => return Err(TlsError::ReloaderWithoutTls),
            (Self::Raw(()), None) => None,
            (Self::Tls(_), Some(reloader)) => Some(reloader.shared()),
            (Self::Tls(tls), None) => Some(Arc::new(ArcSwap::from_pointee(TlsAcceptor::build(
                tls, None,
            )?))),
        };

        Ok(MaybeTlsListener {
            listener,
            acceptor,
            origin_filter: None,
            keepalive: None,
        })
    }
}

pub struct MaybeTlsListener {
    listener: TcpListener,
    acceptor: Option<Arc<ArcSwap<TlsAcceptor>>>,
    origin_filter: Option<Vec<IpNet>>,
    keepalive: Option<TcpKeepaliveConfig>,
}

impl MaybeTlsListener {
    pub async fn accept(&mut self) -> crate::tls::Result<MaybeTlsIncomingStream<TcpStream>> {
        let (stream, peer_addr) = self
            .listener
            .accept()
            .await
            .context(IncomingListenerSnafu)?;

        if let Some(keepalive) = self.keepalive
            && let Some(time_secs) = keepalive.time_secs
        {
            let config =
                socket2::TcpKeepalive::new().with_time(std::time::Duration::from_secs(time_secs));
            if let Err(error) = tcp::set_keepalive(&stream, &config) {
                warn!(message = "Failed to set TCP keepalive on accepted connection.", %error);
            }
        }

        let listener = MaybeTlsIncomingStream::new(
            stream,
            peer_addr,
            self.acceptor
                .as_ref()
                .map(|acceptor| acceptor.load().acceptor.clone()),
        );

        if let Some(origin_filter) = &self.origin_filter {
            if origin_filter
                .iter()
                .any(|net| net.contains(&listener.peer_addr().ip()))
            {
                Ok(listener)
            } else {
                Err(TlsError::Connect {
                    source: std::io::ErrorKind::ConnectionRefused.into(),
                })
            }
        } else {
            Ok(listener)
        }
    }

    async fn into_accept(
        mut self,
    ) -> (crate::tls::Result<MaybeTlsIncomingStream<TcpStream>>, Self) {
        (self.accept().await, self)
    }

    pub fn accept_stream(
        self,
    ) -> impl Stream<Item = crate::tls::Result<MaybeTlsIncomingStream<TcpStream>>> {
        let mut accept = Box::pin(self.into_accept());
        stream::poll_fn(move |context| match accept.as_mut().poll(context) {
            Poll::Ready((item, this)) => {
                accept.set(this.into_accept());
                Poll::Ready(Some(item))
            }
            Poll::Pending => Poll::Pending,
        })
    }

    pub fn accept_stream_limited(
        self,
        max_connections: Option<u32>,
    ) -> impl Stream<
        Item = (
            crate::tls::Result<MaybeTlsIncomingStream<TcpStream>>,
            Option<OwnedSemaphorePermit>,
        ),
    > {
        let mut connection_semaphore_future = max_connections.map(|max| {
            let semaphore = Arc::new(Semaphore::new(max as usize));
            let future = Box::pin(semaphore.clone().acquire_owned());
            (semaphore, future)
        });

        let mut accept = Box::pin(self.into_accept());
        stream::poll_fn(move |context| {
            let permit = match connection_semaphore_future.as_mut() {
                Some((semaphore, future)) => match future.as_mut().poll(context) {
                    Poll::Ready(permit) => {
                        future.set(semaphore.clone().acquire_owned());
                        permit.ok()
                    }
                    Poll::Pending => return Poll::Pending,
                },
                None => None,
            };
            match accept.as_mut().poll(context) {
                Poll::Ready((item, this)) => {
                    accept.set(this.into_accept());
                    Poll::Ready(Some((item, permit)))
                }
                Poll::Pending => Poll::Pending,
            }
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, std::io::Error> {
        self.listener.local_addr()
    }

    #[must_use]
    pub fn with_allowlist(mut self, allowlist: Option<Vec<IpNet>>) -> Self {
        self.origin_filter = allowlist;
        self
    }

    #[must_use]
    pub fn with_keepalive(mut self, keepalive: Option<TcpKeepaliveConfig>) -> Self {
        self.keepalive = keepalive;
        self
    }
}

impl From<TcpListener> for MaybeTlsListener {
    fn from(listener: TcpListener) -> Self {
        Self {
            listener,
            acceptor: None,
            origin_filter: None,
            keepalive: None,
        }
    }
}

pub struct MaybeTlsIncomingStream<S> {
    state: StreamState<S>,
    // BoxFuture doesn't allow access to the inner stream, but users
    // of MaybeTlsIncomingStream want access to the peer address while
    // still handshaking, so we have to cache it here.
    peer_addr: SocketAddr,
}

enum StreamState<S> {
    Accepted(MaybeTlsStream<S>),
    Accepting(BoxFuture<'static, Result<SslStream<S>, TlsError>>),
    AcceptError(String),
    Closed,
}

impl<S> MaybeTlsIncomingStream<S> {
    pub const fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }

    /// None if connection still hasn't been established.
    pub fn get_ref(&self) -> Option<&S> {
        use super::MaybeTls;

        match &self.state {
            StreamState::Accepted(stream) => Some(match stream {
                MaybeTls::Raw(s) => s,
                MaybeTls::Tls(s) => s.get_ref(),
            }),
            StreamState::Accepting(_) | StreamState::AcceptError(_) | StreamState::Closed => None,
        }
    }

    pub const fn ssl_stream(&self) -> Option<&SslStream<S>> {
        use super::MaybeTls;

        match &self.state {
            StreamState::Accepted(stream) => match stream {
                MaybeTls::Raw(_) => None,
                MaybeTls::Tls(s) => Some(s),
            },
            StreamState::Accepting(_) | StreamState::AcceptError(_) | StreamState::Closed => None,
        }
    }

    pub fn get_mut(&mut self) -> Option<&mut S> {
        use super::MaybeTls;

        match &mut self.state {
            StreamState::Accepted(stream) => Some(match stream {
                MaybeTls::Raw(s) => s,
                MaybeTls::Tls(s) => s.get_mut(),
            }),
            StreamState::Accepting(_) | StreamState::AcceptError(_) | StreamState::Closed => None,
        }
    }
}

/// Whether the handshake failed because the peer certificate failed verification.
fn is_certificate_verify_failure(error: &openssl::ssl::Error) -> bool {
    // From OpenSSL's `err.h` and `sslerr.h`; `openssl-sys` does not export them.
    const ERR_LIB_SSL: std::ffi::c_int = 20;
    const SSL_R_CERTIFICATE_VERIFY_FAILED: std::ffi::c_int = 134;

    error.code() == openssl::ssl::ErrorCode::SSL
        && error.ssl_error().is_some_and(|stack| {
            stack.errors().iter().any(|error| {
                error.library_code() == ERR_LIB_SSL
                    && error.reason_code() == SSL_R_CERTIFICATE_VERIFY_FAILED
            })
        })
}

impl MaybeTlsIncomingStream<TcpStream> {
    pub(super) fn new(
        stream: TcpStream,
        peer_addr: SocketAddr,
        acceptor: Option<SslAcceptor>,
    ) -> Self {
        let state = match acceptor {
            Some(acceptor) => StreamState::Accepting(
                async move {
                    let ssl = Ssl::new(acceptor.context()).context(SslBuildSnafu)?;
                    let mut stream = SslStream::new(ssl, stream).context(SslBuildSnafu)?;
                    if let Err(source) = Pin::new(&mut stream).accept().await {
                        // The error itself only says verification failed; the verify result says why.
                        let error = if is_certificate_verify_failure(&source) {
                            let reason = stream.ssl().verify_result();
                            TlsError::PeerCertificateRejected { source, reason }
                        } else {
                            TlsError::Handshake { source }
                        };
                        return Err(error);
                    }
                    Ok(stream)
                }
                .boxed(),
            ),
            None => StreamState::Accepted(MaybeTlsStream::Raw(stream)),
        };
        Self { state, peer_addr }
    }

    // Explicit handshake method
    pub async fn handshake(&mut self) -> crate::tls::Result<()> {
        if let StreamState::Accepting(fut) = &mut self.state {
            let stream = fut.await?;
            self.state = StreamState::Accepted(MaybeTlsStream::Tls(stream));
        }

        Ok(())
    }

    pub fn set_keepalive(&mut self, keepalive: TcpKeepaliveConfig) -> io::Result<()> {
        let stream = self.get_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "Can't set keepalive on connection that has not been accepted yet.",
            )
        })?;

        if let Some(time_secs) = keepalive.time_secs {
            let config =
                socket2::TcpKeepalive::new().with_time(std::time::Duration::from_secs(time_secs));

            tcp::set_keepalive(stream, &config)?;
        }

        Ok(())
    }

    pub fn set_receive_buffer_bytes(&mut self, bytes: usize) -> std::io::Result<()> {
        let stream = self.get_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "Can't set receive buffer size on connection that has not been accepted yet.",
            )
        })?;

        tcp::set_receive_buffer_size(stream, bytes)
    }

    fn poll_io<T, F>(self: Pin<&mut Self>, cx: &mut Context, poll_fn: F) -> Poll<io::Result<T>>
    where
        F: FnOnce(Pin<&mut MaybeTlsStream<TcpStream>>, &mut Context) -> Poll<io::Result<T>>,
    {
        let this = self.get_mut();
        loop {
            return match &mut this.state {
                StreamState::Accepted(stream) => poll_fn(Pin::new(stream), cx),
                StreamState::Accepting(fut) => match std::task::ready!(fut.as_mut().poll(cx)) {
                    Ok(stream) => {
                        this.state = StreamState::Accepted(MaybeTlsStream::Tls(stream));
                        continue;
                    }
                    Err(error) => {
                        let error = io::Error::other(error);
                        this.state = StreamState::AcceptError(error.to_string());
                        Poll::Ready(Err(error))
                    }
                },
                StreamState::AcceptError(error) => {
                    Poll::Ready(Err(io::Error::other(error.clone())))
                }
                StreamState::Closed => Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
            };
        }
    }
}

impl AsyncRead for MaybeTlsIncomingStream<TcpStream> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.poll_io(cx, |s, cx| s.poll_read(cx, buf))
    }
}

impl AsyncWrite for MaybeTlsIncomingStream<TcpStream> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.poll_io(cx, |s, cx| s.poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        self.poll_io(cx, AsyncWrite::poll_flush)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match &mut this.state {
            StreamState::Accepted(stream) => match Pin::new(stream).poll_shutdown(cx) {
                Poll::Ready(Ok(())) => {
                    this.state = StreamState::Closed;
                    Poll::Ready(Ok(()))
                }
                poll_result => poll_result,
            },
            StreamState::Accepting(fut) => match std::task::ready!(fut.as_mut().poll(cx)) {
                Ok(stream) => {
                    this.state = StreamState::Accepted(MaybeTlsStream::Tls(stream));
                    Poll::Pending
                }
                Err(error) => {
                    let error = io::Error::other(error);
                    this.state = StreamState::AcceptError(error.to_string());
                    Poll::Ready(Err(error))
                }
            },
            StreamState::AcceptError(error) => Poll::Ready(Err(io::Error::other(error.clone()))),
            StreamState::Closed => Poll::Ready(Ok(())),
        }
    }
}

#[derive(Debug)]
pub struct CertificateMetadata {
    pub country_name: Option<String>,
    pub state_or_province_name: Option<String>,
    pub locality_name: Option<String>,
    pub organization_name: Option<String>,
    pub organizational_unit_name: Option<String>,
    pub common_name: Option<String>,
    pub subject_altnames: Vec<String>,
}

impl CertificateMetadata {
    pub fn subject(&self) -> String {
        let mut components = Vec::<String>::with_capacity(6);
        if let Some(cn) = &self.common_name {
            components.push(format!("CN={cn}"));
        }
        if let Some(ou) = &self.organizational_unit_name {
            components.push(format!("OU={ou}"));
        }
        if let Some(o) = &self.organization_name {
            components.push(format!("O={o}"));
        }
        if let Some(l) = &self.locality_name {
            components.push(format!("L={l}"));
        }
        if let Some(st) = &self.state_or_province_name {
            components.push(format!("ST={st}"));
        }
        if let Some(c) = &self.country_name {
            components.push(format!("C={c}"));
        }
        components.join(",")
    }

    pub fn subject_altnames(&self) -> String {
        self.subject_altnames.join(",")
    }
}

impl From<X509> for CertificateMetadata {
    fn from(cert: X509) -> Self {
        let mut subject_metadata: HashMap<String, String> = HashMap::new();
        for entry in cert.subject_name().entries() {
            let data_string = entry.data().to_string().unwrap_or_default();
            subject_metadata.insert(entry.object().to_string(), data_string);
        }
        let subject_altnames = cert.subject_alt_names().map_or_else(Vec::new, |names| {
            names
                .iter()
                .filter_map(|name| {
                    if let Some(dns) = name.dnsname() {
                        Some(format!("DNS:{dns}"))
                    } else if let Some(email) = name.email() {
                        Some(format!("email:{email}"))
                    } else if let Some(uri) = name.uri() {
                        Some(format!("URI:{uri}"))
                    } else {
                        name.ipaddress().and_then(|ip| match ip.len() {
                            4 => Some(format!(
                                "IP Address:{}",
                                IpAddr::V4(Ipv4Addr::new(ip[0], ip[1], ip[2], ip[3]))
                            )),
                            16 => Some(format!(
                                "IP Address:{}",
                                IpAddr::V6(Ipv6Addr::from(u128::from_be_bytes(
                                    ip.try_into().expect("ip address length checked"),
                                )))
                            )),
                            _ => None,
                        })
                    }
                })
                .collect()
        });
        Self {
            country_name: subject_metadata.get("countryName").cloned(),
            state_or_province_name: subject_metadata.get("stateOrProvinceName").cloned(),
            locality_name: subject_metadata.get("localityName").cloned(),
            organization_name: subject_metadata.get("organizationName").cloned(),
            organizational_unit_name: subject_metadata.get("organizationalUnitName").cloned(),
            common_name: subject_metadata.get("commonName").cloned(),
            subject_altnames,
        }
    }
}

#[derive(Clone)]
pub struct MaybeTlsConnectInfo {
    pub remote_addr: SocketAddr,
    pub peer_certs: Option<Vec<Certificate>>,
}

impl Connected for MaybeTlsIncomingStream<TcpStream> {
    type ConnectInfo = MaybeTlsConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        MaybeTlsConnectInfo {
            remote_addr: self.peer_addr(),
            peer_certs: self
                .ssl_stream()
                .and_then(|s| s.ssl().peer_cert_chain())
                .map(|s| {
                    s.into_iter()
                        .filter_map(|c| c.to_pem().ok())
                        .map(Certificate::from_pem)
                        .collect()
                }),
        }
    }
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use openssl::{
        hash::MessageDigest,
        pkey::PKey,
        rsa::Rsa,
        ssl::{SslConnector, SslVersion},
        x509::{X509NameBuilder, extension::SubjectAlternativeName},
    };
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;
    use crate::tls::{TlsConfig, test_util::self_signed_ca};

    async fn negotiate_tls(version: SslVersion) {
        let (certificate, key) = self_signed_ca("localhost");
        let certificate_pem = String::from_utf8(certificate.to_pem().unwrap()).unwrap();
        let settings = TlsSettings::from_options(Some(&TlsConfig {
            ca_file: Some(certificate_pem.clone().into()),
            crt_file: Some(certificate_pem.into()),
            key_file: Some(
                String::from_utf8(key.private_key_to_pem_pkcs8().unwrap())
                    .unwrap()
                    .into(),
            ),
            verify_certificate: Some(true),
            alpn_protocols: Some(vec!["h2".into()]),
            ..Default::default()
        }))
        .unwrap();
        let mut connector = SslConnector::builder(SslMethod::tls()).unwrap();
        settings.apply_context(&mut connector).unwrap();
        connector.set_min_proto_version(Some(version)).unwrap();
        connector.set_max_proto_version(Some(version)).unwrap();
        let settings = MaybeTlsSettings::Tls(settings);
        let mut listener = settings
            .bind(&"127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();

        let server = async {
            let mut stream = listener.accept().await.unwrap();
            stream.handshake().await.unwrap();
            let ssl = stream.ssl_stream().unwrap().ssl();
            assert_eq!(ssl.version2(), Some(version));
            assert_eq!(ssl.selected_alpn_protocol(), Some(b"h2".as_slice()));
            assert!(ssl.peer_certificate().is_some());
            stream.write_all(b"ok").await.unwrap();
        };
        let client = async {
            let tcp = TcpStream::connect(address).await.unwrap();
            let ssl = connector
                .build()
                .configure()
                .unwrap()
                .into_ssl("localhost")
                .unwrap();
            let mut stream = SslStream::new(ssl, tcp).unwrap();
            Pin::new(&mut stream).connect().await.unwrap();
            assert_eq!(stream.ssl().version2(), Some(version));
            assert_eq!(
                stream.ssl().selected_alpn_protocol(),
                Some(b"h2".as_slice())
            );
            let mut response = [0; 2];
            stream.read_exact(&mut response).await.unwrap();
            assert_eq!(&response, b"ok");
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(server, client);
        })
        .await
        .expect("TLS handshake and application data should complete");
    }

    #[tokio::test]
    async fn negotiate_tls12() {
        negotiate_tls(SslVersion::TLS1_2).await;
    }

    #[tokio::test]
    async fn negotiate_tls13() {
        negotiate_tls(SslVersion::TLS1_3).await;
    }

    #[test]
    fn certificate_metadata_full() {
        let example_meta = CertificateMetadata {
            common_name: Some("common".to_owned()),
            country_name: Some("country".to_owned()),
            locality_name: Some("locality".to_owned()),
            organization_name: Some("organization".to_owned()),
            organizational_unit_name: Some("org_unit".to_owned()),
            state_or_province_name: Some("state".to_owned()),
            subject_altnames: vec!["DNS:example.com".to_owned()],
        };

        let expected = format!(
            "CN={},OU={},O={},L={},ST={},C={}",
            example_meta.common_name.as_ref().unwrap(),
            example_meta.organizational_unit_name.as_ref().unwrap(),
            example_meta.organization_name.as_ref().unwrap(),
            example_meta.locality_name.as_ref().unwrap(),
            example_meta.state_or_province_name.as_ref().unwrap(),
            example_meta.country_name.as_ref().unwrap()
        );
        assert_eq!(expected, example_meta.subject());
    }

    #[test]
    fn certificate_metadata_partial() {
        let example_meta = CertificateMetadata {
            common_name: Some("common".to_owned()),
            country_name: Some("country".to_owned()),
            locality_name: None,
            organization_name: Some("organization".to_owned()),
            organizational_unit_name: Some("org_unit".to_owned()),
            state_or_province_name: None,
            subject_altnames: vec![],
        };

        let expected = format!(
            "CN={},OU={},O={},C={}",
            example_meta.common_name.as_ref().unwrap(),
            example_meta.organizational_unit_name.as_ref().unwrap(),
            example_meta.organization_name.as_ref().unwrap(),
            example_meta.country_name.as_ref().unwrap()
        );
        assert_eq!(expected, example_meta.subject());
    }

    #[test]
    fn certificate_metadata_subject_altnames() {
        let example_meta = CertificateMetadata {
            common_name: None,
            country_name: None,
            locality_name: None,
            organization_name: None,
            organizational_unit_name: None,
            state_or_province_name: None,
            subject_altnames: vec![
                "DNS:example.com".to_owned(),
                "IP Address:1.2.3.4".to_owned(),
            ],
        };
        assert_eq!(
            "DNS:example.com,IP Address:1.2.3.4",
            example_meta.subject_altnames()
        );

        let empty_meta = CertificateMetadata {
            common_name: None,
            country_name: None,
            locality_name: None,
            organization_name: None,
            organizational_unit_name: None,
            state_or_province_name: None,
            subject_altnames: vec![],
        };
        assert_eq!("", empty_meta.subject_altnames());
    }

    #[test]
    fn certificate_metadata_from_x509() {
        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();

        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", "example.com").unwrap();
        let name = name.build();

        let mut builder = X509::builder().unwrap();
        builder.set_version(2).unwrap();
        builder.set_subject_name(&name).unwrap();
        builder.set_issuer_name(&name).unwrap();
        builder.set_pubkey(&key).unwrap();
        let san = SubjectAlternativeName::new()
            .dns("example.com")
            .email("admin@example.com")
            .uri("https://example.com")
            .ip("1.2.3.4")
            .build(&builder.x509v3_context(None, None))
            .unwrap();
        builder.append_extension(san).unwrap();
        builder.sign(&key, MessageDigest::sha256()).unwrap();
        let cert = builder.build();

        let metadata = CertificateMetadata::from(cert);

        assert_eq!(
            "DNS:example.com,email:admin@example.com,URI:https://example.com,IP Address:1.2.3.4",
            metadata.subject_altnames()
        );
    }

    #[tokio::test]
    async fn listen_reloadable_applies_tls_to_an_already_bound_listener() {
        use std::pin::Pin;

        use openssl::ssl::SslConnector;

        use crate::tls::{
            TEST_PEM_CRT_PATH, TEST_PEM_INTERMEDIATE_CA_PATH, TEST_PEM_KEY_PATH, TlsConfig,
            TlsEnableableConfig,
        };

        let server = MaybeTlsSettings::from_config(
            Some(&TlsEnableableConfig {
                enabled: Some(true),
                options: TlsConfig {
                    crt_file: Some(TEST_PEM_CRT_PATH.into()),
                    key_file: Some(TEST_PEM_KEY_PATH.into()),
                    ..Default::default()
                },
            }),
            true,
        )
        .unwrap();
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let mut listener = server
            .listen_reloadable(TcpListener::from_std(std_listener).unwrap(), None)
            .unwrap();
        let addr = listener.local_addr().unwrap();

        let accept =
            tokio::spawn(async move { listener.accept().await.unwrap().handshake().await });

        let client = TlsSettings::from_options(Some(&TlsConfig {
            ca_file: Some(TEST_PEM_INTERMEDIATE_CA_PATH.into()),
            ..Default::default()
        }))
        .unwrap();
        let tcp = TcpStream::connect(addr).await.unwrap();
        let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
        client.apply_context(&mut builder).unwrap();
        let ssl = builder
            .build()
            .configure()
            .unwrap()
            .into_ssl("localhost")
            .unwrap();
        let mut stream = SslStream::new(ssl, tcp).unwrap();
        Pin::new(&mut stream).connect().await.unwrap();

        accept.await.unwrap().unwrap();
    }
}
