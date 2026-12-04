use std::time::Duration;

use anyhow::{Result, bail};
use clap::Args;

use crate::{
    app::CommandExt as _,
    testing::docker::{compose_containers, docker_command},
};

mod capture;

/// Wait for OTLP JSONL output to reach the frozen input's span count.
#[derive(Args, Debug)]
pub struct Cli {
    /// Compose project containing the capture writer.
    #[arg(long, env = "VDEV_COMPOSE_PROJECT")]
    project: String,
    /// Existing Compose service with the capture volume mounted.
    #[arg(long)]
    service: String,
    /// Container directory containing input.jsonl, output.jsonl and workload-complete.
    #[arg(long)]
    directory: String,
    /// Maximum drain wait before leaving evidence for capture validation.
    #[arg(long)]
    timeout_secs: u64,
}

impl Cli {
    pub fn exec(self) -> Result<()> {
        let containers = compose_containers(
            &self.project,
            &format!("com.docker.compose.service={}", self.service),
        )?;
        let [container] = containers.as_slice() else {
            bail!(
                "expected one {} container, found {}",
                self.service,
                containers.len()
            );
        };
        let snapshot = tempfile::tempdir()?;
        // Docker cp needs neither a shell in the Collector nor direct host volume access.
        let result = capture::wait(
            snapshot.path(),
            Duration::from_secs(self.timeout_secs),
            || {
                docker_command(["cp", &format!("{container}:{}/.", self.directory)])
                    .arg(snapshot.path())
                    .check_output()?;
                Ok(())
            },
        )?;
        info!(
            "Captures drained: {} input spans, {} output spans",
            result.input_spans, result.output_spans,
        );
        if let Some(marker) = result.timeout_marker {
            docker_command(["cp"])
                .arg(marker)
                .arg(format!("{container}:{}/drain-timeout", self.directory))
                .check_output()?;
        }
        Ok(())
    }
}
