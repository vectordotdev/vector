//! A process-wide cipher policy for the TLS contexts Vector builds.
//!
//! `SslConnector::builder` and `SslAcceptor::mozilla_intermediate` set their own cipher lists,
//! which replace any `CipherString` set in the OpenSSL configuration file. An application that
//! embeds Vector and needs a specific TLS 1.2 cipher list or TLS 1.3 ciphersuite policy sets it
//! once, at startup, with [`set_cipher_policy`].
//!
//! The policy covers the contexts built by [`super::tls_connector_builder`] and
//! [`super::TlsSettings::acceptor`], which most clients and servers use. It doesn't reach TLS that
//! a dependency manages itself, for example the Kubernetes client (`kube`), librdkafka, or a
//! `reqwest` client with its own TLS backend. Those need their own configuration.

use std::sync::OnceLock;

use openssl::{
    error::ErrorStack,
    ssl::{SslContextBuilder, SslMethod},
};
use snafu::ResultExt;

use super::{
    CipherPolicyAlreadySetSnafu, InvalidCipherPolicySnafu, MalformedCipherPolicySnafu, Result,
};

static CIPHER_POLICY: OnceLock<CipherPolicy> = OnceLock::new();

/// The ciphers offered and accepted by the TLS contexts Vector builds. See
/// [`set_cipher_policy`] for which contexts those are.
///
/// A `None` field keeps that context's default.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CipherPolicy {
    /// The TLS 1.2 and earlier cipher list, in OpenSSL cipher list format, for example
    /// `ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-RSA-AES256-GCM-SHA384`.
    pub cipher_list: Option<String>,
    /// The TLS 1.3 ciphersuites, colon separated, for example
    /// `TLS_AES_256_GCM_SHA384:TLS_AES_128_GCM_SHA256`.
    pub ciphersuites: Option<String>,
}

impl CipherPolicy {
    /// Rejects what OpenSSL would panic on or silently accept.
    fn validate(&self) -> Result<()> {
        for (field, value) in [
            ("cipher_list", &self.cipher_list),
            ("ciphersuites", &self.ciphersuites),
        ] {
            if value.as_deref().is_some_and(|value| value.contains('\0')) {
                return MalformedCipherPolicySnafu {
                    field,
                    reason: "contains a NUL byte",
                }
                .fail();
            }
        }
        // `set_ciphersuites` also accepts the IANA name of a TLS 1.2 suite, for example
        // `TLS_ECDHE_RSA_WITH_AES_128_CBC_SHA`, and adds it to the context's TLS 1.2 ciphers, where
        // `cipher_list` no longer controls it. IANA names of TLS 1.2 and earlier suites contain
        // `_WITH_`; TLS 1.3 names don't.
        if let Some(suite) = self
            .ciphersuites
            .as_deref()
            .and_then(|suites| suites.split(':').find(|suite| suite.contains("_WITH_")))
        {
            return MalformedCipherPolicySnafu {
                field: "ciphersuites",
                reason: format!("names the TLS 1.2 suite `{suite}`; list it in `cipher_list`"),
            }
            .fail();
        }
        Ok(())
    }

    fn apply(&self, context: &mut SslContextBuilder) -> std::result::Result<(), ErrorStack> {
        if let Some(cipher_list) = &self.cipher_list {
            context.set_cipher_list(cipher_list)?;
        }
        if let Some(ciphersuites) = &self.ciphersuites {
            context.set_ciphersuites(ciphersuites)?;
        }
        Ok(())
    }
}

/// Sets the cipher policy for the TLS client and server contexts Vector builds from now on: those
/// built by [`super::tls_connector_builder`] and [`super::TlsSettings::acceptor`], and any context
/// passed to [`apply_cipher_policy`], which the `postgresql_metrics` source does for its connector.
/// TLS that a dependency manages itself, for example the Kubernetes client (`kube`), librdkafka,
/// or a `reqwest` client with its own TLS backend, isn't covered and needs its own configuration.
///
/// Call once, before building any TLS context. Contexts built earlier keep their ciphers.
///
/// # Errors
///
/// Returns an error if OpenSSL rejects the cipher list or the ciphersuites, for example because
/// none of the named ciphers is available, if either contains a NUL byte, if the ciphersuites
/// name a TLS 1.2 suite, or if a policy is already set.
pub fn set_cipher_policy(policy: CipherPolicy) -> Result<()> {
    policy.validate()?;
    let mut probe = SslContextBuilder::new(SslMethod::tls()).context(InvalidCipherPolicySnafu)?;
    policy.apply(&mut probe).context(InvalidCipherPolicySnafu)?;
    CIPHER_POLICY
        .set(policy)
        .map_err(|_| CipherPolicyAlreadySetSnafu.build())
}

/// Returns the cipher policy set with [`set_cipher_policy`], if any.
pub fn cipher_policy() -> Option<&'static CipherPolicy> {
    CIPHER_POLICY.get()
}

/// Applies the cipher policy set with [`set_cipher_policy`] to `context`. Does nothing if no
/// policy is set.
///
/// Vector applies it to the contexts built by [`super::tls_connector_builder`] and
/// [`super::TlsSettings::acceptor`]. Call it on any other context built directly with
/// `openssl`.
///
/// # Errors
///
/// Returns an error if OpenSSL rejects the policy for this context.
pub fn apply_cipher_policy(context: &mut SslContextBuilder) -> std::result::Result<(), ErrorStack> {
    match cipher_policy() {
        Some(policy) => policy.apply(context),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::{TcpListener, TcpStream},
        thread,
    };

    use openssl::ssl::{
        SslAcceptor, SslConnector, SslContextBuilder, SslFiletype, SslMethod, SslVerifyMode,
        SslVersion,
    };

    use super::{CipherPolicy, apply_cipher_policy, cipher_policy, set_cipher_policy};
    use crate::tls::{
        MaybeTlsSettings, TEST_PEM_CRT_PATH, TEST_PEM_KEY_PATH, TlsEnableableConfig, TlsError,
        TlsSettings, test_util::run_in_subprocess, tls_connector_builder,
    };

    const TLS12_ALLOWED: &str = "ECDHE-RSA-AES128-GCM-SHA256";
    const TLS12_OTHER: &str = "ECDHE-RSA-AES256-GCM-SHA384";
    const TLS13_ALLOWED: &str = "TLS_AES_128_GCM_SHA256";
    const TLS13_OTHER: &str = "TLS_AES_256_GCM_SHA384";

    fn policy() -> CipherPolicy {
        CipherPolicy {
            cipher_list: Some(TLS12_ALLOWED.into()),
            ciphersuites: Some(TLS13_ALLOWED.into()),
        }
    }

    fn server_settings() -> TlsSettings {
        match MaybeTlsSettings::from_config(Some(&TlsEnableableConfig::test_config()), true)
            .unwrap()
        {
            MaybeTlsSettings::Tls(tls) => tls,
            MaybeTlsSettings::Raw(()) => panic!("expected TLS to be enabled"),
        }
    }

    /// A context limited to `version` and to a single cipher for that version.
    fn restrict(context: &mut SslContextBuilder, version: SslVersion, cipher: &str) {
        context.set_min_proto_version(Some(version)).unwrap();
        context.set_max_proto_version(Some(version)).unwrap();
        if version == SslVersion::TLS1_3 {
            context.set_ciphersuites(cipher).unwrap();
        } else {
            context.set_cipher_list(cipher).unwrap();
        }
    }

    /// Runs one handshake between `acceptor` and `connector` and returns the negotiated cipher,
    /// or `None` if the handshake failed.
    fn handshake(acceptor: SslAcceptor, connector: &SslConnector) -> Option<String> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            acceptor.accept(stream).is_ok()
        });

        let mut config = connector.configure().unwrap();
        config.set_verify_hostname(false);
        let client = config
            .connect("localhost", TcpStream::connect(addr).unwrap())
            .ok();
        let server_ok = server.join().unwrap();
        client.filter(|_| server_ok).map(|stream| {
            stream
                .ssl()
                .current_cipher()
                .unwrap()
                .standard_name()
                .unwrap()
                .to_owned()
        })
    }

    fn plain_connector(version: SslVersion, cipher: &str) -> SslConnector {
        let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
        builder.set_verify(SslVerifyMode::NONE);
        restrict(&mut builder, version, cipher);
        builder.build()
    }

    fn plain_acceptor(version: SslVersion, cipher: &str) -> SslAcceptor {
        // Unlike `mozilla_intermediate`, the v5 configuration allows TLS 1.3.
        let mut builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).unwrap();
        builder
            .set_private_key_file(TEST_PEM_KEY_PATH, SslFiletype::PEM)
            .unwrap();
        builder
            .set_certificate_chain_file(TEST_PEM_CRT_PATH)
            .unwrap();
        restrict(&mut builder, version, cipher);
        builder.build()
    }

    fn policy_connector() -> SslConnector {
        let mut builder = tls_connector_builder(&MaybeTlsSettings::Raw(())).unwrap();
        builder.set_verify(SslVerifyMode::NONE);
        builder.build()
    }

    #[test]
    fn rejects_invalid_policy() {
        // Validation runs before the policy is stored, so no subprocess is needed.
        for policy in [
            CipherPolicy {
                cipher_list: Some("NOT-A-CIPHER".into()),
                ciphersuites: None,
            },
            CipherPolicy {
                cipher_list: None,
                ciphersuites: Some("TLS_NOT_A_SUITE".into()),
            },
        ] {
            assert!(matches!(
                set_cipher_policy(policy),
                Err(TlsError::InvalidCipherPolicy { .. })
            ));
        }
        for (policy, bad_field) in [
            (
                CipherPolicy {
                    cipher_list: Some("ECDHE-RSA-AES128-GCM-SHA256\0".into()),
                    ciphersuites: None,
                },
                "cipher_list",
            ),
            (
                CipherPolicy {
                    cipher_list: None,
                    ciphersuites: Some("TLS_AES_128_GCM_SHA256\0".into()),
                },
                "ciphersuites",
            ),
            // OpenSSL accepts this and would allow the CBC suite on TLS 1.2.
            (
                CipherPolicy {
                    cipher_list: Some(TLS12_ALLOWED.into()),
                    ciphersuites: Some(
                        "TLS_AES_128_GCM_SHA256:TLS_ECDHE_RSA_WITH_AES_128_CBC_SHA".into(),
                    ),
                },
                "ciphersuites",
            ),
        ] {
            assert!(matches!(
                set_cipher_policy(policy),
                Err(TlsError::MalformedCipherPolicy { field, .. }) if field == bad_field
            ));
        }
        assert!(cipher_policy().is_none());
    }

    #[test]
    fn unset_policy_keeps_defaults() {
        if run_in_subprocess("tls::cipher_policy::tests::unset_policy_keeps_defaults") {
            return;
        }

        assert!(cipher_policy().is_none());
        let mut context = SslContextBuilder::new(SslMethod::tls()).unwrap();
        apply_cipher_policy(&mut context).unwrap();

        for (version, cipher) in [
            (SslVersion::TLS1_2, TLS12_OTHER),
            (SslVersion::TLS1_3, TLS13_OTHER),
        ] {
            assert!(
                handshake(
                    server_settings().acceptor().unwrap(),
                    &plain_connector(version, cipher),
                )
                .is_some()
            );
            assert!(handshake(plain_acceptor(version, cipher), &policy_connector()).is_some());
        }
    }

    #[test]
    fn policy_applies_to_connectors_and_acceptors() {
        if run_in_subprocess(
            "tls::cipher_policy::tests::policy_applies_to_connectors_and_acceptors",
        ) {
            return;
        }

        set_cipher_policy(policy()).unwrap();
        assert_eq!(cipher_policy(), Some(&policy()));
        assert!(matches!(
            set_cipher_policy(CipherPolicy::default()),
            Err(TlsError::CipherPolicyAlreadySet)
        ));

        for (version, allowed, standard_name, other) in [
            (
                SslVersion::TLS1_2,
                TLS12_ALLOWED,
                "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256",
                TLS12_OTHER,
            ),
            (
                SslVersion::TLS1_3,
                TLS13_ALLOWED,
                "TLS_AES_128_GCM_SHA256",
                TLS13_OTHER,
            ),
        ] {
            // Server side: `TlsSettings::acceptor` accepts only the policy's ciphers.
            assert_eq!(
                handshake(
                    server_settings().acceptor().unwrap(),
                    &plain_connector(version, allowed),
                )
                .as_deref(),
                Some(standard_name),
            );
            assert_eq!(
                handshake(
                    server_settings().acceptor().unwrap(),
                    &plain_connector(version, other),
                ),
                None,
            );

            // Client side: `tls_connector_builder` offers only the policy's ciphers.
            assert_eq!(
                handshake(plain_acceptor(version, allowed), &policy_connector()).as_deref(),
                Some(standard_name),
            );
            assert_eq!(
                handshake(plain_acceptor(version, other), &policy_connector()),
                None
            );
        }
    }
}
