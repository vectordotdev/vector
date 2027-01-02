use std::{
    collections::HashMap,
    fmt,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
};

use super::{
    AddCertToStoreSnafu, AddExtraChainCertSnafu, CaStackPushSnafu, ClientCertVerifier,
    CreateAcceptorSnafu, EncodeAlpnProtocolsSnafu, FileOpenFailedSnafu, FileReadFailedSnafu,
    InvalidCipherListSnafu, MaybeTls, NewCaStackSnafu, NewStoreBuilderSnafu, ParsePkcs12Snafu,
    PrivateKeyParseSnafu, Result, SetAlpnProtocolsSnafu, SetCertificateSnafu, SetPrivateKeySnafu,
    SetSessionIdContextSnafu, SetTlsVersionSnafu, SetVerifyCertSnafu, SslBuildSnafu, TlsError,
    X509ParseSnafu, client_cert_verifier::verify_client_cert,
};
use cfg_if::cfg_if;
use lookup::lookup_v2::OptionalValuePath;
use openssl::{
    pkcs12::Pkcs12,
    pkey::{PKey, Private},
    ssl::{
        AlpnError, ConnectConfiguration, SslContextBuilder, SslMethod, SslOptions,
        SslSessionCacheMode, SslVerifyMode, SslVersion, select_next_proto,
    },
    stack::Stack,
    x509::{X509, store::X509StoreBuilder, verify::X509CheckFlags},
};
use snafu::ResultExt;
use vector_config::configurable_component;

pub const PEM_START_MARKER: &str = "-----BEGIN ";

pub const TEST_PEM_CA_PATH: &str = "tests/data/ca/certs/ca.cert.pem";
pub const TEST_PEM_INTERMEDIATE_CA_PATH: &str =
    "tests/data/ca/intermediate_server/certs/ca-chain.cert.pem";
pub const TEST_PEM_CRT_PATH: &str =
    "tests/data/ca/intermediate_server/certs/localhost-chain.cert.pem";
pub const TEST_PEM_KEY_PATH: &str = "tests/data/ca/intermediate_server/private/localhost.key.pem";
pub const TEST_PEM_CLIENT_CRT_PATH: &str =
    "tests/data/ca/intermediate_client/certs/localhost-chain.cert.pem";
pub const TEST_PEM_CLIENT_KEY_PATH: &str =
    "tests/data/ca/intermediate_client/private/localhost.key.pem";

/// Configures the TLS options for incoming/outgoing connections.
#[configurable_component]
#[derive(Clone, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct TlsEnableableConfig {
    /// Whether to require TLS for incoming or outgoing connections.
    ///
    /// When enabled and used for incoming connections, an identity certificate is also required. See `tls.crt_file` for
    /// more information.
    pub enabled: Option<bool>,

    #[serde(flatten)]
    pub options: TlsConfig,
}

impl TlsEnableableConfig {
    pub fn enabled() -> Self {
        Self {
            enabled: Some(true),
            ..Self::default()
        }
    }

    pub fn test_config() -> Self {
        Self {
            enabled: Some(true),
            options: TlsConfig::test_config(),
        }
    }
}

/// `TlsEnableableConfig` for `sources`, adding metadata from the client certificate.
#[configurable_component]
#[derive(Clone, Debug, Default)]
pub struct TlsSourceConfig {
    /// Event field for client certificate metadata.
    pub client_metadata_key: Option<OptionalValuePath>,

    #[serde(flatten)]
    pub tls_config: TlsEnableableConfig,
}

/// TLS protocol version.
#[configurable_component]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TlsVersion {
    /// TLS v1.0, deprecated by RFC 8996.
    #[serde(rename = "TLSv1")]
    Tls10,

    /// TLS v1.1, deprecated by RFC 8996.
    #[serde(rename = "TLSv1.1")]
    Tls11,

    /// TLS v1.2.
    #[serde(rename = "TLSv1.2")]
    Tls12,

    /// TLS v1.3.
    #[serde(rename = "TLSv1.3")]
    Tls13,
}

impl TlsVersion {
    const ALL: [Self; 4] = [Self::Tls10, Self::Tls11, Self::Tls12, Self::Tls13];

    const fn as_ssl_version(self) -> SslVersion {
        match self {
            Self::Tls10 => SslVersion::TLS1,
            Self::Tls11 => SslVersion::TLS1_1,
            Self::Tls12 => SslVersion::TLS1_2,
            Self::Tls13 => SslVersion::TLS1_3,
        }
    }

    const fn disable_option(self) -> SslOptions {
        match self {
            Self::Tls10 => SslOptions::NO_TLSV1,
            Self::Tls11 => SslOptions::NO_TLSV1_1,
            Self::Tls12 => SslOptions::NO_TLSV1_2,
            Self::Tls13 => SslOptions::NO_TLSV1_3,
        }
    }

    fn from_ssl_version(version: SslVersion) -> Option<Self> {
        match version {
            SslVersion::TLS1 => Some(Self::Tls10),
            SslVersion::TLS1_1 => Some(Self::Tls11),
            SslVersion::TLS1_2 => Some(Self::Tls12),
            SslVersion::TLS1_3 => Some(Self::Tls13),
            _ => None,
        }
    }
}

impl fmt::Display for TlsVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Tls10 => "TLSv1",
            Self::Tls11 => "TLSv1.1",
            Self::Tls12 => "TLSv1.2",
            Self::Tls13 => "TLSv1.3",
        })
    }
}

/// TLS configuration.
#[configurable_component]
#[derive(Clone, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    /// Enables certificate verification. For components that create a server, this requires that the
    /// client connections have a valid client certificate. For components that initiate requests,
    /// this validates that the upstream has a valid certificate.
    ///
    /// If enabled, certificates must not be expired and must be issued by a trusted
    /// issuer. This verification operates in a hierarchical manner, checking that the leaf certificate (the
    /// certificate presented by the client/server) is not only valid, but that the issuer of that certificate is also valid, and
    /// so on, until the verification process reaches a root certificate.
    ///
    /// Do NOT set this to `false` unless you understand the risks of not verifying the validity of certificates.
    pub verify_certificate: Option<bool>,

    /// Enables hostname verification.
    ///
    /// If enabled, the hostname used to connect to the remote host must be present in the TLS certificate presented by
    /// the remote host, either as the Common Name or as an entry in the Subject Alternative Name extension.
    ///
    /// Only relevant for outgoing connections.
    ///
    /// Do NOT set this to `false` unless you understand the risks of not verifying the remote hostname.
    pub verify_hostname: Option<bool>,

    /// Sets the list of supported ALPN protocols.
    ///
    /// Declare the supported ALPN protocols, which are used during negotiation with a peer. They are prioritized in the order
    /// that they are defined.
    #[configurable(metadata(docs::examples = "h2"))]
    pub alpn_protocols: Option<Vec<String>>,

    /// Absolute path to an additional CA certificate file.
    ///
    /// The certificate must be in the DER or PEM (X.509) format. Additionally, the certificate can be provided as an inline string in PEM format.
    #[serde(alias = "ca_path")]
    #[configurable(metadata(docs::examples = "/path/to/certificate_authority.crt"))]
    #[configurable(metadata(docs::human_name = "CA File Path"))]
    pub ca_file: Option<PathBuf>,

    /// Absolute path to a certificate file used to identify this server.
    ///
    /// The certificate must be in DER, PEM (X.509), or PKCS#12 format. Additionally, the certificate can be provided as
    /// an inline string in PEM format.
    ///
    /// If this is set _and_ is not a PKCS#12 archive, `key_file` must also be set.
    #[serde(alias = "crt_path")]
    #[configurable(metadata(docs::examples = "/path/to/host_certificate.crt"))]
    #[configurable(metadata(docs::human_name = "Certificate File Path"))]
    pub crt_file: Option<PathBuf>,

    /// Absolute path to a private key file used to identify this server.
    ///
    /// The key must be in DER or PEM (PKCS#8) format. Additionally, the key can be provided as an inline string in PEM format.
    #[serde(alias = "key_path")]
    #[configurable(metadata(docs::examples = "/path/to/host_certificate.key"))]
    #[configurable(metadata(docs::human_name = "Key File Path"))]
    pub key_file: Option<PathBuf>,

    /// Passphrase used to unlock the encrypted key file.
    ///
    /// This has no effect unless `key_file` is set.
    #[configurable(metadata(docs::examples = "${KEY_PASS_ENV_VAR}"))]
    #[configurable(metadata(docs::examples = "PassWord1"))]
    #[configurable(metadata(docs::human_name = "Key File Password"))]
    pub key_pass: Option<String>,

    /// Server name to use when using Server Name Indication (SNI).
    ///
    /// Only relevant for outgoing connections.
    #[serde(alias = "server_name")]
    #[configurable(metadata(docs::examples = "www.example.com"))]
    #[configurable(metadata(docs::human_name = "Server Name"))]
    pub server_name: Option<String>,

    /// Minimum TLS protocol version to negotiate.
    ///
    /// Peers that cannot negotiate at least this version are rejected during the handshake. If
    /// unset, the component's TLS library determines the minimum version.
    ///
    /// By default, components that accept connections do not offer TLS v1.3. Setting
    /// `min_version`, `max_version`, or both enables every version in the resulting range. For
    /// example, `min_version: TLSv1.2` also enables TLS v1.3.
    ///
    /// This option can only narrow the range that the host's OpenSSL configuration allows
    /// (`MinProtocol` and `MaxProtocol` in `openssl.cnf`). It never enables a version that the
    /// host disables. If no version is left in the range, Vector fails to start.
    ///
    /// The `kafka`, `nats`, `amqp`, `mqtt`, `databend`, and `greptimedb_metrics` components
    /// cannot enforce this option. They fail validation if the configured bound is narrower than
    /// what their TLS implementation already guarantees.
    #[configurable(metadata(docs::human_name = "Minimum TLS Version"))]
    pub min_version: Option<TlsVersion>,

    /// Maximum TLS protocol version to negotiate.
    ///
    /// Use this option only for peers that advertise a TLS version they cannot negotiate.
    /// If unset, the component's TLS library determines the maximum version.
    ///
    /// By default, components that accept connections do not offer TLS v1.3. Setting
    /// `min_version`, `max_version`, or both enables every version in the resulting range. For
    /// example, `min_version: TLSv1.2` also enables TLS v1.3.
    ///
    /// This option can only narrow the range that the host's OpenSSL configuration allows
    /// (`MinProtocol` and `MaxProtocol` in `openssl.cnf`). It never enables a version that the
    /// host disables. If no version is left in the range, Vector fails to start.
    ///
    /// The `kafka`, `nats`, `amqp`, `mqtt`, `databend`, and `greptimedb_metrics` components
    /// cannot enforce this option. They fail validation if the configured bound is narrower than
    /// what their TLS implementation already guarantees.
    #[configurable(metadata(docs::human_name = "Maximum TLS Version"))]
    pub max_version: Option<TlsVersion>,
}

impl TlsConfig {
    pub fn test_config() -> Self {
        Self {
            ca_file: Some(TEST_PEM_CA_PATH.into()),
            crt_file: Some(TEST_PEM_CRT_PATH.into()),
            key_file: Some(TEST_PEM_KEY_PATH.into()),
            ..Self::default()
        }
    }
}

/// Directly usable settings for TLS connectors, constructed with an explicit client or server role.
#[derive(Clone)]
pub struct TlsSettings {
    verify_certificate: bool,
    pub(super) verify_hostname: bool,
    authorities: Vec<X509>,
    include_system_roots: bool,
    pub(super) identity: Option<IdentityStore>,
    alpn_protocols: Option<Vec<u8>>,
    server_name: Option<String>,
    min_version: Option<TlsVersion>,
    max_version: Option<TlsVersion>,
    pub(super) client_cert_verifier: Option<Arc<dyn ClientCertVerifier>>,
}

/// Identity store in PEM format
#[derive(Clone)]
pub struct IdentityStore {
    cert: X509,
    key: PKey<Private>,
    ca: Option<Vec<X509>>,
}

impl IdentityStore {
    /// Serializes identity (leaf cert, private key, and optional intermediate chain)
    /// into a DER-encoded PKCS#12 archive in memory.
    pub fn to_pkcs12(
        &self,
        password: &str,
    ) -> std::result::Result<Vec<u8>, openssl::error::ErrorStack> {
        let mut builder = Pkcs12::builder();
        builder.cert(&self.cert);
        builder.pkey(&self.key);

        if let Some(ca_chain) = &self.ca {
            let mut stack = Stack::new()?;
            for ca in ca_chain {
                stack.push(ca.clone())?;
            }
            builder.ca(stack);
        }

        let p12 = builder.build2(password)?;
        let der = p12.to_der()?;
        Ok(der)
    }
}

impl TlsSettings {
    /// Construct TLS settings for a client.
    ///
    /// With no options, certificate and hostname verification are enabled using system roots.
    pub fn from_options(options: Option<&TlsConfig>) -> Result<Self> {
        Self::from_options_base(options, false)
    }

    /// Trust system roots in addition to configured CA certificates.
    ///
    /// By default, a nonempty `ca_file` replaces system roots. Use this policy for clients
    /// whose configured CA certificates must supplement, rather than replace, system trust.
    #[must_use]
    pub fn with_system_roots(mut self) -> Self {
        self.include_system_roots = true;
        self
    }

    pub(super) fn from_options_base(options: Option<&TlsConfig>, for_server: bool) -> Result<Self> {
        let default = TlsConfig::default();
        let options = options.unwrap_or(&default);

        if !for_server {
            if options.verify_certificate == Some(false) {
                warn!(
                    "The `verify_certificate` option is DISABLED, this may lead to security vulnerabilities."
                );
            }
            if options.verify_hostname == Some(false) {
                warn!(
                    "The `verify_hostname` option is DISABLED, this may lead to security vulnerabilities."
                );
            }
        }

        if let (Some(min), Some(max)) = (options.min_version, options.max_version)
            && min > max
        {
            return Err(TlsError::InvalidTlsVersionRange { min, max });
        }

        let settings = Self {
            verify_certificate: options.verify_certificate.unwrap_or(!for_server),
            verify_hostname: options.verify_hostname.unwrap_or(!for_server),
            authorities: options.load_authorities()?,
            include_system_roots: false,
            identity: options.load_identity()?,
            alpn_protocols: options.parse_alpn_protocols()?,
            server_name: options.server_name.clone(),
            min_version: options.min_version,
            max_version: options.max_version,
            client_cert_verifier: None,
        };

        // Fail at construction, not on the first connection attempt, if the window is empty.
        if settings.min_version.is_some() || settings.max_version.is_some() {
            settings.apply_protocol_versions(&mut host_context()?, for_server)?;
        }

        Ok(settings)
    }

    /// Authorize TLS clients with `verifier`, on top of chain validation. Server only.
    ///
    /// Requires a client certificate regardless of `verify_certificate`, disables session
    /// resumption, and requires a CA file without system roots.
    ///
    /// [`TlsAcceptorReloader::reload`](super::TlsAcceptorReloader::reload) keeps the current
    /// verifier when the new settings have none.
    #[must_use]
    pub fn with_client_cert_verifier(mut self, verifier: Arc<dyn ClientCertVerifier>) -> Self {
        self.client_cert_verifier = Some(verifier);
        self
    }

    /// The configured SNI server name override, if any.
    pub fn server_name(&self) -> Option<&str> {
        self.server_name.as_deref()
    }

    /// Whether certificate hostname verification is enabled.
    pub fn verify_hostname(&self) -> bool {
        self.verify_hostname
    }

    /// Returns the identity as PEM encoded byte arrays
    ///
    /// # Panics
    ///
    /// Panics if the identity is missing, invalid, or the authorities to chain are invalid.
    pub fn identity_pem(&self) -> Option<(Vec<u8>, Vec<u8>)> {
        self.identity.as_ref().map(|identity| {
            // we have verified correct formatting at ingest time
            let mut cert = identity.cert.to_pem().expect("Invalid stored identity");
            let key = identity
                .key
                .private_key_to_pem_pkcs8()
                .expect("Invalid stored identity");
            if let Some(chain) = identity.ca.as_ref() {
                for authority in chain {
                    cert.extend(
                        authority
                            .to_pem()
                            .expect("Invalid stored identity chain certificate"),
                    );
                }
            }
            (cert, key)
        })
    }

    /// Returns the authorities as PEM data
    ///
    /// # Panics
    ///
    /// Panics if the authority is invalid.
    pub fn authorities_pem(&self) -> impl Iterator<Item = Vec<u8>> + '_ {
        self.authorities.iter().map(|authority| {
            authority
                .to_pem()
                .expect("Invalid stored authority certificate")
        })
    }

    pub(super) fn apply_context(&self, context: &mut SslContextBuilder) -> Result<()> {
        self.apply_context_base(context, false)
    }

    /// Constrains `context` to the configured window, only ever narrowing the host's own bounds.
    fn apply_protocol_versions(
        &self,
        context: &mut SslContextBuilder,
        for_server: bool,
    ) -> Result<()> {
        if self.min_version.is_none() && self.max_version.is_none() {
            return Ok(());
        }

        // Setting a bound replaces the host's `MinProtocol`/`MaxProtocol`, so only ever tighten it.
        if let Some(min) = self.min_version
            && context
                .min_proto_version()
                .is_none_or(|host| TlsVersion::from_ssl_version(host).is_none_or(|host| min > host))
        {
            context
                .set_min_proto_version(Some(min.as_ssl_version()))
                .context(SetTlsVersionSnafu)?;
        }
        if let Some(max) = self.max_version
            && context.max_proto_version().is_none_or(|host| {
                TlsVersion::from_ssl_version(host).is_some_and(|host| max < host)
            })
        {
            context
                .set_max_proto_version(Some(max.as_ssl_version()))
                .context(SetTlsVersionSnafu)?;
        }

        // Acceptors get this veto from `mozilla_intermediate`; on connectors it is host policy.
        if for_server
            && self.max_version.is_none_or(|max| max == TlsVersion::Tls13)
            && !host_disables_tls13()?
        {
            context.clear_options(SslOptions::NO_TLSV1_3);
        }

        // OpenSSL accepts a context with no usable version and only fails at handshake time.
        if negotiable_range(context, host_security_level()?).is_none() {
            return Err(TlsError::EmptyTlsVersionWindow);
        }

        Ok(())
    }

    /// Sets how `context` verifies peer certificates, including the client verifier on servers.
    fn apply_peer_verification(
        &self,
        context: &mut SslContextBuilder,
        for_server: bool,
    ) -> Result<()> {
        match &self.client_cert_verifier {
            Some(verifier) if for_server => {
                // Without a CA, client chains would be checked against the system roots, which
                // accept any publicly issued certificate, or against an empty store, which rejects
                // every client.
                if self.authorities.is_empty() {
                    return Err(TlsError::ClientCertVerifierWithoutCa);
                }
                if self.include_system_roots {
                    return Err(TlsError::ClientCertVerifierWithSystemRoots);
                }
                let verifier = Arc::clone(verifier);
                context.set_verify_callback(
                    SslVerifyMode::PEER | SslVerifyMode::FAIL_IF_NO_PEER_CERT,
                    move |preverified, store_context| {
                        verify_client_cert(verifier.as_ref(), preverified, store_context)
                    },
                );
                // A resumed session skips certificate verification, so the verifier would not run.
                context.set_session_cache_mode(SslSessionCacheMode::OFF);
                context.set_options(SslOptions::NO_TICKET);
                // Only matters if the acceptor ever enables TLS 1.3.
                context.set_num_tickets(0).context(SslBuildSnafu)?;
            }
            _ => context.set_verify(if self.verify_certificate {
                SslVerifyMode::PEER | SslVerifyMode::FAIL_IF_NO_PEER_CERT
            } else {
                SslVerifyMode::NONE
            }),
        }
        if for_server {
            // When it requests client certificates, OpenSSL fails the handshake of any client
            // resuming a session unless a session id context is set. Each context has its own
            // session cache and ticket keys, so a constant is enough.
            context
                .set_session_id_context(b"vector")
                .context(SetSessionIdContextSnafu)?;
        }
        Ok(())
    }

    pub(super) fn apply_context_base(
        &self,
        context: &mut SslContextBuilder,
        for_server: bool,
    ) -> Result<()> {
        self.apply_protocol_versions(context, for_server)?;
        self.apply_peer_verification(context, for_server)?;
        if let Some(identity) = &self.identity {
            context
                .set_certificate(&identity.cert)
                .context(SetCertificateSnafu)?;
            context
                .set_private_key(&identity.key)
                .context(SetPrivateKeySnafu)?;

            if let Some(chain) = &identity.ca {
                for cert in chain {
                    context
                        .add_extra_chain_cert(cert.clone())
                        .context(AddExtraChainCertSnafu)?;
                }
            }
        }
        let system_store = if self.authorities.is_empty() || self.include_system_roots {
            debug!("Fetching system root certs.");

            cfg_if! {
                if #[cfg(windows)] {
                    Some(load_windows_certs().unwrap())
                } else if #[cfg(target_os = "macos")] {
                    cfg_if! { // Panic in release builds, warn in debug builds.
                        if #[cfg(debug_assertions)] {
                            load_mac_certs()
                                .inspect_err(|error| warn!("Failed to load macOS certs: {error}"))
                                .ok()
                        } else {
                            Some(load_mac_certs().unwrap())
                        }
                    }
                } else {
                    // Without configured CAs, retain the connector's default verification paths.
                    if self.authorities.is_empty() {
                        None
                    } else {
                        let mut store = X509StoreBuilder::new().context(NewStoreBuilderSnafu)?;
                        store.set_default_paths().context(SetVerifyCertSnafu)?;
                        Some(store)
                    }
                }
            }
        } else {
            None
        };

        if system_store.is_some() || !self.authorities.is_empty() {
            let mut store = match system_store {
                Some(store) => store,
                None => X509StoreBuilder::new().context(NewStoreBuilderSnafu)?,
            };
            for authority in &self.authorities {
                store
                    .add_cert(authority.clone())
                    .context(AddCertToStoreSnafu)?;
            }
            context
                .set_verify_cert_store(store.build())
                .context(SetVerifyCertSnafu)?;
        }

        if let Some(alpn) = &self.alpn_protocols {
            if for_server {
                // The server ALPN select callback requires a `'static` protocol list (see
                // https://github.com/sfackler/rust-openssl/pull/2360). Intern it so the intentional
                // leak happens at most once per distinct list, rather than leaking a fresh copy
                // every time the context is (re)built.
                let server_proto_ref = intern_alpn_protocols(alpn);
                context.set_alpn_select_callback(move |_, client_proto| {
                    select_next_proto(server_proto_ref, client_proto).ok_or(AlpnError::NOACK)
                });
            } else {
                context
                    .set_alpn_protos(alpn.as_slice())
                    .context(SetAlpnProtocolsSnafu)?;
            }
        }

        Ok(())
    }

    /// Apply per-connection TLS settings.
    ///
    /// `skip_server_name` must be set when the connection targets a forward proxy rather than the
    /// upstream destination. The `server_name` override applies only to the destination; applying it
    /// to the proxy's own TLS connection would verify the proxy certificate against the upstream
    /// name and fail.
    pub fn apply_connect_configuration(
        &self,
        connection: &mut ConnectConfiguration,
        skip_server_name: bool,
    ) -> std::result::Result<(), openssl::error::ErrorStack> {
        if let Some(server_name) = self.server_name.as_deref().filter(|_| !skip_server_name) {
            // Use the configured server name for both SNI and certificate hostname
            // verification. `ConnectConfiguration::into_ssl` (called by the connector
            // after this callback) would otherwise apply the URL host to SNI and the
            // verify parameter, overriding the configured server name and causing a
            // hostname mismatch. Disabling both here prevents that override.
            connection.set_use_server_name_indication(false);
            connection.set_verify_hostname(false);

            let server_ip = server_name.parse::<std::net::IpAddr>();

            // SNI must be a hostname, not an IP literal.
            if server_ip.is_err() {
                connection.set_hostname(server_name)?;
            }

            if self.verify_hostname {
                // Mirror `ConnectConfiguration::into_ssl`'s `setup_verify_hostname` so that
                // verification against `server_name` behaves exactly as it would against the
                // URL host, just with our name instead:
                // https://github.com/rust-openssl/rust-openssl/blob/db9c9e2f5db2ad7b45fd894e8d297ee15bfd0c7c/openssl/src/ssl/connector.rs#L380-L389
                let param = connection.param_mut();
                // Disallow partial-wildcard matches such as `w*.example.com` matching
                // `www.example.com`, so a wildcard label must be the entire leftmost label
                // (`*.example.com`).
                param.set_hostflags(X509CheckFlags::NO_PARTIAL_WILDCARDS);
                match server_ip {
                    Ok(ip) => param.set_ip(ip)?,
                    Err(_) => param.set_host(server_name)?,
                }
            }
        } else {
            connection.set_verify_hostname(self.verify_hostname);
        }
        Ok(())
    }
}

fn host_context() -> Result<SslContextBuilder> {
    SslContextBuilder::new(SslMethod::tls()).context(CreateAcceptorSnafu)
}

/// Whether the host's OpenSSL configuration disables TLS v1.3 for newly created contexts.
fn host_disables_tls13() -> Result<bool> {
    Ok(host_context()?.options().contains(SslOptions::NO_TLSV1_3))
}

/// The host's OpenSSL security level; the builder has no getter and Vector never sets one.
fn host_security_level() -> Result<u32> {
    Ok(host_context()?.build().security_level())
}

/// The OpenSSL security level that applying `ciphers` to a fresh host context ends up at.
pub fn cipher_list_security_level(ciphers: &str) -> Result<u32> {
    let mut context = host_context()?;
    context
        .set_cipher_list(ciphers)
        .context(InvalidCipherListSnafu)?;
    Ok(context.build().security_level())
}

/// The lowest and highest TLS versions `context` can still negotiate, or `None` if none is left.
fn negotiable_range(
    context: &mut SslContextBuilder,
    security_level: u32,
) -> Option<(TlsVersion, TlsVersion)> {
    let min = context
        .min_proto_version()
        .and_then(TlsVersion::from_ssl_version)
        .unwrap_or(TlsVersion::Tls10);
    let max = match context.max_proto_version() {
        None => TlsVersion::Tls13,
        // The only maximum `TlsVersion` cannot model is SSLv3, below every TLS version.
        Some(max) => TlsVersion::from_ssl_version(max)?,
    };
    // Security levels above 0 refuse TLS v1.0/v1.1.
    let floor = if security_level > 0 {
        TlsVersion::Tls12
    } else {
        TlsVersion::Tls10
    };
    let options = context.options();
    let mut usable = TlsVersion::ALL.into_iter().filter(|&version| {
        version >= min.max(floor) && version <= max && !options.contains(version.disable_option())
    });
    usable
        .next()
        .map(|lowest| (lowest, usable.next_back().unwrap_or(lowest)))
}

/// The versions a fresh client context, like librdkafka's, may negotiate under the host's policy,
/// at `security_level` when given and at the host's own level otherwise.
pub fn host_protocol_version_range(
    security_level: Option<u32>,
) -> Result<(TlsVersion, TlsVersion)> {
    let security_level = security_level.map_or_else(host_security_level, Ok)?;
    negotiable_range(&mut host_context()?, security_level).ok_or(TlsError::EmptyTlsVersionWindow)
}

/// Return a `'static` copy of a server ALPN protocol list, leaking each distinct list at most once.
///
/// `SslContextBuilder::set_alpn_select_callback` requires the protocol list to outlive the context
/// with a `'static` lifetime, so the bytes must be leaked. Interning by content means rebuilding an
/// acceptor with the same ALPN configuration (e.g. on every certificate reload) reuses the existing
/// allocation instead of leaking a fresh copy each time, keeping the leak bounded and one-time.
fn intern_alpn_protocols(protocols: &[u8]) -> &'static [u8] {
    static INTERNED: LazyLock<Mutex<HashMap<Vec<u8>, &'static [u8]>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    let mut interned = INTERNED.lock().expect("mutex poisoned");

    if let Some(existing) = interned.get(protocols).copied() {
        return existing;
    }
    let leaked: &'static [u8] = Box::leak(protocols.to_vec().into_boxed_slice());
    interned.insert(protocols.to_vec(), leaked);
    leaked
}

impl TlsConfig {
    pub fn load_authorities(&self) -> Result<Vec<X509>> {
        match &self.ca_file {
            None => Ok(vec![]),
            Some(filename) => {
                let (data, filename) = open_read(filename, "certificate")?;
                der_or_pem(
                    data,
                    |der| X509::from_der(&der).map(|x509| vec![x509]),
                    |pem| {
                        pem.match_indices(PEM_START_MARKER)
                            .map(|(start, _)| X509::from_pem(&pem.as_bytes()[start..]))
                            .collect()
                    },
                )
                .with_context(|_| X509ParseSnafu { filename })
            }
        }
    }

    pub fn load_identity(&self) -> Result<Option<IdentityStore>> {
        match (&self.crt_file, &self.key_file) {
            (None, Some(_)) => Err(TlsError::MissingCrtKeyFile),
            (None, None) => Ok(None),
            (Some(filename), _) => {
                let (data, filename) = open_read(filename, "certificate")?;
                der_or_pem(
                    data,
                    |der| match X509::from_der(&der) {
                        Ok(cert) => {
                            let key_file = self.key_file.as_ref().ok_or(TlsError::MissingKey)?;
                            let key = load_key(key_file.as_path(), self.key_pass.as_ref())?;
                            Ok(Some(IdentityStore {
                                cert,
                                key,
                                ca: None,
                            }))
                        }
                        Err(_) => self.parse_pkcs12_identity(&der),
                    },
                    |pem| self.parse_pem_identity(&pem, &filename),
                )
            }
        }
    }

    /// The input must be in ALPN "wire format".
    ///
    /// It consists of a sequence of supported protocol names prefixed by their byte length.
    fn parse_alpn_protocols(&self) -> Result<Option<Vec<u8>>> {
        match &self.alpn_protocols {
            None => Ok(None),
            Some(protocols) => {
                let mut data: Vec<u8> = Vec::new();
                for str in protocols {
                    data.push(str.len().try_into().context(EncodeAlpnProtocolsSnafu)?);
                    data.append(&mut str.clone().into_bytes());
                }
                Ok(Some(data))
            }
        }
    }

    /// Parse identity from a PEM encoded certificate + key pair of files
    fn parse_pem_identity(&self, pem: &str, crt_file: &Path) -> Result<Option<IdentityStore>> {
        match &self.key_file {
            None => Err(TlsError::MissingKey),
            Some(key_file) => {
                let mut crt_stack = X509::stack_from_pem(pem.as_bytes())
                    .with_context(|_| X509ParseSnafu { filename: crt_file })?
                    .into_iter();

                let cert = crt_stack.next().ok_or(TlsError::MissingCertificate)?;
                let key = load_key(key_file.as_path(), self.key_pass.as_ref())?;

                let mut ca_stack = Stack::new().context(NewCaStackSnafu)?;
                for intermediate in crt_stack {
                    ca_stack.push(intermediate).context(CaStackPushSnafu)?;
                }
                let ca: Vec<X509> = ca_stack
                    .iter()
                    .map(std::borrow::ToOwned::to_owned)
                    .collect();
                Ok(Some(IdentityStore {
                    cert,
                    key,
                    ca: Some(ca),
                }))
            }
        }
    }

    /// Parse identity from a DER encoded PKCS#12 archive
    fn parse_pkcs12_identity(&self, der: &[u8]) -> Result<Option<IdentityStore>> {
        let pkcs12 = Pkcs12::from_der(der).context(ParsePkcs12Snafu)?;
        // Verify password
        let key_pass = self.key_pass.as_deref().unwrap_or("");
        let parsed = pkcs12.parse2(key_pass).context(ParsePkcs12Snafu)?;
        // extract cert, key and ca and store as PEM sow e can return an IdentityStore
        let cert = parsed.cert.ok_or(TlsError::MissingCertificate)?;
        let key = parsed.pkey.ok_or(TlsError::MissingKey)?;
        let ca: Option<Vec<X509>> = parsed
            .ca
            .map(|stack| stack.iter().map(std::borrow::ToOwned::to_owned).collect());
        Ok(Some(IdentityStore { cert, key, ca }))
    }
}

/// === System Specific Root Cert ===
///
/// Most of this code is borrowed from https://github.com/ctz/rustls-native-certs

/// Load the system default certs from `schannel` this should be in place
/// of openssl-probe on linux.
#[cfg(windows)]
fn load_windows_certs() -> Result<X509StoreBuilder> {
    use super::SchannelSnafu;

    let mut store = X509StoreBuilder::new().context(NewStoreBuilderSnafu)?;

    let current_user_store =
        schannel::cert_store::CertStore::open_current_user("ROOT").context(SchannelSnafu)?;

    for cert in current_user_store.certs() {
        let cert = cert.to_der().to_vec();
        let cert = X509::from_der(&cert[..]).context(super::X509SystemParseSnafu)?;
        store.add_cert(cert).context(AddCertToStoreSnafu)?;
    }

    Ok(store)
}

#[cfg(target_os = "macos")]
fn load_mac_certs() -> Result<X509StoreBuilder> {
    use std::collections::HashMap;

    use security_framework::trust_settings::{Domain, TrustSettings, TrustSettingsForCertificate};

    use super::SecurityFrameworkSnafu;

    // The various domains are designed to interact like this:
    //
    // "Per-user Trust Settings override locally administered
    //  Trust Settings, which in turn override the System Trust
    //  Settings."
    //
    // So we collect the certificates in this order; as a map of
    // their DER encoding to what we'll do with them.  We don't
    // overwrite existing elements, which mean User settings
    // trump Admin trump System, as desired.

    let mut store = X509StoreBuilder::new().context(NewStoreBuilderSnafu)?;
    let mut all_certs = HashMap::new();

    for domain in &[Domain::User, Domain::Admin, Domain::System] {
        let ts = TrustSettings::new(*domain);

        for cert in ts.iter().context(SecurityFrameworkSnafu)? {
            // If there are no specific trust settings, the default
            // is to trust the certificate as a root cert.  Weird API but OK.
            // The docs say:
            //
            // "Note that an empty Trust Settings array means "always trust this cert,
            //  with a resulting kSecTrustSettingsResult of kSecTrustSettingsResultTrustRoot".
            let trusted = ts
                .tls_trust_settings_for_certificate(&cert)
                .context(SecurityFrameworkSnafu)?
                .unwrap_or(TrustSettingsForCertificate::TrustRoot);

            all_certs.entry(cert.to_der()).or_insert(trusted);
        }
    }

    for (cert, trusted) in all_certs {
        if matches!(
            trusted,
            TrustSettingsForCertificate::TrustRoot | TrustSettingsForCertificate::TrustAsRoot
        ) {
            let cert = X509::from_der(&cert[..]).context(super::X509SystemParseSnafu)?;
            store.add_cert(cert).context(AddCertToStoreSnafu)?;
        }
    }

    Ok(store)
}

impl fmt::Debug for TlsSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsSettings")
            .field("verify_certificate", &self.verify_certificate)
            .field("verify_hostname", &self.verify_hostname)
            .field(
                "has_client_cert_verifier",
                &self.client_cert_verifier.is_some(),
            )
            .finish_non_exhaustive()
    }
}

pub type MaybeTlsSettings = MaybeTls<(), TlsSettings>;

impl MaybeTlsSettings {
    pub fn enable_client() -> Result<Self> {
        let tls = TlsSettings::from_options_base(None, false)?;
        Ok(Self::Tls(tls))
    }

    pub fn tls_client(config: Option<&TlsConfig>) -> Result<Self> {
        Ok(Self::Tls(TlsSettings::from_options_base(config, false)?))
    }

    /// Generate an optional settings struct from the given optional
    /// configuration reference. If `config` is `None`, TLS is
    /// disabled. The `for_server` parameter indicates the options
    /// should be interpreted as being for a TLS server, which requires
    /// an identity certificate and changes the certificate verification
    /// default to false.
    pub fn from_config(config: Option<&TlsEnableableConfig>, for_server: bool) -> Result<Self> {
        match config {
            None => Ok(Self::Raw(())), // No config, no TLS settings
            Some(config) => {
                if config.enabled.unwrap_or(false) {
                    let tls = TlsSettings::from_options_base(Some(&config.options), for_server)?;
                    match (for_server, &tls.identity) {
                        // Servers require an identity certificate
                        (true, None) => Err(TlsError::MissingRequiredIdentity),
                        _ => Ok(Self::Tls(tls)),
                    }
                } else if config.options.min_version.is_some()
                    || config.options.max_version.is_some()
                {
                    Err(TlsError::ProtocolVersionWithoutTls)
                } else {
                    Ok(Self::Raw(())) // Explicitly disabled, still no TLS settings
                }
            }
        }
    }

    pub const fn http_protocol_name(&self) -> &'static str {
        match self {
            MaybeTls::Raw(()) => "http",
            MaybeTls::Tls(_) => "https",
        }
    }
}

impl From<TlsSettings> for MaybeTlsSettings {
    fn from(tls: TlsSettings) -> Self {
        Self::Tls(tls)
    }
}

/// Load a private key from a named file
fn load_key(filename: &Path, pass_phrase: Option<&String>) -> Result<PKey<Private>> {
    let (data, filename) = open_read(filename, "key")?;
    match pass_phrase {
        None => der_or_pem(
            data,
            |der| PKey::private_key_from_der(&der),
            |pem| PKey::private_key_from_pem(pem.as_bytes()),
        )
        .with_context(|_| PrivateKeyParseSnafu { filename }),
        Some(phrase) => der_or_pem(
            data,
            |der| PKey::private_key_from_pkcs8_passphrase(&der, phrase.as_bytes()),
            |pem| PKey::private_key_from_pem_passphrase(pem.as_bytes(), phrase.as_bytes()),
        )
        .with_context(|_| PrivateKeyParseSnafu { filename }),
    }
}

/// Parse the data one way if it looks like a DER file, and the other if
/// it looks like a PEM file. For the content to be treated as PEM, it
/// must parse as valid UTF-8 and contain a PEM start marker.
fn der_or_pem<T>(data: Vec<u8>, der_fn: impl Fn(Vec<u8>) -> T, pem_fn: impl Fn(String) -> T) -> T {
    // None of these steps cause (re)allocations,
    // just parsing and type manipulation
    match String::from_utf8(data) {
        Ok(text) => match text.find(PEM_START_MARKER) {
            Some(_) => pem_fn(text),
            None => der_fn(text.into_bytes()),
        },
        Err(err) => der_fn(err.into_bytes()),
    }
}

/// Open the named file and read its entire contents into memory. If the
/// file "name" contains a PEM start marker, it is assumed to contain
/// inline data and is used directly instead of opening a file.
fn open_read(filename: &Path, note: &'static str) -> Result<(Vec<u8>, PathBuf)> {
    if let Some(filename) = filename.to_str()
        && filename.contains(PEM_START_MARKER)
    {
        return Ok((Vec::from(filename), "inline text".into()));
    }

    let mut text = Vec::<u8>::new();

    File::open(filename)
        .with_context(|_| FileOpenFailedSnafu { note, filename })?
        .read_to_end(&mut text)
        .with_context(|_| FileReadFailedSnafu { note, filename })?;

    Ok((text, filename.into()))
}

#[cfg(test)]
mod test {
    use openssl::ssl::{SslAcceptor, SslConnector};

    use super::*;

    const TEST_PKCS12_PATH: &str = "tests/data/ca/intermediate_client/private/localhost.p12";
    const TEST_PEM_CRT_BYTES: &[u8] =
        include_bytes!("../../../../tests/data/ca/intermediate_server/certs/localhost.cert.pem");
    const TEST_PEM_KEY_BYTES: &[u8] =
        include_bytes!("../../../../tests/data/ca/intermediate_server/private/localhost.key.pem");

    #[test]
    fn parse_alpn_protocols() {
        let options = TlsConfig {
            alpn_protocols: Some(vec![String::from("h2")]),
            ..Default::default()
        };
        let settings =
            TlsSettings::from_options(Some(&options)).expect("Failed to parse alpn_protocols");
        assert_eq!(settings.alpn_protocols, Some(vec![2, 104, 50]));
    }

    #[test]
    fn from_options_pkcs12() {
        let _provider = openssl::provider::Provider::try_load(None, "legacy", true).unwrap();
        let options = TlsConfig {
            crt_file: Some(TEST_PKCS12_PATH.into()),
            key_pass: Some("NOPASS".into()),
            ..Default::default()
        };
        let settings =
            TlsSettings::from_options(Some(&options)).expect("Failed to load PKCS#12 certificate");
        assert!(settings.identity.is_some());
        assert_eq!(settings.authorities.len(), 0);
    }

    #[test]
    fn from_options_der() {
        let cert = X509::from_pem(TEST_PEM_CRT_BYTES).unwrap();
        let key = PKey::private_key_from_pem(TEST_PEM_KEY_BYTES).unwrap();
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let crt_file = dir.join("client.der");
        let key_file = dir.join("key.der");
        std::fs::write(&crt_file, cert.to_der().unwrap()).unwrap();
        let mut options = TlsConfig {
            crt_file: Some(crt_file),
            key_file: Some(key_file),
            ..Default::default()
        };
        let encrypted_key = key
            .private_key_to_pkcs8_passphrase(openssl::symm::Cipher::aes_256_cbc(), b"test password")
            .unwrap();
        for (key_bytes, key_pass) in [
            (key.private_key_to_der().unwrap(), None),
            (key.private_key_to_pem_pkcs8().unwrap(), None),
            (encrypted_key, Some("test password".to_owned())),
        ] {
            std::fs::write(options.key_file.as_ref().unwrap(), key_bytes).unwrap();
            options.key_pass = key_pass;
            let settings =
                TlsSettings::from_options(Some(&options)).expect("Failed to load DER certificate");
            let (cert_pem, key_pem) = settings.identity_pem().expect("Missing PEM identity");
            assert_eq!(
                X509::from_pem(&cert_pem).unwrap().to_der().unwrap(),
                cert.to_der().unwrap()
            );
            assert!(
                PKey::private_key_from_pem(&key_pem)
                    .unwrap()
                    .public_eq(&key)
            );
            let identity = settings.identity.unwrap();
            assert_eq!(identity.cert.to_der().unwrap(), cert.to_der().unwrap());
            assert!(identity.key.public_eq(&key));
            assert!(identity.ca.is_none());
        }
        options.key_pass = None;
        std::fs::write(options.key_file.as_ref().unwrap(), b"invalid key").unwrap();
        assert!(matches!(
            TlsSettings::from_options(Some(&options)),
            Err(TlsError::PrivateKeyParseError { .. })
        ));
        std::fs::remove_file(options.crt_file.as_ref().unwrap()).unwrap();
        std::fs::remove_file(options.key_file.as_ref().unwrap()).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn der_identity_requires_key() {
        let cert = X509::from_pem(TEST_PEM_CRT_BYTES).unwrap();
        // Exercise format detection with no separate key, as for a PKCS#12 archive.
        let filename = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::write(&filename, cert.to_der().unwrap()).unwrap();
        let options = TlsConfig {
            crt_file: Some(filename.clone()),
            ..Default::default()
        };
        let result = TlsSettings::from_options(Some(&options));
        std::fs::remove_file(filename).unwrap();
        assert!(matches!(result, Err(TlsError::MissingKey)));
    }

    #[test]
    fn from_options_pem() {
        let options = TlsConfig {
            crt_file: Some(TEST_PEM_CRT_PATH.into()),
            key_file: Some(TEST_PEM_KEY_PATH.into()),
            ..Default::default()
        };
        let settings =
            TlsSettings::from_options(Some(&options)).expect("Failed to load PEM certificate");
        assert!(settings.identity.is_some());
        assert_eq!(settings.authorities.len(), 0);
    }

    #[test]
    fn from_options_inline_pem() {
        let crt = String::from_utf8(TEST_PEM_CRT_BYTES.to_vec()).unwrap();
        let key = String::from_utf8(TEST_PEM_KEY_BYTES.to_vec()).unwrap();
        let options = TlsConfig {
            crt_file: Some(crt.into()),
            key_file: Some(key.into()),
            ..Default::default()
        };
        let settings =
            TlsSettings::from_options(Some(&options)).expect("Failed to load PEM certificate");
        assert!(settings.identity.is_some());
        assert_eq!(settings.authorities.len(), 0);
    }

    #[test]
    fn from_options_ca() {
        let options = TlsConfig {
            ca_file: Some(TEST_PEM_CA_PATH.into()),
            ..Default::default()
        };
        let settings = TlsSettings::from_options(Some(&options))
            .expect("Failed to load authority certificate");
        assert!(settings.identity.is_none());
        assert_eq!(settings.authorities.len(), 1);
    }

    #[tokio::test]
    async fn system_roots_preserve_custom_ca_verification() {
        use std::time::Duration;

        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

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
        let mut listener = server.bind(&"127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();

        for trust_private_ca in [true, false] {
            let options = TlsConfig {
                ca_file: trust_private_ca.then(|| TEST_PEM_CA_PATH.into()),
                ..Default::default()
            };
            let client: MaybeTlsSettings = TlsSettings::from_options(Some(&options))
                .unwrap()
                .with_system_roots()
                .into();

            let receive = async {
                let connection = client.connect("localhost", &addr).await;
                if trust_private_ca {
                    let mut connection = connection.unwrap();
                    let mut payload = [0; 7];
                    connection.read_exact(&mut payload).await.unwrap();
                    assert_eq!(&payload, b"trusted");
                } else {
                    assert!(matches!(connection, Err(TlsError::Handshake { .. })));
                }
            };
            let serve = async {
                let mut connection = listener.accept().await.unwrap();
                let handshake = connection.handshake().await;
                if trust_private_ca {
                    handshake.unwrap();
                    connection.write_all(b"trusted").await.unwrap();
                } else {
                    assert!(handshake.is_err());
                }
            };
            tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(receive, serve);
            })
            .await
            .unwrap();
        }
    }

    #[test]
    fn from_options_inline_ca() {
        let ca = String::from_utf8(
            include_bytes!("../../../../tests/data/ca/certs/ca.cert.pem").to_vec(),
        )
        .unwrap();
        let options = TlsConfig {
            ca_file: Some(ca.into()),
            ..Default::default()
        };
        let settings = TlsSettings::from_options(Some(&options))
            .expect("Failed to load authority certificate");
        assert!(settings.identity.is_none());
        assert_eq!(settings.authorities.len(), 1);
    }

    #[test]
    fn from_options_intermediate_ca() {
        let options = TlsConfig {
            ca_file: Some("tests/data/ca/intermediate_server/certs/ca-chain.cert.pem".into()),
            ..Default::default()
        };
        let settings = TlsSettings::from_options(Some(&options))
            .expect("Failed to load authority certificate");
        assert!(settings.identity.is_none());
        assert_eq!(settings.authorities.len(), 2);
    }

    #[test]
    fn from_options_multi_ca() {
        let options = TlsConfig {
            ca_file: Some("tests/data/Multi_CA.crt".into()),
            ..Default::default()
        };
        let settings = TlsSettings::from_options(Some(&options))
            .expect("Failed to load authority certificate");
        assert!(settings.identity.is_none());
        assert_eq!(settings.authorities.len(), 2);
    }

    #[test]
    fn from_options_none() {
        let settings = TlsSettings::from_options(None).expect("Failed to generate null settings");
        assert!(settings.identity.is_none());
        assert_eq!(settings.authorities.len(), 0);
    }

    #[test]
    fn from_options_bad_certificate() {
        let options = TlsConfig {
            key_file: Some(TEST_PEM_KEY_PATH.into()),
            ..Default::default()
        };
        let error = TlsSettings::from_options(Some(&options))
            .expect_err("from_options failed to check certificate");
        assert!(matches!(error, TlsError::MissingCrtKeyFile));

        let options = TlsConfig {
            crt_file: Some(TEST_PEM_CRT_PATH.into()),
            ..Default::default()
        };
        let _error = TlsSettings::from_options(Some(&options))
            .expect_err("from_options failed to check certificate");
        // Actual error is an ASN parse, doesn't really matter
    }

    // End-to-end regression test for the OpenSSL hostname-mismatch bug: the server presents a
    // certificate for `localhost` (CN=localhost, no SAN) while the client connects by IP, so the
    // connection URL host (`127.0.0.1`) does not match the certificate. Verification must instead
    // use the configured `server_name`.
    #[tokio::test]
    async fn server_name_is_used_for_hostname_verification() {
        use std::{net::SocketAddr, pin::Pin};

        // Connects to `addr` by IP, driving `into_ssl` with `url_host` exactly as
        // `hyper-openssl` does (it passes the connection URL host).
        async fn connect(
            server_name: Option<&str>,
            skip_server_name: bool,
            url_host: &str,
            addr: SocketAddr,
        ) -> std::result::Result<(), String> {
            let settings = TlsSettings::from_options(Some(&TlsConfig {
                ca_file: Some("tests/data/ca/intermediate_server/certs/ca-chain.cert.pem".into()),
                server_name: server_name.map(Into::into),
                ..Default::default()
            }))
            .unwrap();

            let tcp = tokio::net::TcpStream::connect(addr)
                .await
                .map_err(|e| e.to_string())?;
            let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
            settings
                .apply_context(&mut builder)
                .map_err(|e| e.to_string())?;
            let mut config = builder.build().configure().unwrap();
            settings
                .apply_connect_configuration(&mut config, skip_server_name)
                .map_err(|e| e.to_string())?;
            let ssl = config.into_ssl(url_host).map_err(|e| e.to_string())?;
            let mut stream = tokio_openssl::SslStream::new(ssl, tcp).unwrap();
            Pin::new(&mut stream)
                .connect()
                .await
                .map_err(|e| e.to_string())
        }

        let server_settings = MaybeTlsSettings::from_config(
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
        let reloader = server_settings
            .reloadable_acceptor()
            .unwrap()
            .expect("tls enabled, so an acceptor should exist");
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let mut listener = server_settings
            .bind_reloadable(&addr, Some(reloader))
            .await
            .unwrap();
        let local_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok(mut stream) = listener.accept().await {
                stream.handshake().await.ok();
            }
        });

        // With `server_name` set to the certificate's name, verification uses it and succeeds even
        // though the connection host is the IP. This passes only because `server_name` is applied
        // to hostname verification (the bug this fixes).
        connect(Some("localhost"), false, "127.0.0.1", local_addr)
            .await
            .expect("handshake should succeed when server_name matches the certificate");

        // Control: without `server_name`, verification falls back to the connection host (the IP),
        // which the certificate does not cover, so it fails. This proves verification is active.
        let error = connect(None, false, "127.0.0.1", local_addr)
            .await
            .expect_err("handshake should fail when verifying against the IP");
        assert!(
            error.contains("certificate verify failed"),
            "expected a certificate verification failure, got: {error}"
        );

        // With `skip_server_name` (as when dialing a proxy), the `server_name` override is ignored
        // and verification falls back to the connection host (the IP), which fails. This is what
        // keeps an HTTPS proxy's own certificate verified against the proxy host.
        let error = connect(Some("localhost"), true, "127.0.0.1", local_addr)
            .await
            .expect_err("handshake should fail when the server_name override is skipped");
        assert!(
            error.contains("certificate verify failed"),
            "expected a certificate verification failure, got: {error}"
        );

        server.abort();
    }

    #[test]
    fn tls_version_range_must_not_be_inverted() {
        let options = TlsConfig {
            min_version: Some(TlsVersion::Tls13),
            max_version: Some(TlsVersion::Tls12),
            ..Default::default()
        };
        let error = TlsSettings::from_options(Some(&options))
            .expect_err("an inverted version range should be rejected");
        assert!(
            matches!(
                error,
                TlsError::InvalidTlsVersionRange {
                    min: TlsVersion::Tls13,
                    max: TlsVersion::Tls12
                }
            ),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn tls_versions_deserialize_from_their_config_names() {
        for (name, expected) in [
            ("TLSv1", TlsVersion::Tls10),
            ("TLSv1.1", TlsVersion::Tls11),
            ("TLSv1.2", TlsVersion::Tls12),
            ("TLSv1.3", TlsVersion::Tls13),
        ] {
            let parsed: TlsVersion = serde_json::from_str(&format!("\"{name}\"")).unwrap();
            assert_eq!(parsed, expected);
            assert_eq!(parsed.to_string(), name);
        }
    }

    #[test]
    fn unset_tls_versions_leave_the_context_untouched() {
        let settings = TlsSettings::from_options(None).unwrap();
        let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
        let before = builder.options();

        settings.apply_context(&mut builder).unwrap();

        assert_eq!(builder.min_proto_version(), None);
        assert_eq!(builder.max_proto_version(), None);
        assert_eq!(builder.options(), before);
    }

    #[test]
    fn configured_tls_versions_bound_the_context() {
        let settings = TlsSettings::from_options(Some(&TlsConfig {
            min_version: Some(TlsVersion::Tls12),
            max_version: Some(TlsVersion::Tls12),
            ..Default::default()
        }))
        .unwrap();
        let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();

        settings.apply_context(&mut builder).unwrap();

        assert_eq!(builder.min_proto_version(), Some(SslVersion::TLS1_2));
        assert_eq!(builder.max_proto_version(), Some(SslVersion::TLS1_2));
    }

    // `set_*_proto_version(None)` would clear a host's `openssl.cnf` bound on the unset side.
    #[test]
    fn configuring_one_bound_keeps_the_hosts_other_bound() {
        let settings = TlsSettings::from_options(Some(&TlsConfig {
            max_version: Some(TlsVersion::Tls13),
            ..Default::default()
        }))
        .unwrap();

        let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
        builder
            .set_min_proto_version(Some(SslVersion::TLS1_2))
            .unwrap();

        settings.apply_context(&mut builder).unwrap();

        assert_eq!(
            builder.min_proto_version(),
            Some(SslVersion::TLS1_2),
            "an unconfigured minimum must not clear a bound already in force"
        );
        assert_eq!(builder.max_proto_version(), Some(SslVersion::TLS1_3));

        let settings = TlsSettings::from_options(Some(&TlsConfig {
            min_version: Some(TlsVersion::Tls12),
            ..Default::default()
        }))
        .unwrap();

        let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
        builder
            .set_max_proto_version(Some(SslVersion::TLS1_2))
            .unwrap();

        settings.apply_context(&mut builder).unwrap();

        assert_eq!(builder.min_proto_version(), Some(SslVersion::TLS1_2));
        assert_eq!(
            builder.max_proto_version(),
            Some(SslVersion::TLS1_2),
            "an unconfigured maximum must not clear a bound already in force"
        );
    }

    // A connector keeps a host's `NO_TLSV1_3`, so a TLS v1.3 minimum leaves nothing usable.
    #[test]
    fn disabled_protocols_count_against_the_window() {
        let settings = TlsSettings::from_options(Some(&TlsConfig {
            min_version: Some(TlsVersion::Tls13),
            ..Default::default()
        }))
        .unwrap();

        let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
        builder.set_options(SslOptions::NO_TLSV1_3);

        let error = settings
            .apply_context(&mut builder)
            .expect_err("a disabled TLS v1.3 leaves a TLS v1.3 minimum with nothing to negotiate");
        assert!(
            matches!(error, TlsError::EmptyTlsVersionWindow),
            "unexpected error: {error}"
        );
    }

    // Both OpenSSL setters accept an empty window, so Vector must reject it itself.
    #[test]
    fn empty_effective_version_window_is_rejected() {
        let settings = TlsSettings::from_options(Some(&TlsConfig {
            max_version: Some(TlsVersion::Tls12),
            ..Default::default()
        }))
        .unwrap();

        let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
        // Stands in for a host policy of `MinProtocol = TLSv1.3`.
        builder
            .set_min_proto_version(Some(SslVersion::TLS1_3))
            .unwrap();

        let error = settings
            .apply_context(&mut builder)
            .expect_err("a minimum above the maximum must be rejected");
        assert!(
            matches!(error, TlsError::EmptyTlsVersionWindow),
            "unexpected error: {error}"
        );
    }

    // The bundled OpenSSL defaults to security level 2, which refuses TLS v1.0 and v1.1.
    #[test]
    fn security_level_counts_against_the_window() {
        let error = TlsSettings::from_options(Some(&TlsConfig {
            max_version: Some(TlsVersion::Tls11),
            ..Default::default()
        }))
        .expect_err("TLS v1.0 and v1.1 are unusable at the default security level");
        assert!(
            matches!(error, TlsError::EmptyTlsVersionWindow),
            "unexpected error: {error}"
        );
    }

    // A lowered security level lifts only its own floor, never a protocol bound already in force.
    #[test]
    fn security_level_zero_keeps_an_existing_minimum() {
        let mut builder = SslContextBuilder::new(SslMethod::tls()).unwrap();
        assert_eq!(
            negotiable_range(&mut builder, 0),
            Some((TlsVersion::Tls10, TlsVersion::Tls13))
        );
        builder
            .set_min_proto_version(Some(SslVersion::TLS1_2))
            .unwrap();
        assert_eq!(
            negotiable_range(&mut builder, 0),
            Some((TlsVersion::Tls12, TlsVersion::Tls13))
        );
    }

    // A window that excludes TLS v1.3 must leave the acceptor profile's `NO_TLSV1_3` in place.
    #[test]
    fn window_excluding_tls13_leaves_the_no_tls13_option_set() {
        let settings = TlsSettings::from_options_base(
            Some(&TlsConfig {
                crt_file: Some(TEST_PEM_CRT_PATH.into()),
                key_file: Some(TEST_PEM_KEY_PATH.into()),
                max_version: Some(TlsVersion::Tls12),
                ..Default::default()
            }),
            true,
        )
        .unwrap();

        let mut acceptor = SslAcceptor::mozilla_intermediate(SslMethod::tls()).unwrap();
        settings.apply_context_base(&mut acceptor, true).unwrap();

        assert!(acceptor.options().contains(SslOptions::NO_TLSV1_3));
        assert_eq!(acceptor.max_proto_version(), Some(SslVersion::TLS1_2));
    }

    // `SslAcceptor::mozilla_intermediate` sets `NO_TLSV1_3`, which outranks min/max in OpenSSL.
    #[test]
    fn acceptor_tls_version_window_clears_the_no_tls13_option() {
        let settings = TlsSettings::from_options_base(
            Some(&TlsConfig {
                crt_file: Some(TEST_PEM_CRT_PATH.into()),
                key_file: Some(TEST_PEM_KEY_PATH.into()),
                min_version: Some(TlsVersion::Tls12),
                ..Default::default()
            }),
            true,
        )
        .unwrap();

        // Mirrors `TlsSettings::acceptor`, which starts from Mozilla's v4 intermediate profile.
        let mut acceptor = SslAcceptor::mozilla_intermediate(SslMethod::tls()).unwrap();
        assert!(
            acceptor.options().contains(SslOptions::NO_TLSV1_3),
            "precondition: the profile this test guards against disables TLS v1.3"
        );

        settings.apply_context_base(&mut acceptor, true).unwrap();

        assert_eq!(acceptor.min_proto_version(), Some(SslVersion::TLS1_2));
        assert!(
            !acceptor.options().contains(SslOptions::NO_TLSV1_3),
            "TLS v1.3 must be available once a version window is configured"
        );
    }

    // A server pinned to TLS v1.2 must accept a TLS v1.2 client and reject a TLS v1.3-only one.
    #[tokio::test]
    async fn min_version_is_enforced_during_the_handshake() {
        use std::{net::SocketAddr, pin::Pin};

        async fn connect(
            client: &TlsConfig,
            addr: SocketAddr,
        ) -> std::result::Result<String, String> {
            let settings = TlsSettings::from_options(Some(client)).map_err(|e| e.to_string())?;
            let tcp = tokio::net::TcpStream::connect(addr)
                .await
                .map_err(|e| e.to_string())?;
            let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
            settings
                .apply_context(&mut builder)
                .map_err(|e| e.to_string())?;
            let ssl = builder
                .build()
                .configure()
                .unwrap()
                .into_ssl("localhost")
                .map_err(|e| e.to_string())?;
            let mut stream = tokio_openssl::SslStream::new(ssl, tcp).unwrap();
            Pin::new(&mut stream)
                .connect()
                .await
                .map_err(|e| e.to_string())?;
            Ok(stream.ssl().version_str().to_string())
        }

        let server_settings = MaybeTlsSettings::from_config(
            Some(&TlsEnableableConfig {
                enabled: Some(true),
                options: TlsConfig {
                    crt_file: Some(TEST_PEM_CRT_PATH.into()),
                    key_file: Some(TEST_PEM_KEY_PATH.into()),
                    min_version: Some(TlsVersion::Tls12),
                    max_version: Some(TlsVersion::Tls12),
                    ..Default::default()
                },
            }),
            true,
        )
        .unwrap();
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let mut listener = server_settings.bind(&addr).await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok(mut stream) = listener.accept().await {
                stream.handshake().await.ok();
            }
        });

        let client = TlsConfig {
            ca_file: Some(TEST_PEM_INTERMEDIATE_CA_PATH.into()),
            ..Default::default()
        };

        // A client that can speak TLS v1.2 negotiates exactly that, and nothing newer.
        let version = connect(&client, local_addr)
            .await
            .expect("handshake should succeed at the server's pinned version");
        assert_eq!(version, "TLSv1.2");

        // A client that will only offer TLS v1.3 has no version in common with the server.
        let error = connect(
            &TlsConfig {
                min_version: Some(TlsVersion::Tls13),
                ..client.clone()
            },
            local_addr,
        )
        .await
        .expect_err("handshake should fail when the version windows do not overlap");
        assert!(
            error.contains("protocol version") || error.contains("alert"),
            "expected a protocol version failure, got: {error}"
        );

        server.abort();
    }

    #[test]
    fn from_config_none() {
        assert!(MaybeTlsSettings::from_config(None, true).unwrap().is_raw());
        assert!(MaybeTlsSettings::from_config(None, false).unwrap().is_raw());
    }

    #[test]
    fn from_config_not_enabled() {
        assert!(settings_from_config(None, false, false, true).is_raw());
        assert!(settings_from_config(None, false, false, false).is_raw());
        assert!(settings_from_config(Some(false), false, false, true).is_raw());
        assert!(settings_from_config(Some(false), false, false, false).is_raw());
    }

    #[test]
    fn from_config_fails_without_certificate() {
        let config = make_config(Some(true), false, false);
        let error = MaybeTlsSettings::from_config(Some(&config), true)
            .expect_err("from_config failed to check for a certificate");
        assert!(matches!(error, TlsError::MissingRequiredIdentity));
    }

    #[test]
    fn from_config_with_certificate() {
        let config = settings_from_config(Some(true), true, true, true);
        assert!(config.is_tls());
    }

    #[test]
    fn from_config_requires_tls_enabled_for_version_bounds() {
        let bounded = |enabled| TlsEnableableConfig {
            enabled,
            options: TlsConfig {
                min_version: Some(TlsVersion::Tls12),
                ..Default::default()
            },
        };

        for enabled in [None, Some(false)] {
            let error = MaybeTlsSettings::from_config(Some(&bounded(enabled)), false)
                .expect_err("version bounds without `tls.enabled: true` must be rejected");
            assert!(
                matches!(error, TlsError::ProtocolVersionWithoutTls),
                "unexpected error: {error}"
            );
        }

        MaybeTlsSettings::from_config(Some(&bounded(Some(true))), false)
            .expect("version bounds with `tls.enabled: true` should be accepted");
    }

    fn settings_from_config(
        enabled: Option<bool>,
        set_crt: bool,
        set_key: bool,
        for_server: bool,
    ) -> MaybeTlsSettings {
        let config = make_config(enabled, set_crt, set_key);
        MaybeTlsSettings::from_config(Some(&config), for_server)
            .expect("Failed to generate settings from config")
    }

    #[tokio::test]
    async fn verified_client_can_resume_its_session() {
        use std::{net::SocketAddr, pin::Pin};

        use openssl::ssl::{SslConnector, SslFiletype, SslMethod, SslSession, SslVersion};
        use tokio::{io::AsyncWriteExt as _, net::TcpStream};
        use tokio_openssl::SslStream;

        async fn connect(
            connector: &SslConnector,
            addr: SocketAddr,
            session: Option<&SslSession>,
        ) -> SslStream<TcpStream> {
            let mut ssl = connector
                .configure()
                .unwrap()
                .into_ssl("localhost")
                .unwrap();
            if let Some(session) = session {
                // SAFETY: the session was issued to a connection of the same connector.
                unsafe { ssl.set_session(session).unwrap() };
            }
            let tcp = TcpStream::connect(addr).await.unwrap();
            let mut stream = SslStream::new(ssl, tcp).unwrap();
            Pin::new(&mut stream)
                .connect()
                .await
                .expect("the server accepts the client");
            // OpenSSL never resumes the session of a connection that was not shut down cleanly.
            stream.shutdown().await.ok();
            stream
        }

        let config = TlsEnableableConfig {
            enabled: Some(true),
            options: TlsConfig {
                verify_certificate: Some(true),
                ca_file: Some(TEST_PEM_CA_PATH.into()),
                crt_file: Some(TEST_PEM_CRT_PATH.into()),
                key_file: Some(TEST_PEM_KEY_PATH.into()),
                ..Default::default()
            },
        };
        let mut listener = MaybeTlsSettings::from_config(Some(&config), true)
            .unwrap()
            .bind(&"127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok(mut stream) = listener.accept().await {
                stream.handshake().await.ok();
            }
        });

        let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
        builder.set_ca_file(TEST_PEM_CA_PATH).unwrap();
        builder
            .set_certificate_chain_file(TEST_PEM_CLIENT_CRT_PATH)
            .unwrap();
        builder
            .set_private_key_file(TEST_PEM_CLIENT_KEY_PATH, SslFiletype::PEM)
            .unwrap();
        // Under TLS 1.2, the session is available as soon as the handshake completes.
        builder
            .set_max_proto_version(Some(SslVersion::TLS1_2))
            .unwrap();
        let connector = builder.build();

        let first = connect(&connector, addr, None).await;
        let session = first.ssl().session().unwrap().to_owned();
        let second = connect(&connector, addr, Some(&session)).await;
        assert!(second.ssl().session_reused());
    }

    fn make_config(enabled: Option<bool>, set_crt: bool, set_key: bool) -> TlsEnableableConfig {
        TlsEnableableConfig {
            enabled,
            options: TlsConfig {
                crt_file: set_crt.then(|| TEST_PEM_CRT_PATH.into()),
                key_file: set_key.then(|| TEST_PEM_KEY_PATH.into()),
                ..Default::default()
            },
        }
    }
}
