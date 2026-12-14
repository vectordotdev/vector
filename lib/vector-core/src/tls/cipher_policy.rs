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

use std::{
    collections::HashSet,
    ffi::{CStr, CString, c_char, c_void},
    sync::OnceLock,
};

use foreign_types::ForeignTypeRef;
use openssl::{
    ssl::{SslCipher, SslCipherRef, SslContextBuilder, SslMethod, SslOptions, SslVersion},
    stack::StackRef,
};
use snafu::ResultExt;

use super::{
    CipherPolicyAlreadySetSnafu, CipherPolicyNotEnforcedSnafu, InvalidCipherPolicySnafu,
    MalformedCipherPolicySnafu, Result,
};

unsafe extern "C" {
    fn SSL_CTX_get_ciphers(ctx: *const c_void) -> *mut c_void;
    fn OPENSSL_cipher_name(stdname: *const c_char) -> *const c_char;
}

struct StoredCipherPolicy {
    policy: CipherPolicy,
    /// `policy.cipher_list` with IANA names translated to OpenSSL names, for `set_cipher_list`.
    openssl_cipher_list: Option<String>,
    allowed_cipher_list: Option<HashSet<String>>,
    allowed_ciphersuites: Option<HashSet<String>>,
}

static CIPHER_POLICY: OnceLock<StoredCipherPolicy> = OnceLock::new();

fn context_ciphers(context: &SslContextBuilder) -> Option<&StackRef<SslCipher>> {
    // SAFETY: `context` owns a valid `SSL_CTX`. `SSL_CTX_get_ciphers` returns a non-owning
    // pointer to `ctx->cipher_list` (or NULL) that stays valid for the shared borrow of `context`.
    unsafe {
        let ptr = SSL_CTX_get_ciphers(context.as_ptr().cast());
        if ptr.is_null() {
            None
        } else {
            Some(StackRef::<SslCipher>::from_ptr(ptr.cast()))
        }
    }
}

/// Returns the OpenSSL name for an IANA cipher name, or `name` unchanged if it isn't one.
///
/// OpenSSL accepts IANA names in cipher strings only since 3.2, and an application can build
/// against an older system OpenSSL with `OPENSSL_NO_VENDOR`.
fn to_openssl_cipher_name(name: &str) -> String {
    let Ok(c_name) = CString::new(name) else {
        return name.to_owned();
    };
    // Like rust-openssl's own wrappers, make sure OpenSSL has finished initializing (which sorts
    // the cipher tables) before reading them.
    openssl::init();
    // SAFETY: `c_name` is a valid NUL-terminated string. `OPENSSL_cipher_name` returns a pointer
    // to a static string: the OpenSSL name, or "(NONE)" if `stdname` isn't a known IANA name.
    let openssl_name = unsafe { CStr::from_ptr(OPENSSL_cipher_name(c_name.as_ptr())) };
    match openssl_name.to_str() {
        Ok("(NONE)") | Err(_) => name.to_owned(),
        Ok(openssl_name) => openssl_name.to_owned(),
    }
}

/// Returns whether `context` still allows a protocol version older than TLS 1.3, given its
/// minimum version and per-version disable options.
///
/// `SSLv3` isn't counted: OpenSSL 3 doesn't build it by default and security level 1 and above
/// reject it. Security levels aren't modeled, so a version reported as enabled here can still be
/// unusable at handshake time; that fails closed.
fn older_than_tls13_enabled(context: &mut SslContextBuilder) -> bool {
    let older = [
        (SslVersion::TLS1, SslOptions::NO_TLSV1),
        (SslVersion::TLS1_1, SslOptions::NO_TLSV1_1),
        (SslVersion::TLS1_2, SslOptions::NO_TLSV1_2),
    ];
    // Versions below the minimum are disabled regardless of options.
    let first_allowed = match context.min_proto_version() {
        Some(min) if min == SslVersion::TLS1_3 => older.len(),
        Some(min) => older
            .iter()
            .position(|(version, _)| *version == min)
            .unwrap_or(0),
        None => 0,
    };
    let options = context.options();
    older[first_allowed..]
        .iter()
        .any(|(_, disabled)| !options.contains(*disabled))
}

fn cipher_display_name(cipher: &SslCipherRef) -> &'static str {
    cipher.standard_name().unwrap_or_else(|| cipher.name())
}

fn cipher_is_allowed(cipher: &SslCipherRef, allowed: &HashSet<String>) -> bool {
    allowed.contains(cipher.name())
        || cipher
            .standard_name()
            .is_some_and(|name| allowed.contains(name))
}

fn is_explicit_cipher_name(entry: &str) -> bool {
    !entry.is_empty()
        && !entry.starts_with('-')
        && entry
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// The ciphers offered and accepted by the TLS contexts Vector builds. See
/// [`set_cipher_policy`] for which contexts those are.
///
/// A `None` field keeps that context's default. When `cipher_list` is `None` and only
/// `ciphersuites` is set, the context keeps its default TLS 1.2 ciphers (including any configured
/// by OpenSSL's `system_default`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CipherPolicy {
    /// Explicit TLS 1.2 and earlier cipher names, colon separated (OpenSSL or IANA names), for
    /// example `ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-RSA-AES256-GCM-SHA384`.
    ///
    /// OpenSSL cipher-string aliases, operators (`!`, `-`, `+`), and directives (`@SECLEVEL`,
    /// `@STRENGTH`) are not supported; list each allowed cipher explicitly.
    pub cipher_list: Option<String>,
    /// Explicit TLS 1.3 ciphersuites, colon separated, for example
    /// `TLS_AES_256_GCM_SHA384:TLS_AES_128_GCM_SHA256`. An empty string disables TLS 1.3.
    pub ciphersuites: Option<String>,
}

impl CipherPolicy {
    /// Rejects what OpenSSL would panic on, silently accept, or expand as cipher-string syntax.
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
        if let Some(list) = &self.cipher_list {
            for entry in list.split(':') {
                if !is_explicit_cipher_name(entry) {
                    return MalformedCipherPolicySnafu {
                        field: "cipher_list",
                        reason: format!(
                            "entry `{entry}` is not an explicit cipher name; operators, \
                             directives, and empty entries are not supported"
                        ),
                    }
                    .fail();
                }
            }
        }
        // `set_ciphersuites` also accepts the IANA name of a TLS 1.2 suite, for example
        // `TLS_ECDHE_RSA_WITH_AES_128_CBC_SHA`, and adds it to the context's TLS 1.2 ciphers, where
        // `cipher_list` no longer controls it. IANA names of TLS 1.2 and earlier suites contain
        // `_WITH_`; TLS 1.3 names don't.
        if let Some(suites) = self.ciphersuites.as_deref().filter(|s| !s.is_empty()) {
            for suite in suites.split(':') {
                if !is_explicit_cipher_name(suite) {
                    return MalformedCipherPolicySnafu {
                        field: "ciphersuites",
                        reason: format!("entry `{suite}` is not an explicit ciphersuite name"),
                    }
                    .fail();
                }
                if suite.contains("_WITH_") {
                    return MalformedCipherPolicySnafu {
                        field: "ciphersuites",
                        reason: format!(
                            "names the TLS 1.2 suite `{suite}`; list it in `cipher_list`"
                        ),
                    }
                    .fail();
                }
            }
        }
        Ok(())
    }
}

impl StoredCipherPolicy {
    fn new(policy: CipherPolicy) -> Result<Self> {
        policy.validate()?;
        let openssl_cipher_list = policy.cipher_list.as_deref().map(|list| {
            list.split(':')
                .map(to_openssl_cipher_name)
                .collect::<Vec<_>>()
                .join(":")
        });
        let allowed_cipher_list = policy
            .cipher_list
            .as_deref()
            .map(|list| list.split(':').map(str::to_owned).collect());
        let allowed_ciphersuites = policy.ciphersuites.as_deref().map(|suites| {
            if suites.is_empty() {
                HashSet::new()
            } else {
                suites.split(':').map(str::to_owned).collect()
            }
        });
        Ok(Self {
            policy,
            openssl_cipher_list,
            allowed_cipher_list,
            allowed_ciphersuites,
        })
    }

    /// Applies the policy to `context` and verifies that its effective cipher list stays within
    /// the policy.
    fn apply(&self, context: &mut SslContextBuilder) -> Result<()> {
        self.set_ciphers(context)?;
        self.verify_no_extra_ciphers(context)
    }

    /// Checks that every cipher named in the policy is in `context`'s effective cipher list, for
    /// that field's protocol version.
    ///
    /// OpenSSL skips names it doesn't recognize as long as at least one entry matches, so a typo
    /// would otherwise silently drop a cipher the application meant to allow. An alias such as
    /// `HIGH` also fails here, because no cipher has that name. So does a TLS 1.3 suite in
    /// `cipher_list`, which `set_cipher_list` ignores and which would otherwise match the default
    /// TLS 1.3 ciphers. A real cipher can also be missing because the OpenSSL build, provider (for
    /// example FIPS), or `system_default` configuration doesn't make it available.
    fn verify_named_ciphers_present(&self, context: &SslContextBuilder) -> Result<()> {
        let mut effective_tls12 = HashSet::new();
        let mut effective_tls13 = HashSet::new();
        if let Some(ciphers) = context_ciphers(context) {
            for cipher in ciphers {
                let effective = if cipher.version() == "TLSv1.3" {
                    &mut effective_tls13
                } else {
                    &mut effective_tls12
                };
                effective.insert(cipher.name());
                effective.extend(cipher.standard_name());
            }
        }
        for (field, listed, effective) in [
            ("cipher_list", &self.policy.cipher_list, &effective_tls12),
            ("ciphersuites", &self.policy.ciphersuites, &effective_tls13),
        ] {
            // An empty `ciphersuites` (TLS 1.3 disabled) names nothing.
            for entry in listed
                .iter()
                .flat_map(|list| list.split(':'))
                .filter(|entry| !entry.is_empty())
            {
                if !effective.contains(entry) {
                    return MalformedCipherPolicySnafu {
                        field,
                        reason: format!(
                            "names `{entry}`, which isn't an available cipher: check for a typo \
                             or an alias such as `HIGH`, or the cipher may be unavailable in this \
                             OpenSSL build or configuration"
                        ),
                    }
                    .fail();
                }
            }
        }
        Ok(())
    }

    fn set_ciphers(&self, context: &mut SslContextBuilder) -> Result<()> {
        // Apply `ciphersuites` before `cipher_list`: OpenSSL's `set_ciphersuites` only strips
        // leading TLS 1.3 entries from the combined cipher list and stops at the first older entry,
        // so overriding TLS 1.3 first prevents a TLS 1.2 suite from `system_default`'s
        // `Ciphersuites` from lingering once `set_cipher_list` rebuilds the combined list.
        if let Some(ciphersuites) = &self.policy.ciphersuites {
            // Disabling TLS 1.3 would leave no usable protocol when every older version is
            // already ruled out, for example by `MinProtocol = TLSv1.3` or
            // `Protocol = -ALL, TLSv1.3` in OpenSSL's `system_default`.
            if ciphersuites.is_empty() && !older_than_tls13_enabled(context) {
                return MalformedCipherPolicySnafu {
                    field: "ciphersuites",
                    reason: "is empty, which disables TLS 1.3, but TLS 1.3 is the only enabled \
                             protocol version",
                }
                .fail();
            }
            context
                .set_ciphersuites(ciphersuites)
                .context(InvalidCipherPolicySnafu)?;
            // With no TLS 1.3 suites but TLS 1.3 still enabled, OpenSSL fails the handshake ("no
            // ciphers available") instead of falling back to TLS 1.2.
            if ciphersuites.is_empty() {
                context.set_options(SslOptions::NO_TLSV1_3);
            }
        }
        if let Some(cipher_list) = &self.openssl_cipher_list {
            context
                .set_cipher_list(cipher_list)
                .context(InvalidCipherPolicySnafu)?;
        }
        Ok(())
    }

    fn verify_no_extra_ciphers(&self, context: &SslContextBuilder) -> Result<()> {
        if self.allowed_cipher_list.is_some() || self.allowed_ciphersuites.is_some() {
            let Some(ciphers) = context_ciphers(context) else {
                if self.allowed_cipher_list.is_some() {
                    return CipherPolicyNotEnforcedSnafu {
                        field: "cipher_list",
                        cipher: "<empty cipher list>".to_owned(),
                    }
                    .fail();
                }
                return Ok(());
            };
            for cipher in ciphers {
                if cipher.version() == "TLSv1.3" {
                    if let Some(allowed) = &self.allowed_ciphersuites
                        && !cipher_is_allowed(cipher, allowed)
                    {
                        return CipherPolicyNotEnforcedSnafu {
                            field: "ciphersuites",
                            cipher: cipher_display_name(cipher).to_owned(),
                        }
                        .fail();
                    }
                } else if let Some(allowed) = &self.allowed_cipher_list
                    && !cipher_is_allowed(cipher, allowed)
                {
                    return CipherPolicyNotEnforcedSnafu {
                        field: "cipher_list",
                        cipher: cipher_display_name(cipher).to_owned(),
                    }
                    .fail();
                }
            }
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
/// none of the named ciphers is available, if either contains a NUL byte or unsupported
/// cipher-string syntax, if the ciphersuites name a TLS 1.2 suite, if a named cipher isn't
/// available (a typo, an alias such as `HIGH`, or a cipher this OpenSSL build or configuration
/// doesn't offer), if the effective cipher list still contains a suite outside the policy (for
/// example because of OpenSSL's `system_default` configuration), or if a policy is already set.
pub fn set_cipher_policy(policy: CipherPolicy) -> Result<()> {
    let stored = StoredCipherPolicy::new(policy)?;
    let mut probe = SslContextBuilder::new(SslMethod::tls()).context(InvalidCipherPolicySnafu)?;
    stored.set_ciphers(&mut probe)?;
    stored.verify_named_ciphers_present(&probe)?;
    stored.verify_no_extra_ciphers(&probe)?;
    CIPHER_POLICY
        .set(stored)
        .map_err(|_| CipherPolicyAlreadySetSnafu.build())
}

/// Returns the cipher policy set with [`set_cipher_policy`], if any.
pub fn cipher_policy() -> Option<&'static CipherPolicy> {
    CIPHER_POLICY.get().map(|stored| &stored.policy)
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
/// Returns an error if OpenSSL rejects the policy for this context or if the effective cipher list
/// still contains a suite outside the policy.
pub fn apply_cipher_policy(context: &mut SslContextBuilder) -> Result<()> {
    match CIPHER_POLICY.get() {
        Some(stored) => stored.apply(context),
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
        SslAcceptor, SslConnector, SslContextBuilder, SslFiletype, SslMethod, SslOptions,
        SslVerifyMode, SslVersion,
    };

    use super::{
        CipherPolicy, apply_cipher_policy, cipher_policy, context_ciphers, set_cipher_policy,
    };
    use crate::tls::{
        MaybeTlsSettings, TEST_PEM_CRT_PATH, TEST_PEM_KEY_PATH, TlsEnableableConfig, TlsError,
        TlsSettings,
        test_util::{run_in_subprocess, run_in_subprocess_with_env},
        tls_connector_builder,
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
                    cipher_list: Some("HIGH:!aNULL".into()),
                    ciphersuites: None,
                },
                "cipher_list",
            ),
            (
                CipherPolicy {
                    cipher_list: Some("ECDHE-RSA-AES128-GCM-SHA256:@SECLEVEL=2".into()),
                    ciphersuites: None,
                },
                "cipher_list",
            ),
            (
                CipherPolicy {
                    cipher_list: Some(String::new()),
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
    fn rejects_unavailable_cipher_names() {
        // Checked before the policy is stored, so no subprocess is needed.
        // An alias (such as `HIGH`) looks like a cipher name but no cipher has that name. A typo
        // next to a valid name would be silently skipped by OpenSSL.
        for (policy, bad_field, bad_entry) in [
            (
                CipherPolicy {
                    cipher_list: Some("HIGH".into()),
                    ciphersuites: None,
                },
                "cipher_list",
                "HIGH",
            ),
            (
                CipherPolicy {
                    cipher_list: Some("DEFAULT".into()),
                    ciphersuites: None,
                },
                "cipher_list",
                "DEFAULT",
            ),
            (
                CipherPolicy {
                    cipher_list: Some(format!("{TLS12_ALLOWED}:ECDHE-RSA-AES128-GCM-SHA265")),
                    ciphersuites: None,
                },
                "cipher_list",
                "ECDHE-RSA-AES128-GCM-SHA265",
            ),
            (
                CipherPolicy {
                    cipher_list: None,
                    ciphersuites: Some(format!("{TLS13_ALLOWED}:TLS_AES_128_GCM_SHA265")),
                },
                "ciphersuites",
                "TLS_AES_128_GCM_SHA265",
            ),
        ] {
            assert!(matches!(
                set_cipher_policy(policy),
                Err(TlsError::MalformedCipherPolicy { field, ref reason })
                    if field == bad_field && reason.contains(bad_entry)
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

    struct RemoveOnDrop(std::path::PathBuf);

    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            _ = std::fs::remove_file(&self.0);
        }
    }

    fn run_with_openssl_conf(test_name: &str, name: &str, system_default_body: &str) -> bool {
        if std::env::var("__VECTOR_CORE_TLS_SUBPROCESS_TEST").is_ok() {
            return false;
        }
        let path = std::env::temp_dir().join(format!(
            "vector-cipher-policy-test-{}-{name}.cnf",
            std::process::id()
        ));
        let contents = format!(
            "openssl_conf = openssl_init\n\
             [openssl_init]\n\
             ssl_conf = ssl_sect\n\
             [ssl_sect]\n\
             system_default = system_default_sect\n\
             [system_default_sect]\n\
             {system_default_body}\n"
        );
        std::fs::write(&path, contents).unwrap();
        // Removes the file even if the subprocess assertion panics.
        let path = RemoveOnDrop(path);
        let path_str = path.0.to_str().unwrap();
        run_in_subprocess_with_env(test_name, &[("OPENSSL_CONF", path_str)])
    }

    fn effective_cipher_names(context: &SslContextBuilder) -> Vec<&'static str> {
        context_ciphers(context)
            .unwrap()
            .iter()
            .map(|cipher| cipher.standard_name().unwrap_or_else(|| cipher.name()))
            .collect()
    }

    #[test]
    fn rejects_suiteb_system_default() {
        if run_with_openssl_conf(
            "tls::cipher_policy::tests::rejects_suiteb_system_default",
            "suiteb",
            "CipherString = SUITEB128",
        ) {
            return;
        }

        // Confirm `OPENSSL_CONF` activated Suite B mode on fresh contexts.
        let fresh = SslContextBuilder::new(SslMethod::tls()).unwrap();
        let names = effective_cipher_names(&fresh);
        assert!(names.contains(&"TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256"));
        assert!(names.contains(&"TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384"));

        // Requesting only AES-256-GCM would still leave AES-128-GCM active under Suite B.
        assert!(matches!(
            set_cipher_policy(CipherPolicy {
                cipher_list: Some("ECDHE-ECDSA-AES256-GCM-SHA384".into()),
                ciphersuites: None,
            }),
            Err(TlsError::CipherPolicyNotEnforced {
                field: "cipher_list",
                ..
            })
        ));
        assert!(cipher_policy().is_none());
    }

    #[test]
    fn rejects_suiteb_on_receiving_context() {
        if run_in_subprocess("tls::cipher_policy::tests::rejects_suiteb_on_receiving_context") {
            return;
        }

        set_cipher_policy(CipherPolicy {
            cipher_list: Some("ECDHE-ECDSA-AES256-GCM-SHA384".into()),
            ciphersuites: None,
        })
        .unwrap();

        let mut context = SslContextBuilder::new(SslMethod::tls()).unwrap();
        context.set_cipher_list("SUITEB128").unwrap();
        assert!(matches!(
            apply_cipher_policy(&mut context),
            Err(TlsError::CipherPolicyNotEnforced {
                field: "cipher_list",
                ..
            })
        ));
    }

    #[test]
    fn system_default_tls12_in_ciphersuites() {
        const LEAKED_TLS12: &str = "TLS_ECDHE_RSA_WITH_AES_128_CBC_SHA";

        if run_with_openssl_conf(
            "tls::cipher_policy::tests::system_default_tls12_in_ciphersuites",
            "ciphersuites",
            &format!("Ciphersuites = {TLS13_ALLOWED}:{LEAKED_TLS12}"),
        ) {
            return;
        }

        // Confirm `OPENSSL_CONF` placed the TLS 1.2 suite into `system_default`'s `Ciphersuites`.
        let mut check = SslContextBuilder::new(SslMethod::tls()).unwrap();
        check.set_cipher_list(TLS12_ALLOWED).unwrap();
        assert!(effective_cipher_names(&check).contains(&LEAKED_TLS12));

        // Without a TLS 1.3 override, the leaked TLS 1.2 suite remains and registration fails.
        assert!(matches!(
            set_cipher_policy(CipherPolicy {
                cipher_list: Some(TLS12_ALLOWED.into()),
                ciphersuites: None,
            }),
            Err(TlsError::CipherPolicyNotEnforced {
                field: "cipher_list",
                ..
            })
        ));
        assert!(cipher_policy().is_none());

        // With both fields set, applying `ciphersuites` first clears the leaked suite before
        // `set_cipher_list` rebuilds the combined list.
        set_cipher_policy(policy()).unwrap();
        let mut context = SslContextBuilder::new(SslMethod::tls()).unwrap();
        apply_cipher_policy(&mut context).unwrap();
        let names = effective_cipher_names(&context);
        assert!(!names.contains(&LEAKED_TLS12));
        assert!(names.contains(&"TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256"));
        assert!(names.contains(&TLS13_ALLOWED));
    }

    #[test]
    fn rejects_tls12_in_ciphersuites_on_receiving_context() {
        if run_in_subprocess(
            "tls::cipher_policy::tests::rejects_tls12_in_ciphersuites_on_receiving_context",
        ) {
            return;
        }

        set_cipher_policy(CipherPolicy {
            cipher_list: Some(TLS12_ALLOWED.into()),
            ciphersuites: None,
        })
        .unwrap();

        let mut context = SslContextBuilder::new(SslMethod::tls()).unwrap();
        context
            .set_ciphersuites("TLS_AES_128_GCM_SHA256:TLS_ECDHE_RSA_WITH_AES_128_CBC_SHA")
            .unwrap();
        assert!(matches!(
            apply_cipher_policy(&mut context),
            Err(TlsError::CipherPolicyNotEnforced {
                field: "cipher_list",
                ..
            })
        ));
    }

    #[test]
    fn rejects_leaked_tls13_suite_when_only_ciphersuites_set() {
        const LEAKED_TLS12: &str = "TLS_ECDHE_RSA_WITH_AES_128_CBC_SHA";

        if run_with_openssl_conf(
            "tls::cipher_policy::tests::rejects_leaked_tls13_suite_when_only_ciphersuites_set",
            "ciphersuites-tls13",
            &format!("Ciphersuites = {LEAKED_TLS12}:{TLS13_OTHER}"),
        ) {
            return;
        }

        // Confirm `OPENSSL_CONF` placed the TLS 1.2 suite ahead of `TLS13_OTHER`, which stops
        // `set_ciphersuites` from stripping `TLS13_OTHER` when `cipher_list` is not also set.
        let fresh = SslContextBuilder::new(SslMethod::tls()).unwrap();
        let names = effective_cipher_names(&fresh);
        assert!(names.contains(&LEAKED_TLS12));
        assert!(names.contains(&TLS13_OTHER));

        assert!(matches!(
            set_cipher_policy(CipherPolicy {
                cipher_list: None,
                ciphersuites: Some(TLS13_ALLOWED.into()),
            }),
            Err(TlsError::CipherPolicyNotEnforced {
                field: "ciphersuites",
                ref cipher,
            }) if cipher == TLS13_OTHER
        ));
        assert!(cipher_policy().is_none());
    }

    #[test]
    fn empty_ciphersuites_disables_tls13() {
        if run_in_subprocess("tls::cipher_policy::tests::empty_ciphersuites_disables_tls13") {
            return;
        }

        set_cipher_policy(CipherPolicy {
            cipher_list: Some(TLS12_ALLOWED.into()),
            ciphersuites: Some(String::new()),
        })
        .unwrap();

        // A peer that also supports TLS 1.3 negotiates TLS 1.2 with the policy's cipher instead
        // of failing with no TLS 1.3 ciphers available.
        let tls12_name = "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256";
        let mut connector = SslConnector::builder(SslMethod::tls()).unwrap();
        connector.set_verify(SslVerifyMode::NONE);
        assert_eq!(
            handshake(server_settings().acceptor().unwrap(), &connector.build()).as_deref(),
            Some(tls12_name),
        );
        let mut acceptor = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).unwrap();
        acceptor
            .set_private_key_file(TEST_PEM_KEY_PATH, SslFiletype::PEM)
            .unwrap();
        acceptor
            .set_certificate_chain_file(TEST_PEM_CRT_PATH)
            .unwrap();
        assert_eq!(
            handshake(acceptor.build(), &policy_connector()).as_deref(),
            Some(tls12_name),
        );
    }

    #[test]
    fn rejects_tls13_suite_in_cipher_list() {
        // OpenSSL's `set_cipher_list` ignores a TLS 1.3 name next to a valid TLS 1.2 one, and the
        // suite is also among the default TLS 1.3 ciphers, so it has to be checked per protocol.
        assert!(matches!(
            set_cipher_policy(CipherPolicy {
                cipher_list: Some(format!("{TLS12_ALLOWED}:{TLS13_ALLOWED}")),
                ciphersuites: None,
            }),
            Err(TlsError::MalformedCipherPolicy { field: "cipher_list", ref reason })
                if reason.contains(TLS13_ALLOWED)
        ));
        assert!(cipher_policy().is_none());
    }

    #[test]
    fn translates_iana_names_for_set_cipher_list() {
        assert_eq!(
            super::to_openssl_cipher_name("TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256"),
            TLS12_ALLOWED,
        );
        assert_eq!(super::to_openssl_cipher_name(TLS12_ALLOWED), TLS12_ALLOWED);
        assert_eq!(
            super::to_openssl_cipher_name("NOT-A-CIPHER"),
            "NOT-A-CIPHER"
        );
        let stored = super::StoredCipherPolicy::new(CipherPolicy {
            cipher_list: Some(format!(
                "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256:{TLS12_OTHER}"
            )),
            ciphersuites: None,
        })
        .unwrap();
        assert_eq!(
            stored.openssl_cipher_list.as_deref(),
            Some(format!("{TLS12_ALLOWED}:{TLS12_OTHER}").as_str()),
        );
    }

    #[test]
    fn rejects_empty_ciphersuites_when_tls13_is_required() {
        if run_with_openssl_conf(
            "tls::cipher_policy::tests::rejects_empty_ciphersuites_when_tls13_is_required",
            "min-tls13",
            "MinProtocol = TLSv1.3",
        ) {
            return;
        }

        // Confirm `OPENSSL_CONF` raised the minimum protocol version on fresh contexts.
        let mut fresh = SslContextBuilder::new(SslMethod::tls()).unwrap();
        assert_eq!(fresh.min_proto_version(), Some(SslVersion::TLS1_3));

        assert!(matches!(
            set_cipher_policy(CipherPolicy {
                cipher_list: Some(TLS12_ALLOWED.into()),
                ciphersuites: Some(String::new()),
            }),
            Err(TlsError::MalformedCipherPolicy {
                field: "ciphersuites",
                ..
            })
        ));
        assert!(cipher_policy().is_none());
    }

    #[test]
    fn rejects_empty_ciphersuites_when_only_tls13_is_enabled() {
        if run_with_openssl_conf(
            "tls::cipher_policy::tests::rejects_empty_ciphersuites_when_only_tls13_is_enabled",
            "protocol-tls13",
            "Protocol = -ALL, TLSv1.3",
        ) {
            return;
        }

        // Confirm `OPENSSL_CONF` disabled TLS 1.2 through protocol flags, not the minimum version.
        let mut fresh = SslContextBuilder::new(SslMethod::tls()).unwrap();
        assert!(fresh.options().contains(SslOptions::NO_TLSV1_2));
        assert_ne!(fresh.min_proto_version(), Some(SslVersion::TLS1_3));

        assert!(matches!(
            set_cipher_policy(CipherPolicy {
                cipher_list: Some(TLS12_ALLOWED.into()),
                ciphersuites: Some(String::new()),
            }),
            Err(TlsError::MalformedCipherPolicy {
                field: "ciphersuites",
                ..
            })
        ));
        assert!(cipher_policy().is_none());
    }

    #[test]
    fn allows_empty_ciphersuites_when_an_older_version_remains() {
        if run_with_openssl_conf(
            "tls::cipher_policy::tests::allows_empty_ciphersuites_when_an_older_version_remains",
            "protocol-no-tls12",
            "Protocol = -TLSv1.2",
        ) {
            return;
        }

        // Confirm `OPENSSL_CONF` disabled TLS 1.2 but left TLS 1.1 enabled.
        let fresh = SslContextBuilder::new(SslMethod::tls()).unwrap();
        assert!(fresh.options().contains(SslOptions::NO_TLSV1_2));
        assert!(!fresh.options().contains(SslOptions::NO_TLSV1_1));

        set_cipher_policy(CipherPolicy {
            cipher_list: Some(TLS12_ALLOWED.into()),
            ciphersuites: Some(String::new()),
        })
        .unwrap();
    }
}
