#![allow(clippy::missing_errors_doc)]

use std::{
    ffi::{c_int, c_void},
    fmt::Debug,
    net::SocketAddr,
    num::TryFromIntError,
    path::PathBuf,
    sync::LazyLock,
    time::Duration,
};

use foreign_types::ForeignType;
use openssl::{
    error::ErrorStack,
    ssl::{ConnectConfiguration, SslConnector, SslConnectorBuilder, SslMethod},
    x509::{
        X509VerifyResult,
        store::{X509Store, X509StoreBuilder},
    },
};
use snafu::{ResultExt, Snafu};
use tokio::net::TcpStream;
use tokio_openssl::SslStream;

use crate::tcp::{self, TcpKeepaliveConfig};

mod client_cert_verifier;
mod incoming;
mod maybe_tls;
mod outgoing;
mod reload;
mod settings;
#[cfg(test)]
mod test_util;

pub use client_cert_verifier::ClientCertVerifier;
pub use incoming::{CertificateMetadata, MaybeTlsIncomingStream, MaybeTlsListener};
pub use maybe_tls::MaybeTls;
pub use reload::{TlsAcceptorReloader, WeakTlsAcceptorReloader};
pub use settings::{
    MaybeTlsSettings, PEM_START_MARKER, TEST_PEM_CA_PATH, TEST_PEM_CLIENT_CRT_PATH,
    TEST_PEM_CLIENT_KEY_PATH, TEST_PEM_CRT_PATH, TEST_PEM_INTERMEDIATE_CA_PATH, TEST_PEM_KEY_PATH,
    TlsConfig, TlsEnableableConfig, TlsSettings, TlsSourceConfig, TlsVersion,
    cipher_list_security_level, host_protocol_version_range,
};

/// Install the built-in process-wide Rustls provider if none is already installed.
///
/// The `tls-ring` feature selects Ring and takes precedence over `tls-aws-lc`. Without either
/// feature, this does nothing and the caller must install a provider before constructing TLS
/// clients.
///
/// Call before constructing TLS clients when multiple providers are enabled.
/// Repeated or concurrent calls preserve the first installed provider.
pub fn install_default_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        cfg_if::cfg_if! {
            if #[cfg(feature = "tls-ring")] {
                _ = rustls::crypto::ring::default_provider().install_default();
            } else if #[cfg(feature = "tls-aws-lc")] {
                _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
            }
        }
    }
}

pub type Result<T> = std::result::Result<T, TlsError>;

/// The versions rustls always negotiates, and the range native-tls pins itself to.
pub const TLS12_TO_TLS13: (TlsVersion, TlsVersion) = (TlsVersion::Tls12, TlsVersion::Tls13);

/// Fails unless a TLS stack that ignores Vector's settings, and may negotiate any version in
/// `negotiable_range`, already guarantees `min`/`max`.
pub fn enforce_protocol_version_bounds(
    min: Option<TlsVersion>,
    max: Option<TlsVersion>,
    tls_stack: &'static str,
    (lowest, highest): (TlsVersion, TlsVersion),
) -> Result<()> {
    if min.is_some_and(|min| min > lowest) || max.is_some_and(|max| max < highest) {
        return Err(TlsError::ProtocolVersionUnenforceable {
            tls_stack,
            lowest,
            highest,
        });
    }
    Ok(())
}

pub type MaybeTlsStream<S> = MaybeTls<S, SslStream<S>>;

#[derive(Debug, Snafu)]
pub enum TlsError {
    #[snafu(display("Could not open {} file {:?}: {}", note, filename, source))]
    FileOpenFailed {
        note: &'static str,
        filename: PathBuf,
        source: std::io::Error,
    },
    #[snafu(display("Could not read {} file {:?}: {}", note, filename, source))]
    FileReadFailed {
        note: &'static str,
        filename: PathBuf,
        source: std::io::Error,
    },
    #[snafu(display("Could not build TLS connector: {}", source))]
    TlsBuildConnector { source: ErrorStack },
    #[snafu(display("Could not set TCP TLS identity: {}", source))]
    TlsIdentityError { source: ErrorStack },
    #[snafu(display("Could not export identity to DER: {}", source))]
    DerExportError { source: ErrorStack },
    #[snafu(display("Identity certificate is missing a key"))]
    MissingKey,
    #[snafu(display("Certificate file contains no certificates"))]
    MissingCertificate,
    #[snafu(display("Could not parse certificate in {:?}: {}", filename, source))]
    CertificateParseError {
        filename: PathBuf,
        source: ErrorStack,
    },
    #[snafu(display("Must specify both TLS key_file and crt_file"))]
    MissingCrtKeyFile,
    #[snafu(display("Could not parse X509 certificate in {:?}: {}", filename, source))]
    X509ParseError {
        filename: PathBuf,
        source: ErrorStack,
    },
    #[snafu(display("Could not parse private key in {:?}: {}", filename, source))]
    PrivateKeyParseError {
        filename: PathBuf,
        source: ErrorStack,
    },
    #[snafu(display("Could not build PKCS#12 archive for identity: {}", source))]
    Pkcs12Error { source: ErrorStack },
    #[snafu(display("Could not parse identity in {:?}: {}", filename, source))]
    IdentityParseError {
        filename: PathBuf,
        source: ErrorStack,
    },
    #[snafu(display("TLS configuration requires a certificate when enabled"))]
    MissingRequiredIdentity,
    #[snafu(display("A reloadable TLS acceptor requires TLS to be enabled"))]
    ReloaderWithoutTls,
    #[snafu(display(
        "A client certificate verifier requires a CA file to validate client certificates"
    ))]
    ClientCertVerifierWithoutCa,
    #[snafu(display(
        "A client certificate verifier cannot be combined with system root certificates"
    ))]
    ClientCertVerifierWithSystemRoots,
    #[snafu(display("TLS handshake failed: {}", source))]
    Handshake { source: openssl::ssl::Error },
    #[snafu(display(
        "TLS handshake failed: peer certificate rejected: {}: {}",
        reason,
        source
    ))]
    PeerCertificateRejected {
        source: openssl::ssl::Error,
        reason: X509VerifyResult,
    },
    #[snafu(display("Incoming listener failed: {}", source))]
    IncomingListener { source: tokio::io::Error },
    #[snafu(display("Creating the TLS acceptor failed: {}", source))]
    CreateAcceptor { source: ErrorStack },
    #[snafu(display("Error building SSL context: {}", source))]
    SslBuildError { source: openssl::error::ErrorStack },
    #[snafu(display("Error setting up the TLS certificate: {}", source))]
    SetCertificate { source: ErrorStack },
    #[snafu(display("Error setting up the TLS private key: {}", source))]
    SetPrivateKey { source: ErrorStack },
    #[snafu(display("Error setting up the TLS chain certificates: {}", source))]
    AddExtraChainCert { source: ErrorStack },
    #[snafu(display("Error creating a certificate store: {}", source))]
    NewStoreBuilder { source: ErrorStack },
    #[snafu(display("Error adding a certificate to a store: {}", source))]
    AddCertToStore { source: ErrorStack },
    #[snafu(display("Error setting up the verification certificate: {}", source))]
    SetVerifyCert { source: ErrorStack },
    #[snafu(display("Error setting the TLS protocol version: {}", source))]
    SetTlsVersion { source: ErrorStack },
    #[snafu(display("Invalid `ssl.cipher.suites`: {}", source))]
    InvalidCipherList { source: ErrorStack },
    #[snafu(display(
        "`min_version` ({}) must not be greater than `max_version` ({})",
        min,
        max
    ))]
    InvalidTlsVersionRange { min: TlsVersion, max: TlsVersion },
    #[snafu(display(
        "`tls.min_version` and `tls.max_version` require `tls.enabled: true`. Without it, the \
         component skips TLS or uses its TLS library's defaults."
    ))]
    ProtocolVersionWithoutTls,
    #[snafu(display(
        "No TLS protocol version is usable: the host's OpenSSL configuration allows none within \
         `min_version`/`max_version`. OpenSSL security levels above 0 also disable TLS v1.0 and \
         v1.1."
    ))]
    EmptyTlsVersionWindow,
    #[snafu(display(
        "`tls.min_version`/`tls.max_version` cannot be enforced by {}, which may negotiate \
         anything from {} to {}. Widen or remove the bound.",
        tls_stack,
        lowest,
        highest
    ))]
    ProtocolVersionUnenforceable {
        tls_stack: &'static str,
        lowest: TlsVersion,
        highest: TlsVersion,
    },
    #[snafu(display("Error setting the TLS session id context: {}", source))]
    SetSessionIdContext { source: ErrorStack },
    #[snafu(display("Error setting SNI: {}", source))]
    SetSni { source: ErrorStack },
    #[snafu(display("Error setting ALPN protocols: {}", source))]
    SetAlpnProtocols { source: ErrorStack },
    #[snafu(display(
        "Error encoding ALPN protocols, could not encode length as u8: {}",
        source
    ))]
    EncodeAlpnProtocols { source: TryFromIntError },
    #[snafu(display("PKCS#12 parse failed: {}", source))]
    ParsePkcs12 { source: ErrorStack },
    #[snafu(display("TCP bind failed: {}", source))]
    TcpBind { source: tokio::io::Error },
    #[snafu(display("{}", source))]
    Connect { source: tokio::io::Error },
    #[snafu(display("Could not get peer address: {}", source))]
    PeerAddress { source: std::io::Error },
    #[snafu(display("Security Framework Error: {}", source))]
    #[cfg(target_os = "macos")]
    SecurityFramework {
        source: security_framework::base::Error,
    },
    #[snafu(display("Schannel Error: {}", source))]
    #[cfg(windows)]
    Schannel { source: std::io::Error },
    #[cfg(any(windows, target_os = "macos"))]
    #[snafu(display("Unable to parse X509 from system cert: {}", source))]
    X509SystemParseError { source: ErrorStack },
    #[snafu(display("Creating an empty CA stack failed"))]
    NewCaStack { source: ErrorStack },
    #[snafu(display("Could not push intermediate certificate onto stack"))]
    CaStackPush { source: ErrorStack },
}

impl MaybeTlsStream<TcpStream> {
    pub fn peer_addr(&self) -> std::result::Result<SocketAddr, std::io::Error> {
        match self {
            Self::Raw(raw) => raw.peer_addr(),
            Self::Tls(tls) => tls.get_ref().peer_addr(),
        }
    }

    pub fn set_keepalive(&mut self, keepalive: TcpKeepaliveConfig) -> std::io::Result<()> {
        let stream = match self {
            Self::Raw(raw) => raw,
            Self::Tls(tls) => tls.get_ref(),
        };

        if let Some(time_secs) = keepalive.time_secs {
            let config = socket2::TcpKeepalive::new().with_time(Duration::from_secs(time_secs));

            tcp::set_keepalive(stream, &config)?;
        }

        Ok(())
    }

    pub fn set_send_buffer_bytes(&mut self, bytes: usize) -> std::io::Result<()> {
        let stream = match self {
            Self::Raw(raw) => raw,
            Self::Tls(tls) => tls.get_ref(),
        };

        tcp::set_send_buffer_size(stream, bytes)
    }

    pub fn set_receive_buffer_bytes(&mut self, bytes: usize) -> std::io::Result<()> {
        let stream = match self {
            Self::Raw(raw) => raw,
            Self::Tls(tls) => tls.get_ref(),
        };

        tcp::set_receive_buffer_size(stream, bytes)
    }
}

static SYSTEM_ROOT_STORE: LazyLock<Option<X509Store>> = LazyLock::new(|| {
    let load = || -> std::result::Result<X509Store, ErrorStack> {
        let mut store = X509StoreBuilder::new()?;
        store.set_default_paths()?;
        Ok(store.build())
    };
    load()
        .inspect_err(|error| {
            warn!(message = "Could not load the shared system root store; each TLS connector loads its own.", %error);
        })
        .ok()
});

unsafe extern "C" {
    fn X509_STORE_up_ref(store: *mut c_void) -> c_int;
}

fn shared_system_root_store() -> Option<X509Store> {
    let store = SYSTEM_ROOT_STORE.as_ref()?;
    // SAFETY: the static keeps `store` alive for the whole process. `X509_STORE_up_ref` adds the
    // reference that the returned `X509Store` owns, which the connector it is given frees.
    unsafe {
        (X509_STORE_up_ref(store.as_ptr().cast()) == 1).then(|| X509Store::from_ptr(store.as_ptr()))
    }
}

pub fn tls_connector_builder(settings: &MaybeTlsSettings) -> Result<SslConnectorBuilder> {
    let mut builder = SslConnector::builder(SslMethod::tls()).context(TlsBuildConnectorSnafu)?;
    if let Some(store) = shared_system_root_store() {
        builder.set_cert_store(store);
    }
    if let Some(settings) = settings.tls() {
        settings.apply_context(&mut builder)?;
    }
    Ok(builder)
}

fn tls_connector(settings: &MaybeTlsSettings) -> Result<ConnectConfiguration> {
    let mut configure = tls_connector_builder(settings)?
        .build()
        .configure()
        .context(TlsBuildConnectorSnafu)?;
    let tls_setting = settings.tls().cloned();
    if let Some(tls_setting) = &tls_setting {
        tls_setting
            .apply_connect_configuration(&mut configure, false)
            .context(SetSniSnafu)?;
    }
    Ok(configure)
}

#[cfg(test)]
mod tests {
    use rustls::crypto::CryptoProvider;

    use super::{
        TLS12_TO_TLS13, TlsVersion, enforce_protocol_version_bounds,
        install_default_crypto_provider,
    };

    /// Runs `test_name` in a child process and returns `true` in the parent.
    ///
    /// Rustls's process-wide provider cannot be reset between test cases.
    fn run_in_subprocess(test_name: &str) -> bool {
        if std::env::var("__VECTOR_CORE_CRYPTO_PROVIDER_TEST").is_ok() {
            return false;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .env("__VECTOR_CORE_CRYPTO_PROVIDER_TEST", "1")
            .args(["--exact", test_name, "--nocapture"])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "subprocess test failed:\nstdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr),
        );
        true
    }

    fn key_provider_name(provider: &CryptoProvider) -> String {
        format!("{:?}", provider.key_provider)
    }

    #[test]
    fn installs_built_in_crypto_provider() {
        if run_in_subprocess("tls::tests::installs_built_in_crypto_provider") {
            return;
        }

        cfg_if::cfg_if! {
            if #[cfg(feature = "tls-ring")] {
                let expected = Some(rustls::crypto::ring::default_provider());
            } else if #[cfg(feature = "tls-aws-lc")] {
                let expected = Some(rustls::crypto::aws_lc_rs::default_provider());
            } else {
                let expected: Option<CryptoProvider> = None;
            }
        }

        assert!(CryptoProvider::get_default().is_none());
        install_default_crypto_provider();
        assert_eq!(
            CryptoProvider::get_default().map(|provider| key_provider_name(provider)),
            expected.as_ref().map(key_provider_name),
        );
    }

    #[cfg(any(feature = "tls-ring", feature = "tls-aws-lc"))]
    #[test]
    fn preserves_installed_crypto_provider() {
        if run_in_subprocess("tls::tests::preserves_installed_crypto_provider") {
            return;
        }

        // Prefer a provider other than the one that would be installed.
        cfg_if::cfg_if! {
            if #[cfg(feature = "tls-aws-lc")] {
                let mut provider = rustls::crypto::aws_lc_rs::default_provider();
            } else {
                let mut provider = rustls::crypto::ring::default_provider();
            }
        }
        provider.cipher_suites.truncate(1);
        provider.install_default().unwrap();
        let original = std::sync::Arc::clone(CryptoProvider::get_default().unwrap());

        install_default_crypto_provider();

        assert!(std::sync::Arc::ptr_eq(
            &original,
            CryptoProvider::get_default().unwrap(),
        ));
    }

    #[test]
    fn bounds_must_lie_within_the_negotiable_range() {
        use TlsVersion::{Tls10, Tls12, Tls13};
        for (min, max, enforceable) in [
            (None, None, true),
            (Some(Tls10), Some(Tls13), true),
            (Some(Tls12), None, true),
            (Some(Tls13), None, false),
            (None, Some(Tls12), false),
        ] {
            let result = enforce_protocol_version_bounds(min, max, "async-nats", TLS12_TO_TLS13);
            assert_eq!(result.is_ok(), enforceable, "min {min:?}, max {max:?}");
        }
    }
}
