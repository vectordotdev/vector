#![allow(clippy::await_holding_lock)]

use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::{Duration, Instant};

use chrono::{SecondsFormat, Utc};
use indoc::formatdoc;
use k8s_e2e_tests::*;
use k8s_test_framework::{lock, vector::Config as VectorConfig};
use tokio::io::AsyncWriteExt;

const KUBERNETES_EVENTS_LEADER_ELECTION_REASON: &str = "VectorLeaderElectionTest";
const DUPLICATE_CHECK_WINDOW: Duration = Duration::from_secs(3);
const KUBERNETES_EVENTS_CHECKPOINTS_ANNOTATION: &str =
    "kubernetes-events.vector.dev/resource-version-checkpoints";

/// This test validates that vector can deploy with the default
/// aggregator settings.
#[tokio::test]
async fn dummy_topology() -> Result<(), Box<dyn std::error::Error>> {
    init();

    let _guard = lock();
    let namespace = get_namespace();
    let framework = make_framework();
    let override_name = get_override_name(&namespace, "vector-aggregator");

    let vector = framework
        .helm_chart(
            &namespace,
            "vector",
            "vector",
            &helm_chart_repo(),
            VectorConfig {
                custom_helm_values: vec![&config_override_name(&override_name, false)],
                ..Default::default()
            },
        )
        .await?;
    framework
        .wait_for_rollout(
            &namespace,
            &format!("statefulset/{override_name}"),
            vec!["--timeout=60s"],
        )
        .await?;

    drop(vector);
    Ok(())
}

/// This test validates that vector-aggregator chart properly exposes metrics in
/// a Prometheus scraping format ot of the box.
#[tokio::test]
async fn metrics_pipeline() -> Result<(), Box<dyn std::error::Error>> {
    init();

    let _guard = lock();
    let namespace = get_namespace();
    let framework = make_framework();
    let override_name = get_override_name(&namespace, "vector-aggregator");

    let vector = framework
        .helm_chart(
            &namespace,
            "vector",
            "vector",
            &helm_chart_repo(),
            VectorConfig {
                custom_helm_values: vec![&config_override_name(&override_name, false)],
                ..Default::default()
            },
        )
        .await?;
    framework
        .wait_for_rollout(
            &namespace,
            &format!("statefulset/{override_name}"),
            vec!["--timeout=60s"],
        )
        .await?;

    let mut vector_metrics_port_forward = framework.port_forward(
        &namespace,
        &format!("statefulset/{override_name}"),
        9090,
        9090,
    )?;
    vector_metrics_port_forward.wait_until_ready().await?;
    let vector_metrics_url = format!(
        "http://{}/metrics",
        vector_metrics_port_forward.local_addr_ipv4()
    );

    // Wait until `vector_started`-ish metric is present.
    metrics::wait_for_vector_started(
        &vector_metrics_url,
        std::time::Duration::from_secs(5),
        std::time::Instant::now() + std::time::Duration::from_mins(1),
    )
    .await?;

    drop(vector_metrics_port_forward);
    drop(vector);
    Ok(())
}

/// This test validates that the `kubernetes_events` source emits events from only
/// one replica when Lease-based leader election is enabled, and continues after
/// the leader pod is removed.
#[tokio::test]
async fn kubernetes_events_leader_election() -> Result<(), Box<dyn std::error::Error>> {
    init();

    let _guard = lock();
    let namespace = get_namespace();
    let framework = make_framework();
    let override_name = get_override_name(&namespace, "vector-events-leader");
    let lease_name = format!("{override_name}-events");
    let helm_values =
        kubernetes_events_leader_election_values(&override_name, &namespace, &lease_name);
    let rbac = kubernetes_events_leader_election_rbac(&override_name);

    let vector = framework
        .helm_chart(
            &namespace,
            "vector",
            "vector",
            &helm_chart_repo(),
            VectorConfig {
                custom_helm_values: vec![&helm_values],
                custom_resource: &rbac,
            },
        )
        .await?;
    framework
        .wait_for_rollout(
            &namespace,
            &format!("deployment/{override_name}"),
            vec!["--timeout=90s"],
        )
        .await?;

    let first_holder = wait_for_lease_holder(&namespace, &lease_name, None).await?;
    let first_event = format!("{override_name}-first");
    let first_applied = apply_test_event(&namespace, &first_event).await?;
    wait_for_single_holder_emission(&namespace, &override_name, &first_holder, &first_applied)
        .await?;

    kubectl(&["delete", "pod", "-n", &namespace, &first_holder]).await?;
    framework
        .wait_for_rollout(
            &namespace,
            &format!("deployment/{override_name}"),
            vec!["--timeout=90s"],
        )
        .await?;
    let second_holder = wait_for_lease_holder(&namespace, &lease_name, Some(&first_holder)).await?;

    let second_event = format!("{override_name}-second");
    let second_applied = apply_test_event(&namespace, &second_event).await?;
    wait_for_single_holder_emission(&namespace, &override_name, &second_holder, &second_applied)
        .await?;

    // The new leader must resume from the Lease checkpoint rather than replaying the stream,
    // so the event the previous leader already delivered is never emitted again.
    assert_no_emission(&namespace, &override_name, &first_applied).await?;
    wait_for_lease_checkpoints(&namespace, &lease_name).await?;
    drop(vector);
    Ok(())
}

fn kubernetes_events_leader_election_values(
    override_name: &str,
    namespace: &str,
    lease_name: &str,
) -> String {
    formatdoc! {r#"
        role: "Stateless-Aggregator"
        fullnameOverride: "{override_name}"
        replicas: 2
        image:
          pullPolicy: IfNotPresent
        service:
          enabled: false
        serviceHeadless:
          enabled: false
        customConfig:
          data_dir: /vector-data-dir
          sources:
            kubernetes_events:
              type: kubernetes_events
              namespaces: ["{namespace}"]
              include:
                reasons: ["{KUBERNETES_EVENTS_LEADER_ELECTION_REASON}"]
              leader_election:
                enabled: true
                lease:
                  name: "{lease_name}"
                  namespace: "{namespace}"
                  duration_seconds: 8
                renew_deadline_seconds: 5
                retry_period_seconds: 1
          sinks:
            stdout:
              type: console
              inputs: [kubernetes_events]
              encoding:
                codec: json
    "#}
}

fn kubernetes_events_leader_election_rbac(override_name: &str) -> String {
    formatdoc! {r#"
        apiVersion: rbac.authorization.k8s.io/v1
        kind: Role
        metadata:
          name: {override_name}-events
        rules:
          - apiGroups: ["events.k8s.io"]
            resources: ["events"]
            verbs: ["get", "list", "watch"]
          - apiGroups: ["coordination.k8s.io"]
            resources: ["leases"]
            verbs: ["get", "create", "update"]
        ---
        apiVersion: rbac.authorization.k8s.io/v1
        kind: RoleBinding
        metadata:
          name: {override_name}-events
        subjects:
          - kind: ServiceAccount
            name: {override_name}
        roleRef:
          apiGroup: rbac.authorization.k8s.io
          kind: Role
          name: {override_name}-events
    "#}
}

struct AppliedEvent {
    name: String,
    uid: String,
    resource_version: String,
}

async fn apply_test_event(
    namespace: &str,
    event_name: &str,
) -> Result<AppliedEvent, Box<dyn std::error::Error>> {
    let event_time = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
    let manifest = formatdoc! {r#"
        apiVersion: events.k8s.io/v1
        kind: Event
        metadata:
          name: {event_name}
          namespace: {namespace}
        eventTime: "{event_time}"
        action: Testing
        reportingController: vector.dev/e2e
        reportingInstance: {event_name}
        reason: {KUBERNETES_EVENTS_LEADER_ELECTION_REASON}
        regarding:
          apiVersion: v1
          kind: Pod
          name: leader-election-test
          namespace: {namespace}
        note: "{event_name}"
        type: Normal
    "#};

    let stdout = kubectl_stdin(&["apply", "-f", "-", "-o", "json"], manifest.as_bytes()).await?;
    let applied: serde_json::Value = serde_json::from_str(&stdout)?;
    let uid = applied["metadata"]["uid"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("applied event {event_name} is missing metadata.uid"))?
        .to_string();
    let resource_version = applied["metadata"]["resourceVersion"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("applied event {event_name} is missing metadata.resourceVersion"))?
        .to_string();

    Ok(AppliedEvent {
        name: event_name.to_string(),
        uid,
        resource_version,
    })
}

fn count_matching_event_logs(logs: &str, applied: &AppliedEvent) -> usize {
    logs.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|entry| {
            entry["event_uid"].as_str() == Some(applied.uid.as_str())
                && entry["event"]["metadata"]["resourceVersion"].as_str()
                    == Some(applied.resource_version.as_str())
        })
        .count()
}

fn assert_single_holder_emission(
    emissions: &BTreeMap<String, usize>,
    expected_holder: &str,
    applied: &AppliedEvent,
) -> Result<(), Box<dyn std::error::Error>> {
    let total: usize = emissions.values().sum();
    let holder_count = emissions.get(expected_holder).copied().unwrap_or(0);
    if total == 1 && holder_count == 1 {
        return Ok(());
    }
    Err(format!(
        "expected exactly 1 emission of event {} (uid={}, rv={}) from holder {expected_holder}, got {emissions:?}",
        applied.name, applied.uid, applied.resource_version
    )
    .into())
}

async fn wait_for_single_holder_emission(
    namespace: &str,
    pod_name_prefix: &str,
    expected_holder: &str,
    applied: &AppliedEvent,
) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(60);

    loop {
        let emissions = event_emissions_by_pod(namespace, pod_name_prefix, applied).await?;
        let total: usize = emissions.values().sum();
        if total > 0 {
            assert_single_holder_emission(&emissions, expected_holder, applied)?;
            break;
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for holder {expected_holder} to emit event {} (uid={}, rv={}), got {emissions:?}",
                applied.name, applied.uid, applied.resource_version
            )
            .into());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    // Re-check all replicas after a quiet window while both pods are still running to catch
    // late duplicates from a standby pod that should not be streaming.
    tokio::time::sleep(DUPLICATE_CHECK_WINDOW).await;
    let emissions = event_emissions_by_pod(namespace, pod_name_prefix, applied).await?;
    assert_single_holder_emission(&emissions, expected_holder, applied)
}

async fn event_emissions_by_pod(
    namespace: &str,
    pod_name_prefix: &str,
    applied: &AppliedEvent,
) -> Result<BTreeMap<String, usize>, Box<dyn std::error::Error>> {
    let pods = pods_with_prefix(namespace, pod_name_prefix).await?;
    let mut emissions = BTreeMap::new();
    for pod in pods {
        let output = kubectl(&["logs", "-n", namespace, &pod]).await?;
        let count = count_matching_event_logs(&output, applied);
        emissions.insert(pod, count);
    }
    Ok(emissions)
}

/// Fails as soon as any surviving replica emits the event, and passes once a quiet window
/// elapses with no emission from any of them.
async fn assert_no_emission(
    namespace: &str,
    pod_name_prefix: &str,
    applied: &AppliedEvent,
) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = Instant::now() + DUPLICATE_CHECK_WINDOW;

    loop {
        let emissions = event_emissions_by_pod(namespace, pod_name_prefix, applied).await?;
        if let Some((pod, count)) = emissions.iter().find(|(_, count)| **count > 0) {
            return Err(format!(
                "expected no emission of event {} (uid={}, rv={}) after failover, but pod {pod} emitted it {count} time(s); got {emissions:?}",
                applied.name, applied.uid, applied.resource_version
            )
            .into());
        }
        if Instant::now() >= deadline {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn wait_for_lease_checkpoints(
    namespace: &str,
    lease_name: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(60);

    loop {
        let output = kubectl(&["get", "lease", "-n", namespace, lease_name, "-o", "json"]).await?;
        let lease: serde_json::Value = serde_json::from_str(&output)?;
        let checkpoints = lease["metadata"]["annotations"]
            .get(KUBERNETES_EVENTS_CHECKPOINTS_ANNOTATION)
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty());

        if let Some(checkpoints) = checkpoints {
            return Ok(checkpoints.to_string());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for lease {lease_name} to carry the {KUBERNETES_EVENTS_CHECKPOINTS_ANNOTATION} annotation"
            )
            .into());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn wait_for_lease_holder(
    namespace: &str,
    lease_name: &str,
    previous_holder: Option<&str>,
) -> Result<String, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(60);

    loop {
        let holder = kubectl(&[
            "get",
            "lease",
            "-n",
            namespace,
            lease_name,
            "--ignore-not-found",
            "-o",
            "jsonpath={.spec.holderIdentity}",
        ])
        .await?
        .trim()
        .to_string();

        if !holder.is_empty() && previous_holder.is_none_or(|previous| previous != holder) {
            return Ok(holder);
        }
        if Instant::now() >= deadline {
            return Err(format!("timed out waiting for lease holder on {lease_name}").into());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn pods_with_prefix(
    namespace: &str,
    pod_name_prefix: &str,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let output = kubectl(&["get", "pods", "-n", namespace, "-o", "json"]).await?;
    let pods: serde_json::Value = serde_json::from_str(&output)?;
    let pods = pods["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|pod| pod["metadata"]["name"].as_str())
        .filter(|name| name.starts_with(pod_name_prefix))
        .map(ToString::to_string)
        .collect();

    Ok(pods)
}

async fn kubectl(args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let output = tokio::process::Command::new(kubectl_bin())
        .args(args)
        .output()
        .await?;

    if !output.status.success() {
        return Err(format!(
            "kubectl {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }

    Ok(String::from_utf8(output.stdout)?)
}

async fn kubectl_stdin(args: &[&str], stdin: &[u8]) -> Result<String, Box<dyn std::error::Error>> {
    let mut child = tokio::process::Command::new(kubectl_bin())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    child
        .stdin
        .take()
        .expect("stdin should be piped")
        .write_all(stdin)
        .await?;

    let output = child.wait_with_output().await?;
    if !output.status.success() {
        return Err(format!(
            "kubectl {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }

    Ok(String::from_utf8(output.stdout)?)
}

fn kubectl_bin() -> String {
    std::env::var("VECTOR_TEST_KUBECTL").unwrap_or_else(|_| "kubectl".to_string())
}
