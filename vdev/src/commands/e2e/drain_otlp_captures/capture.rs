//! Wait for the OTLP file exporter after Vector has flushed, without stopping the Collector early.

use std::{
    fs::{self, File},
    io::{self, BufRead as _, BufReader},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, de::IgnoredAny};

const POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Capture {
    #[serde(default)]
    resource_spans: Vec<ResourceSpans>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResourceSpans {
    #[serde(default)]
    scope_spans: Vec<ScopeSpans>,
}

#[derive(Deserialize)]
struct ScopeSpans {
    #[serde(default)]
    spans: Vec<IgnoredAny>,
}

fn span_count(path: &Path) -> Result<usize> {
    let mut count = 0;
    // A snapshot cut inside a UTF-8 character must also be a retryable JSON parse error.
    for line in BufReader::new(File::open(path)?).split(b'\n') {
        let line = line?;
        if !line.iter().all(u8::is_ascii_whitespace) {
            let capture: Capture = serde_json::from_slice(&line)?;
            count += capture
                .resource_spans
                .iter()
                .flat_map(|resource| &resource.scope_spans)
                .map(|scope| scope.spans.len())
                .sum::<usize>();
        }
    }
    Ok(count)
}

#[derive(Debug)]
pub(super) struct DrainResult {
    pub input_spans: usize,
    pub output_spans: usize,
    pub timeout_marker: Option<PathBuf>,
}

/// Refresh a local snapshot until output catches up. Return a timeout marker to copy back to the
/// container: validation must still run on timeout to report missing spans and coverage together.
pub(super) fn wait(
    directory: &Path,
    timeout: Duration,
    mut refresh: impl FnMut() -> Result<()>,
) -> Result<DrainResult> {
    refresh()?;
    if !directory.join("workload-complete").try_exists()? {
        bail!("Demo workload did not complete");
    }
    let input = directory.join("input.jsonl");
    let expected = span_count(&input)
        .with_context(|| format!("failed to count spans in {}", input.display()))?;
    let output = directory.join("output.jsonl");
    let deadline = Instant::now() + timeout;
    let mut received = 0;
    let marker = loop {
        if received >= expected {
            break None;
        }
        match span_count(&output) {
            Ok(count) => received = count,
            // The exporter may not have created the file yet, or may be partway through a line.
            Err(error)
                if error.is::<serde_json::Error>()
                    || error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to count spans in {}", output.display()));
            }
        }
        if received >= expected {
            break None;
        }
        if Instant::now() >= deadline {
            let marker = directory.join("drain-timeout");
            fs::write(&marker, "")?;
            break Some(marker);
        }
        thread::sleep(POLL_INTERVAL);
        refresh()?;
    };
    Ok(DrainResult {
        input_spans: expected,
        output_spans: received,
        timeout_marker: marker,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE_SPAN: &str = r#"{"resourceSpans":[{"scopeSpans":[{"spans":[{}]}]}]}"#;

    fn prepare(directory: &Path) {
        fs::write(directory.join("workload-complete"), "").unwrap();
        fs::write(directory.join("input.jsonl"), ONE_SPAN).unwrap();
    }

    #[test]
    fn counts_all_resources_scopes_and_lines_without_validating_spans() {
        let directory = tempfile::tempdir().unwrap();
        let capture = directory.path().join("capture.jsonl");
        fs::write(
            &capture,
            format!(
                "{ONE_SPAN}\n\n{{}}\n{}\n",
                r#"{"resourceSpans":[{}, {"scopeSpans":[{}, {"spans":[null, {"name":"x"}]}]}, {"scopeSpans":[{"spans":[{}]}]}]}"#,
            ),
        )
        .unwrap();
        assert_eq!(span_count(&capture).unwrap(), 4);
    }

    #[test]
    fn accepts_equal_or_extra_output_spans_without_timeout() {
        for copies in [1, 2] {
            let directory = tempfile::tempdir().unwrap();
            prepare(directory.path());
            fs::write(
                directory.path().join("output.jsonl"),
                format!("{ONE_SPAN}\n").repeat(copies),
            )
            .unwrap();
            assert!(
                wait(directory.path(), Duration::ZERO, || Ok(()))
                    .unwrap()
                    .timeout_marker
                    .is_none()
            );
            assert!(!directory.path().join("drain-timeout").exists());
        }
    }

    #[test]
    fn retries_missing_and_partial_output_until_complete() {
        let directory = tempfile::tempdir().unwrap();
        prepare(directory.path());
        let mut refreshes = 0;
        let result = wait(directory.path(), Duration::from_secs(5), || {
            refreshes += 1;
            match refreshes {
                1 => {}
                2 => fs::write(directory.path().join("output.jsonl"), "{\"resourceSpans\":")?,
                3 => fs::write(
                    directory.path().join("output.jsonl"),
                    b"{\"resourceSpans\":[{\"scopeSpans\":[{\"spans\":[{\"name\":\"\xe2\x82",
                )?,
                _ => fs::write(directory.path().join("output.jsonl"), ONE_SPAN)?,
            }
            Ok(())
        })
        .unwrap();
        assert!(result.timeout_marker.is_none());
        assert_eq!(result.input_spans, 1);
        assert_eq!(result.output_spans, 1);
        assert_eq!(refreshes, 4);
    }

    #[test]
    fn timeout_writes_evidence_instead_of_failing_validation() {
        for output in [None, Some("{\"resourceSpans\":"), Some("{}\n")] {
            let directory = tempfile::tempdir().unwrap();
            prepare(directory.path());
            if let Some(output) = output {
                fs::write(directory.path().join("output.jsonl"), output).unwrap();
            }
            let result = wait(directory.path(), Duration::ZERO, || Ok(())).unwrap();
            assert_eq!(result.input_spans, 1);
            assert_eq!(result.output_spans, 0);
            let marker = result.timeout_marker.unwrap();
            assert_eq!(marker, directory.path().join("drain-timeout"));
            assert_eq!(fs::read_to_string(marker).unwrap(), "");
        }
    }

    #[test]
    fn rejects_unfinished_workloads_and_invalid_input() {
        let directory = tempfile::tempdir().unwrap();
        let error = wait(directory.path(), Duration::ZERO, || Ok(())).unwrap_err();
        assert!(error.to_string().contains("workload did not complete"));
        fs::write(directory.path().join("workload-complete"), "").unwrap();
        for input in [None, Some("{")] {
            if let Some(input) = input {
                fs::write(directory.path().join("input.jsonl"), input).unwrap();
            }
            let error = wait(directory.path(), Duration::ZERO, || Ok(())).unwrap_err();
            assert!(format!("{error:#}").contains("input.jsonl"));
            assert!(!directory.path().join("drain-timeout").exists());
        }
    }

    #[test]
    fn propagates_snapshot_and_output_io_errors() {
        let directory = tempfile::tempdir().unwrap();
        let error = wait(directory.path(), Duration::ZERO, || bail!("copy failed")).unwrap_err();
        assert!(error.to_string().contains("copy failed"));
        prepare(directory.path());
        fs::create_dir(directory.path().join("output.jsonl")).unwrap();
        let error = wait(directory.path(), Duration::ZERO, || Ok(())).unwrap_err();
        assert!(format!("{error:#}").contains("output.jsonl"));
        assert!(!directory.path().join("drain-timeout").exists());
    }

    #[test]
    fn empty_input_needs_no_output() {
        let directory = tempfile::tempdir().unwrap();
        prepare(directory.path());
        fs::write(directory.path().join("input.jsonl"), "\n").unwrap();
        let result = wait(directory.path(), Duration::ZERO, || Ok(())).unwrap();
        assert_eq!(result.input_spans, 0);
        assert_eq!(result.output_spans, 0);
        assert!(result.timeout_marker.is_none());
    }
}
