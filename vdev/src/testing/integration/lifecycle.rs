//! Runs a test's `lifecycle.before_validation` steps after its compose environment starts, so
//! tests read complete captures instead of racing the services that write them.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use super::Compose;
use crate::{
    app::{self, CommandExt as _},
    testing::{
        config::{Exec, LifecycleStep, RunService, StopGroup, WaitForSuccess},
        docker::{compose_containers, docker_command},
    },
    utils::environment::{Environment, extract_present, resolve_placeholders},
};

const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Records that every step succeeded, so `vdev e2e test` never validates an environment whose
/// lifecycle failed or did not run.
pub(super) fn completion_marker(project_name: &str) -> PathBuf {
    [
        app::path(),
        "target",
        "vdev-lifecycle",
        &format!("{project_name}.complete"),
    ]
    .iter()
    .collect()
}

pub(super) fn run(
    compose: &Compose,
    environment: &Environment,
    project_name: &str,
    steps: &[LifecycleStep],
) -> Result<()> {
    let steps_runner = Steps {
        compose,
        environment,
        project_name,
    };
    for (index, step) in steps.iter().enumerate() {
        info!("Lifecycle step {}: {}", index + 1, describe(step));
        match step {
            LifecycleStep::WaitForSuccess(wait) => steps_runner.wait_for_success(wait),
            LifecycleStep::SleepSecs(seconds) => {
                thread::sleep(Duration::from_secs(*seconds));
                Ok(())
            }
            LifecycleStep::Stop(group) => steps_runner.stop(group),
            LifecycleStep::Run(service) => steps_runner.run_service(service),
            LifecycleStep::Exec(exec) => steps_runner.exec(exec),
        }
        .with_context(|| format!("lifecycle step {} ({}) failed", index + 1, describe(step)))?;
    }

    let marker = completion_marker(project_name);
    if let Some(parent) = marker.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    fs::write(&marker, "").with_context(|| format!("failed to write {}", marker.display()))
}

fn describe(step: &LifecycleStep) -> String {
    match step {
        LifecycleStep::WaitForSuccess(wait) => format!("wait for {} to succeed", wait.service),
        LifecycleStep::SleepSecs(seconds) => format!("sleep {seconds}s"),
        LifecycleStep::Stop(group) => {
            let targets = group.services.iter().chain(&group.labels);
            format!("stop {}", targets.cloned().collect::<Vec<_>>().join(", "))
        }
        LifecycleStep::Run(service) => format!("run {}", service.service),
        LifecycleStep::Exec(exec) => format!("exec {}", exec.command.join(" ")),
    }
}

/// The subset of `docker inspect`'s `State` the steps check.
#[derive(Debug, Deserialize)]
struct ContainerState {
    #[serde(rename = "Status")]
    status: String,
    #[serde(rename = "ExitCode")]
    exit_code: i64,
    #[serde(rename = "OOMKilled")]
    oom_killed: bool,
}

impl ContainerState {
    fn has_exited(&self) -> bool {
        matches!(self.status.as_str(), "exited" | "dead")
    }

    fn failure(&self) -> Option<String> {
        if self.oom_killed {
            Some("was OOM-killed".into())
        } else if self.exit_code != 0 {
            Some(format!("exited with code {}", self.exit_code))
        } else {
            None
        }
    }
}

fn service_label(service: &str) -> String {
    format!("com.docker.compose.service={service}")
}

struct Steps<'a> {
    compose: &'a Compose,
    environment: &'a Environment,
    project_name: &'a str,
}

impl Steps<'_> {
    fn compose_command(&self) -> std::process::Command {
        let mut command = self.compose.command(self.project_name);
        command.envs(extract_present(self.environment));
        command
    }

    fn containers(&self, label: &str) -> Result<Vec<String>> {
        compose_containers(self.project_name, label)
    }

    fn inspect(container: &str) -> Result<(String, ContainerState)> {
        let output = docker_command([
            "inspect",
            "--format",
            "{{.Name}}\t{{json .State}}",
            container,
        ])
        .check_output()?;
        let Some((name, state)) = output.trim().split_once('\t') else {
            bail!("unexpected docker inspect output: {output:?}");
        };
        let state = serde_json::from_str(state)
            .with_context(|| format!("failed to parse state of {name}: {state}"))?;
        Ok((name.trim_start_matches('/').to_owned(), state))
    }

    fn wait_for_success(&self, wait: &WaitForSuccess) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(wait.timeout_secs);
        loop {
            let containers = self.containers(&service_label(&wait.service))?;
            let [container] = containers.as_slice() else {
                bail!(
                    "expected one {} container, found {}",
                    wait.service,
                    containers.len()
                );
            };
            let (name, state) = Self::inspect(container)?;
            if state.has_exited() {
                return match state.failure() {
                    Some(failure) => bail!("{name} {failure}"),
                    None => Ok(()),
                };
            }
            if Instant::now() >= deadline {
                bail!("{name} did not finish within {}s", wait.timeout_secs);
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    fn stop(&self, group: &StopGroup) -> Result<()> {
        let mut containers = BTreeSet::new();
        let services = group.services.iter().map(|service| service_label(service));
        for label in services.chain(group.labels.iter().cloned()) {
            containers.extend(self.containers(&label)?);
        }
        if containers.is_empty() {
            bail!("no containers matched");
        }

        // Stopping an already exited container succeeds, so one that crashed earlier is still
        // checked below.
        docker_command(["stop", "-t", &group.timeout_secs.to_string()])
            .args(&containers)
            .check_output()?;

        let mut failures = Vec::new();
        for container in &containers {
            let (name, state) = Self::inspect(container)?;
            if group.require_success
                && let Some(failure) = state.failure()
            {
                failures.push(format!("{name} {failure}"));
            }
            if !group.reject_log_messages.is_empty() {
                let output = docker_command(["logs", container]).output()?;
                // Otherwise the error text would be searched and the check silently skipped.
                if !output.status.success() {
                    bail!(
                        "failed to read logs of {name}: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    );
                }
                let logs = [output.stdout, output.stderr].concat();
                let logs = String::from_utf8_lossy(&logs);
                for message in &group.reject_log_messages {
                    if logs.contains(message.as_str()) {
                        failures.push(format!("{name} logged {message:?}"));
                    }
                }
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            bail!("{}", failures.join("; "))
        }
    }

    fn exec(&self, exec: &Exec) -> Result<()> {
        let mut command = exec_command(
            exec,
            self.environment,
            self.project_name,
            &self.compose.test_dir,
        )?;
        run_command(&mut command, exec.timeout_secs)
    }

    fn run_service(&self, service: &RunService) -> Result<()> {
        run_command(
            self.compose_command()
                .args(["run", "--rm", "--no-deps", &service.service]),
            service.timeout_secs,
        )
    }
}

fn exec_command(
    exec: &Exec,
    environment: &Environment,
    project: &str,
    directory: &Path,
) -> Result<Command> {
    let mut environment = environment.clone();
    let executable = std::env::current_exe()?;
    environment.insert(
        "VDEV_BIN".into(),
        Some(
            executable
                .to_str()
                .context("vdev executable path is not UTF-8")?
                .to_owned(),
        ),
    );
    environment.insert("VDEV_COMPOSE_PROJECT".into(), Some(project.to_owned()));
    let (program, args) = exec
        .command
        .split_first()
        .context("exec command is empty")?;
    let mut command = Command::new(resolve_placeholders(program, &environment));
    command
        .args(
            args.iter()
                .map(|arg| resolve_placeholders(arg, &environment)),
        )
        .envs(extract_present(&environment))
        .current_dir(directory);
    Ok(command)
}

fn run_command(command: &mut Command, timeout_secs: u64) -> Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to run {program}"))?;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok(());
            }
            bail!("{program} exited with {status}");
        }
        if Instant::now() >= deadline {
            // Reap the direct child too; Compose `down` handles one-off containers during cleanup.
            child
                .kill()
                .with_context(|| format!("failed to kill {program} after timeout"))?;
            child.wait()?;
            bail!("{program} did not finish within {timeout_secs}s");
        }
        thread::sleep(POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_command(mode: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "testing::integration::lifecycle::tests::command_fixture",
                "--nocapture",
            ])
            .env("VDEV_EXEC_FIXTURE_MODE", mode);
        command
    }

    #[test]
    fn command_fixture() {
        match std::env::var("VDEV_EXEC_FIXTURE_MODE").as_deref() {
            Ok("fail") => std::process::exit(7),
            Ok("sleep") => thread::sleep(Duration::from_secs(10)),
            Ok("write") => {
                let output = std::env::var("VDEV_EXEC_FIXTURE_OUTPUT").unwrap();
                let context = serde_json::json!({
                    "project": std::env::var("VDEV_COMPOSE_PROJECT").unwrap(),
                    "binary": std::env::var("VDEV_BIN").unwrap(),
                    "matrix": std::env::var("CONFIG_CHECK").unwrap(),
                    "directory": std::env::current_dir().unwrap(),
                });
                fs::write(output, context.to_string()).unwrap();
            }
            _ => {}
        }
    }

    #[test]
    fn exec_preserves_arguments_and_passes_context() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("context.json");
        let environment = Environment::from([
            ("CONFIG_CHECK".into(), Some("selected-case".into())),
            (
                "CONFIG_LITERAL".into(),
                Some("literal $CONFIG_CHECK".into()),
            ),
            ("VDEV_EXEC_FIXTURE_MODE".into(), Some("write".into())),
            (
                "VDEV_EXEC_FIXTURE_OUTPUT".into(),
                Some(output.to_str().unwrap().into()),
            ),
        ]);
        let mut exec = Exec {
            command: vec![
                "${VDEV_BIN}".into(),
                "${CONFIG_CHECK}".into(),
                "${CONFIG_LITERAL}".into(),
                "argument with spaces; $(exit 1)".into(),
            ],
            timeout_secs: 5,
        };
        let command =
            exec_command(&exec, &environment, "fixture-project", directory.path()).unwrap();
        assert_eq!(command.get_program(), std::env::current_exe().unwrap());
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "selected-case",
                "literal $CONFIG_CHECK",
                "argument with spaces; $(exit 1)"
            ]
        );
        exec.command = vec![
            "${VDEV_BIN}".into(),
            "--exact".into(),
            "testing::integration::lifecycle::tests::command_fixture".into(),
            "--nocapture".into(),
        ];
        let mut command =
            exec_command(&exec, &environment, "fixture-project", directory.path()).unwrap();
        run_command(&mut command, exec.timeout_secs).unwrap();
        let context: serde_json::Value =
            serde_json::from_slice(&fs::read(output).unwrap()).unwrap();
        assert_eq!(context["project"], "fixture-project");
        assert_eq!(context["matrix"], "selected-case");
        assert_eq!(
            context["binary"],
            std::env::current_exe().unwrap().to_str().unwrap()
        );
        assert_eq!(
            context["directory"],
            directory.path().canonicalize().unwrap().to_str().unwrap()
        );
    }

    #[test]
    fn commands_fail_on_exit_spawn_error_and_timeout() {
        let error = run_command(&mut fixture_command("fail"), 5).unwrap_err();
        assert!(error.to_string().contains("exited with"));
        assert!(error.to_string().contains('7'));
        let error = run_command(&mut fixture_command("sleep"), 0).unwrap_err();
        assert!(error.to_string().contains("did not finish within 0s"));
        let directory = tempfile::tempdir().unwrap();
        let error =
            run_command(&mut Command::new(directory.path().join("missing")), 5).unwrap_err();
        assert!(error.to_string().contains("failed to run"));
    }

    fn state(status: &str, exit_code: i64, oom_killed: bool) -> ContainerState {
        ContainerState {
            status: status.into(),
            exit_code,
            oom_killed,
        }
    }

    #[test]
    fn container_state_reports_failures() {
        assert!(state("exited", 0, false).failure().is_none());
        assert_eq!(
            state("exited", 3, false).failure().as_deref(),
            Some("exited with code 3")
        );
        assert_eq!(
            state("exited", 137, true).failure().as_deref(),
            Some("was OOM-killed")
        );
        assert!(state("dead", 0, false).has_exited());
        assert!(!state("running", 0, false).has_exited());
    }

    #[test]
    fn parses_docker_inspect_state() {
        let state: ContainerState = serde_json::from_str(
            r#"{"Status":"exited","Running":false,"ExitCode":3,"OOMKilled":false,"Pid":0}"#,
        )
        .unwrap();
        assert_eq!(state.failure().as_deref(), Some("exited with code 3"));
    }

    #[test]
    fn describes_steps() {
        assert_eq!(
            describe(&LifecycleStep::Stop(StopGroup {
                services: vec!["vector".into()],
                labels: vec!["producer=true".into()],
                timeout_secs: 1,
                require_success: true,
                reject_log_messages: vec![],
            })),
            "stop vector, producer=true"
        );
    }
}
