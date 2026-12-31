use std::{
    env,
    ffi::{OsStr, OsString},
    path::Path,
    process::{self, Command, Stdio},
};

use anyhow::{Context as _, Result, bail, ensure};
use chrono::Utc;
use clap::Args;
use serde::Deserialize;

use crate::app::{self, CommandExt as _};

const AGENT_TESTS_IN_FIRST_SHARD: [&str; 3] = ["custom_selectors", "multiple_ns", "pod_filtering"];
const HARNESS_ARGS: [&str; 4] = ["--", "--nocapture", "--test-threads", "1"];
const IMAGE_BASE: &str = "debian";

#[derive(Clone, Copy)]
enum TestShard {
    Full,
    BalancedOne,
    BalancedTwo,
}

/// Run Kubernetes end-to-end tests against the current kubectl context
#[derive(Args, Debug)]
#[command()]
pub struct Cli {}

impl Cli {
    pub fn exec(self) -> Result<()> {
        let test = nonempty_env("TEST");
        let scope = nonempty_env("SCOPE");
        let shard = nonempty_env("K8S_TEST_SHARD").unwrap_or_else(|| "full".into());
        let shard = match shard.to_str() {
            Some("full") => TestShard::Full,
            Some("balanced-1") => TestShard::BalancedOne,
            Some("balanced-2") => TestShard::BalancedTwo,
            _ => bail!("Unknown Kubernetes test shard: {}", shard.to_string_lossy()),
        };
        ensure!(
            matches!(shard, TestShard::Full) || (test.is_none() && scope.is_none()),
            "K8S_TEST_SHARD requires the full Kubernetes test suite. Clear TEST and SCOPE."
        );

        let image = match nonempty_env("CONTAINER_IMAGE") {
            Some(image) => image,
            None => build_image()?,
        };
        let run = || run_tests(&image, shard, test.as_deref(), scope.as_deref());
        if nonempty_env("SKIP_CONTAINER_IMAGE_PUBLISHING").is_some() {
            return run();
        }
        if use_minikube_cache() {
            println!("Loading image into minikube: {}", image.to_string_lossy());
            // Minikube needs the older Docker API to read the image manifest.
            check_run(
                Command::new("minikube")
                    .in_repo()
                    .env("DOCKER_API_VERSION", "1.43")
                    .args(["image", "load"])
                    .arg(&image),
            )?;
            run_with_minikube_cleanup(&image, run)
        } else {
            check_run(Command::new("docker").in_repo().arg("push").arg(&image))?;
            run()
        }
    }
}

fn nonempty_env(name: &str) -> Option<OsString> {
    env::var_os(name).filter(|value| !value.is_empty())
}

fn read_cluster_name(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .in_repo()
        .args(args)
        .stderr(Stdio::inherit())
        .output()
        .map_or_else(
            |_| String::new(),
            |output| String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        )
}

fn use_minikube_cache() -> bool {
    let mode = nonempty_env("USE_MINIKUBE_CACHE");
    match mode.as_deref().unwrap_or(OsStr::new("auto")).to_str() {
        Some("auto") => {
            let profile = read_cluster_name("minikube", &["profile"]);
            let profile = if profile.is_empty() {
                "minikube"
            } else {
                &profile
            };
            let context = read_cluster_name("kubectl", &["config", "current-context"]);
            let use_minikube = context == profile;
            if use_minikube {
                info!("Detected minikube kubectl context, using minikube cache");
            } else {
                info!("Detected non-minikube kubectl context, docker repo is required");
            }
            use_minikube
        }
        Some("true") => true,
        _ => false,
    }
}

fn build_image() -> Result<OsString> {
    let use_minikube = use_minikube_cache();
    let repo = match nonempty_env("CONTAINER_IMAGE_REPO") {
        Some(repo) => repo,
        // The localhost prefix matches how CRI-O resolves locally loaded images.
        None if use_minikube => "localhost/vector-test".into(),
        None => bail!("You have to specify CONTAINER_IMAGE_REPO to upload the test image to."),
    };
    let run_id = nonempty_env("TEST_RUN_ID")
        .unwrap_or_else(|| format!("{}-{}", Utc::now().timestamp_micros(), process::id()).into());
    if nonempty_env("SKIP_PACKAGE_DEB").is_none() {
        check_run(
            Command::new("make")
                .in_repo()
                .arg("package-deb-x86_64-unknown-linux-gnu"),
        )?;
    }
    let mut tag = OsString::from("test-");
    tag.push(run_id);
    check_run(
        Command::script("build-docker.sh")
            .in_repo()
            .env("REPOS", &repo)
            .env("CHANNEL", "test")
            .env("BASE", IMAGE_BASE)
            .env("TAG", &tag)
            .env("PUSH", "false"),
    )?;
    let mut image = repo;
    image.push(":");
    image.push(tag);
    image.push(format!("-{IMAGE_BASE}"));
    Ok(image)
}

fn command_in_test_dir(program: &str, image: &OsStr) -> Command {
    let root = Path::new(app::path());
    let mut command = Command::new(program);
    command
        .current_dir(root.join("lib/k8s-e2e-tests"))
        .env("CONTAINER_IMAGE", image)
        .env(
            "KUBE_TEST_DEPLOY_COMMAND",
            root.join("scripts/deploy-chart-test.sh"),
        );
    command
}

fn cargo_test(image: &OsStr) -> Command {
    let mut command = command_in_test_dir("cargo", image);
    command.args([
        "test",
        "--no-fail-fast",
        "--no-default-features",
        "--features",
        "e2e-tests",
    ]);
    command
}

fn run_tests(
    image: &OsStr,
    shard: TestShard,
    test: Option<&OsStr>,
    scope: Option<&OsStr>,
) -> Result<()> {
    match shard {
        TestShard::Full => {
            let mut command = cargo_test(image);
            if let Some(test) = test.filter(|value| *value != "\"\"") {
                command.arg("--test").arg(test);
            } else {
                command.arg("--tests");
            }
            command.args(HARNESS_ARGS);
            if let Some(scope) = scope.filter(|value| *value != "\"\"") {
                command.arg(scope);
            }
            check_run(&mut command)
        }
        TestShard::BalancedOne => {
            let mut others = cargo_test(image);
            others.arg("--lib");
            for target in other_test_targets(image)? {
                others.arg("--test").arg(target);
            }
            validate_agent_selection(image)?;
            let other_tests = check_run(others.args(HARNESS_ARGS));
            // Run both groups even if the first group fails.
            let agent_tests = check_run(
                cargo_test(image)
                    .args(["--test", "vector-agent"])
                    .args(HARNESS_ARGS)
                    .arg("--exact")
                    .args(AGENT_TESTS_IN_FIRST_SHARD),
            );
            other_tests.and(agent_tests)
        }
        TestShard::BalancedTwo => {
            validate_agent_selection(image)?;
            let mut agent_tests = cargo_test(image);
            agent_tests
                .args(["--test", "vector-agent"])
                .args(HARNESS_ARGS)
                .arg("--exact");
            for test in AGENT_TESTS_IN_FIRST_SHARD {
                agent_tests.args(["--skip", test]);
            }
            check_run(&mut agent_tests)
        }
    }
}

#[derive(Deserialize)]
struct CargoMetadata {
    packages: Vec<CargoPackage>,
}

#[derive(Deserialize)]
struct CargoPackage {
    name: String,
    targets: Vec<CargoTarget>,
}

#[derive(Deserialize)]
struct CargoTarget {
    name: String,
    kind: Vec<String>,
}

fn other_test_targets(image: &OsStr) -> Result<Vec<String>> {
    let metadata = command_in_test_dir("cargo", image)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .stderr(Stdio::inherit())
        .check_output()?;
    let metadata: CargoMetadata = serde_json::from_str(&metadata)?;
    let package = metadata
        .packages
        .into_iter()
        .find(|package| package.name == "k8s-e2e-tests")
        .context("Cargo metadata is missing the k8s-e2e-tests package")?;
    Ok(package
        .targets
        .into_iter()
        .filter(|target| target.kind == ["test"] && target.name != "vector-agent")
        .map(|target| target.name)
        .collect())
}

fn validate_agent_selection(image: &OsStr) -> Result<()> {
    let selection = cargo_test(image)
        .args([
            "--test",
            "vector-agent",
            "--",
            "--list",
            "--format",
            "terse",
            "--exact",
        ])
        .args(AGENT_TESTS_IN_FIRST_SHARD)
        .stderr(Stdio::inherit())
        .check_output()?;
    let mut actual: Vec<_> = selection.lines().collect();
    actual.sort_unstable();
    let mut expected = AGENT_TESTS_IN_FIRST_SHARD.map(|test| format!("{test}: test"));
    expected.sort_unstable();
    ensure!(
        actual == expected,
        "The balanced shard's vector-agent selection does not match the current test inventory."
    );
    Ok(())
}

fn check_run(command: &mut Command) -> Result<()> {
    let status = command.run()?;
    ensure!(status.success(), "Command {command:?} failed with {status}");
    Ok(())
}

fn remove_minikube_image(image: &OsStr) -> Result<()> {
    check_run(
        command_in_test_dir("minikube", image)
            .args(["image", "rm"])
            .arg(image),
    )
}

#[cfg(unix)]
fn run_with_minikube_cleanup(image: &OsStr, run: impl FnOnce() -> Result<()>) -> Result<()> {
    use std::sync::{Arc, OnceLock};

    use signal_hook::{
        consts::{SIGINT, SIGTERM},
        iterator::Signals,
        low_level::emulate_default_handler,
    };

    let mut signals = match Signals::new([SIGINT, SIGTERM]) {
        Ok(signals) => signals,
        Err(error) => {
            if let Err(error) = remove_minikube_image(image) {
                warn!("Could not remove the Minikube test image: {error:#}");
            }
            return Err(error).context("Could not register Minikube cleanup for interrupts");
        }
    };
    let handle = signals.handle();
    // Normal exit and interruptions share one cleanup, as with the Bash EXIT trap.
    let cleanup = Arc::new(OnceLock::new());
    let interrupt_cleanup = Arc::clone(&cleanup);
    let interrupt_image = image.to_owned();
    let signal_thread = std::thread::spawn(move || {
        if let Some(signal) = signals.forever().next() {
            if let Err(error) =
                interrupt_cleanup.get_or_init(|| remove_minikube_image(&interrupt_image))
            {
                warn!("Could not remove the Minikube test image: {error:#}");
            }
            if let Err(error) = emulate_default_handler(signal) {
                warn!("Could not restore default signal handling: {error}");
            }
            process::exit(128 + signal);
        }
    });
    let result = run();
    let cleanup_result = cleanup.get_or_init(|| remove_minikube_image(image));
    handle.close();
    let signal_result = signal_thread
        .join()
        .map_err(|_| anyhow::anyhow!("Minikube cleanup thread panicked"));
    result
        .and(
            cleanup_result
                .as_ref()
                .map_err(|error| anyhow::anyhow!("{error:#}")),
        )
        .and(signal_result)
}

#[cfg(not(unix))]
fn run_with_minikube_cleanup(image: &OsStr, run: impl FnOnce() -> Result<()>) -> Result<()> {
    let result = run();
    result.and(remove_minikube_image(image))
}
