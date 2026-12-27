#![allow(clippy::print_stdout)]
use std::{collections::HashSet, fs::read_dir, process::Command};

use assert_cmd::prelude::*;
use indoc::{formatdoc, indoc};

use crate::{create_directory, create_yaml_file, overwrite_file};

const FAILING_HEALTHCHECK: &str = r#"
data_dir: "${VECTOR_DATA_DIR}"

sources:
  in:
    type: demo_logs
    lines: ["log"]
    format: shuffle

sinks:
  out:
    inputs: ["in"]
    type: socket
    address: "192.168.0.0:62178"
    encoding:
      codec: json
    mode: tcp
"#;

/// Returns `stdout` of `vector arguments`
fn run_command(arguments: Vec<&str>) -> Vec<u8> {
    let mut cmd = Command::cargo_bin("vector").unwrap();
    for arg in arguments {
        cmd.arg(arg);
    }

    let output = cmd.output().expect("Failed to execute process");

    output.stdout
}

fn assert_no_log_lines(output: Vec<u8>) {
    let output = String::from_utf8(output).expect("Vector output isn't a valid utf8 string");

    // Assert there are no lines with keywords
    let keywords = ["ERROR", "WARN", "INFO", "DEBUG", "TRACE"];
    for line in output.lines() {
        let present = keywords.iter().any(|word| line.contains(word));
        assert!(!present, "Log detected in output line: {line:?}");
    }
}

fn source_config(source: &str) -> String {
    let indented = source
        .lines()
        .map(|l| format!("    {l}"))
        .collect::<Vec<_>>()
        .join("\n");
    formatdoc! {r#"
        data_dir: "${{VECTOR_DATA_DIR}}"

        sources:
          in:
        {indented}

        sinks:
          out:
            inputs: ["in"]
            type: blackhole
    "#}
}

#[test]
fn clean_list() {
    assert_no_log_lines(run_command(vec!["list"]));
}

#[test]
fn clean_generate() {
    assert_no_log_lines(run_command(vec!["generate", "stdin//console"]));
}

#[test]
fn validate_cleanup() {
    // Create component directories with some file.
    let dir = create_directory();
    let mut path = dir.path().to_path_buf();
    path.push("tmp");
    path.set_extension("data");
    overwrite_file(path.clone(), "");

    // Config with some components that write to file system.
    let config = create_yaml_file(
        source_config(indoc! {"
            type: file
            include: [\"./*.log_dummy\"]
        "})
        .as_str(),
    );

    // Run vector
    let mut cmd = Command::cargo_bin("vector").unwrap();
    cmd.arg("validate")
        .arg("--dangerously-allow-env-var-interpolation")
        .arg(config)
        .env("VECTOR_DATA_DIR", dir.path());

    let output = cmd.output().expect("Failed to execute process");
    println!(
        "{}",
        String::from_utf8(output.stdout.clone()).expect("Vector output isn't a valid utf8 string")
    );

    assert_no_log_lines(output.stdout);
    assert_eq!(output.status.code(), Some(0));

    // Assert that data folder didn't change
    assert_eq!(
        HashSet::from([path]),
        read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<HashSet<_>>()
    );
}

#[cfg(all(feature = "sources-http_server", feature = "sinks-http"))]
#[test]
fn validate_ignored_fields_honors_deny_warnings() {
    const CONFIG: &str = indoc! {r#"
        sources:
          http:
            type: http_server
            address: "127.0.0.1:18080"
        sinks:
          out:
            type: http
            inputs: [http]
            uri: "http://127.0.0.1:18081/"
            encoding:
              codec: json
            request:
              retry_atempts: 3
    "#};
    for (args, expected) in [
        (vec!["--no-environment"], exitcode::OK),
        (
            vec!["--no-environment", "--deny-warnings"],
            exitcode::CONFIG,
        ),
    ] {
        let output = validate_output_with_args(CONFIG, &args);
        assert_eq!(output.status.code(), Some(expected));
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            stdout.contains("/sinks/out/request/retry_atempts"),
            "{stdout}"
        );
    }
}

#[test]
fn validate_deny_warnings_vrl_transform_warnings() {
    // Regression test for #24629: a VRL compilation warning (E900, unused
    // variable) in a remap transform must fail validation when
    // `--deny-warnings` is given, and pass without it.
    const REMAP_CONFIG: &str = indoc! {r#"
        sources:
          in:
            type: demo_logs
            format: shuffle
            lines: ["log"]
        transforms:
          remapped:
            inputs: ["in"]
            type: remap
            source: |-
              parsed, err = parse_json(.message)
              .parsed = parsed
        sinks:
          out:
            inputs: ["remapped"]
            type: blackhole
    "#};
    // Same for a VRL condition warning in a filter transform.
    const FILTER_CONFIG: &str = indoc! {r#"
        sources:
          in:
            type: demo_logs
            format: shuffle
            lines: ["log"]
        transforms:
          filtered:
            inputs: ["in"]
            type: filter
            condition: |-
              unused = 1
              true
        sinks:
          out:
            inputs: ["filtered"]
            type: blackhole
    "#};
    for config in [REMAP_CONFIG, FILTER_CONFIG] {
        for (args, expected) in [
            (vec!["--no-environment"], exitcode::OK),
            (
                vec!["--no-environment", "--deny-warnings"],
                exitcode::CONFIG,
            ),
        ] {
            let output = validate_output_with_args(config, &args);
            assert_eq!(output.status.code(), Some(expected));
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(stdout.contains("E900"), "{stdout}");
        }
    }
}

#[test]
fn validate_reports_transform_warnings_alongside_errors() {
    // Warnings must not be dropped when another transform (or another route
    // condition in the same transform) also fails validation.
    const FILTER_AND_BROKEN_CONFIG: &str = indoc! {r#"
        sources:
          in:
            type: demo_logs
            format: shuffle
            lines: ["log"]
        transforms:
          filtered:
            inputs: ["in"]
            type: filter
            condition: |-
              unused = 1
              true
          broken:
            inputs: ["filtered"]
            type: remap
            source: ".foo = to_int(.bar)"
        sinks:
          out:
            inputs: ["broken"]
            type: blackhole
    "#};
    const ROUTE_CONFIG: &str = indoc! {r#"
        sources:
          in:
            type: demo_logs
            format: shuffle
            lines: ["log"]
        transforms:
          split:
            inputs: ["in"]
            type: route
            route:
              warned: |-
                unused = 1
                true
              broken: '.foo = "not a condition"'
        sinks:
          out_warned:
            inputs: ["split.warned"]
            type: blackhole
          out_broken:
            inputs: ["split.broken"]
            type: blackhole
    "#};
    for config in [FILTER_AND_BROKEN_CONFIG, ROUTE_CONFIG] {
        let output = validate_output_with_args(config, &["--no-environment"]);
        assert_eq!(output.status.code(), Some(exitcode::CONFIG));
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("Transform errors"), "{stdout}");
        assert!(stdout.contains("Transform warnings"), "{stdout}");
        assert!(stdout.contains("E900"), "{stdout}");
    }
}

#[test]
fn validate_failing_healthcheck() {
    assert_eq!(validate(FAILING_HEALTHCHECK), exitcode::CONFIG);
}

#[test]
fn validate_ignore_healthcheck() {
    assert_eq!(
        validate(&formatdoc! {r"
            healthchecks:
              enabled: false
            {FAILING_HEALTHCHECK}
        "}),
        exitcode::OK
    );
}

#[test]
fn validate_no_environment_reports_transform_vrl_errors() {
    assert_eq!(
        validate_with_args(
            indoc! {r#"
                data_dir: "${VECTOR_DATA_DIR}"

                sources:
                  in:
                    type: demo_logs
                    format: shuffle
                    lines: ["log"]

                transforms:
                  broken:
                    inputs: ["in"]
                    type: remap
                    source: ".foo = to_int(.bar)"

                sinks:
                  out:
                    inputs: ["broken"]
                    type: blackhole
            "#},
            &["--no-environment"],
        ),
        exitcode::CONFIG
    );
}

#[test]
fn validate_no_environment_validates_condition_transforms() {
    assert_eq!(
        validate_with_args(
            indoc! {r#"
                data_dir: "${VECTOR_DATA_DIR}"

                sources:
                  in:
                    type: demo_logs
                    format: shuffle
                    lines: ["log"]

                transforms:
                  filtered:
                    inputs: ["in"]
                    type: filter
                    condition: "exists(.message)"

                sinks:
                  out:
                    inputs: ["filtered"]
                    type: blackhole
            "#},
            &["--no-environment"],
        ),
        exitcode::OK
    );
}

#[test]
fn validate_no_environment_reports_condition_errors() {
    assert_eq!(
        validate_with_args(
            indoc! {r#"
                data_dir: "${VECTOR_DATA_DIR}"

                sources:
                  in:
                    type: demo_logs
                    format: shuffle
                    lines: ["log"]

                transforms:
                  broken:
                    inputs: ["in"]
                    type: filter
                    condition: ".foo = \"not a condition\""

                sinks:
                  out:
                    inputs: ["broken"]
                    type: blackhole
            "#},
            &["--no-environment"],
        ),
        exitcode::CONFIG
    );
}

#[test]
fn validate_no_environment_skips_aws_ec2_metadata_environment_check() {
    assert_eq!(
        validate_with_args(
            indoc! {r#"
                data_dir: "${VECTOR_DATA_DIR}"

                sources:
                  in:
                    type: demo_logs
                    format: shuffle
                    lines: ["log"]

                transforms:
                  meta:
                    inputs: ["in"]
                    type: aws_ec2_metadata
                    endpoint: "http://127.0.0.1:9"

                sinks:
                  out:
                    inputs: ["meta"]
                    type: blackhole
            "#},
            &["--no-environment"],
        ),
        exitcode::OK
    );
}

#[test]
fn test_command_no_escape_codes_in_output() {
    // A config with an unhandled fallible VRL function call (missing `!`).
    // This triggers a VRL compilation error reported through the test runner.
    let config = create_yaml_file(indoc! {"
        transforms:
          broken:
            inputs: []
            type: remap
            source: .foo = to_int(.bar)
        tests:
          - name: broken_test
            input:
              insert_at: broken
              type: log
              log_fields:
                bar: not_an_int
            outputs:
              - extract_from: broken
                conditions:
                  - type: vrl
                    source: 'true'
    "});

    let mut cmd = Command::cargo_bin("vector").unwrap();
    // Force colors on so VRL diagnostics contain ANSI codes. Without this,
    // the subprocess detects a non-TTY and disables colors, which would make
    // the test pass even if error! was used instead of eprintln!.
    cmd.arg("--color").arg("always").arg("test").arg(config);

    let output = cmd.output().expect("Failed to execute process");
    let stdout = String::from_utf8(output.stdout).expect("stdout isn't valid utf8");
    let stderr = String::from_utf8(output.stderr).expect("stderr isn't valid utf8");

    // The command should fail
    assert_ne!(output.status.code(), Some(0));

    // Neither stdout nor stderr should contain literal escape code text.
    // The error! macro escapes ANSI escape bytes into literal "\x1b" text,
    // while eprintln! passes them through as raw bytes.
    assert!(
        !stdout.contains(r"\x1b"),
        "stdout contains literal \\x1b escape codes: {stdout}"
    );
    assert!(
        !stderr.contains(r"\x1b"),
        "stderr contains literal \\x1b escape codes: {stderr}"
    );
}

fn validate(config: &str) -> i32 {
    validate_with_args(config, &[])
}

fn validate_with_args(config: &str, args: &[&str]) -> i32 {
    validate_output_with_args(config, args)
        .status
        .code()
        .unwrap()
}

fn validate_output_with_args(config: &str, args: &[&str]) -> std::process::Output {
    let dir = create_directory();

    // Config with some components that write to file system.
    let config = create_yaml_file(config);

    // Run vector
    let mut cmd = Command::cargo_bin("vector").unwrap();
    cmd.arg("validate")
        .arg("--dangerously-allow-env-var-interpolation");
    for arg in args {
        cmd.arg(arg);
    }
    cmd.arg(config).env("VECTOR_DATA_DIR", dir.path());

    let output = cmd.output().unwrap();
    println!(
        "{}",
        String::from_utf8(output.stdout.clone()).expect("Vector output isn't a valid utf8 string")
    );
    output
}
