//! Certificate helpers shared by the TLS tests.

use openssl::{
    asn1::Asn1Time,
    bn::{BigNum, MsbOption},
    hash::MessageDigest,
    nid::Nid,
    pkey::{PKey, Private},
    rsa::Rsa,
    x509::{X509, X509NameBuilder, X509Ref, extension::SubjectAlternativeName},
};

/// Generates a self-signed certificate, valid for a day, with the given common name, and its key.
pub(super) fn self_signed_ca(common_name: &str) -> (X509, PKey<Private>) {
    self_signed_cert(common_name, None)
}

/// Like [`self_signed_ca`], with `ip` as its only subject alternative name.
pub(super) fn self_signed_cert_for_ip(ip: &str) -> (X509, PKey<Private>) {
    self_signed_cert(ip, Some(ip))
}

fn self_signed_cert(common_name: &str, ip_san: Option<&str>) -> (X509, PKey<Private>) {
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
    if let Some(ip) = ip_san {
        let san = SubjectAlternativeName::new()
            .ip(ip)
            .build(&builder.x509v3_context(None, None))
            .unwrap();
        builder.append_extension(san).unwrap();
    }
    builder.sign(&key, MessageDigest::sha256()).unwrap();

    (builder.build(), key)
}

/// Returns the common name of `cert`'s subject.
pub(super) fn extract_common_name(cert: &X509Ref) -> String {
    cert.subject_name()
        .entries_by_nid(Nid::COMMONNAME)
        .next()
        .unwrap()
        .data()
        .to_string()
        .unwrap()
}

/// Runs `test_name` in a child process and returns `true` in the parent.
///
/// For tests that change process-wide state, such as the Rustls provider or the TLS cipher
/// policy, which cannot be reset between test cases.
pub(super) fn run_in_subprocess(test_name: &str) -> bool {
    run_in_subprocess_with_env(test_name, &[])
}

/// Runs `test_name` in a child process with extra environment variables and returns `true` in the
/// parent.
pub(super) fn run_in_subprocess_with_env(test_name: &str, env: &[(&str, &str)]) -> bool {
    if std::env::var("__VECTOR_CORE_TLS_SUBPROCESS_TEST").is_ok() {
        return false;
    }
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command.env("__VECTOR_CORE_TLS_SUBPROCESS_TEST", "1").args([
        "--exact",
        test_name,
        "--nocapture",
    ]);
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "subprocess test failed:\nstdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    true
}
