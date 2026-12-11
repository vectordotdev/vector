//! The standard `grpc.health.v1.Health` service that gRPC sources serve beside their data services.

use tonic::{server::NamedService, service::RoutesBuilder};
use tonic_health::{
    ServingStatus,
    pb::health_server::HealthServer,
    server::{HealthReporter, HealthService, health_reporter},
};

use crate::shutdown::ShutdownSignal;

// Taken from the generated service rather than written out so it cannot drift.
const HEALTH_SERVICE_NAME: &str = <HealthServer<HealthService> as NamedService>::NAME;

// The reporter reports the health of the whole server under the empty service name, which is the
// name a probe sends unless it is told otherwise.
const SERVER: &str = "";

/// Returns whether a request path belongs to the health service, for example
/// `/grpc.health.v1.Health/Check`.
pub(crate) fn is_health_check(path: &str) -> bool {
    path.strip_prefix('/')
        .and_then(|path| path.strip_prefix(HEALTH_SERVICE_NAME))
        .is_some_and(|method| method.starts_with('/'))
}

/// Returns a route builder that serves the health service and reports each of `service_names` as
/// serving.
///
/// This starts a task that waits for `shutdown`, so call it after the last fallible step of the
/// build. Otherwise a failed build leaves the task behind.
///
/// When `shutdown` starts, the task marks every service as not serving and then removes it. The
/// removal ends each open `Watch` stream, because the server waits for open streams before it
/// completes a graceful shutdown. After the removal, a `Check` during the drain gets `NOT_FOUND`
/// instead of `NOT_SERVING`. A probe fails on both.
pub(crate) async fn health_routes(
    service_names: &[&'static str],
    shutdown: ShutdownSignal,
) -> RoutesBuilder {
    let (reporter, health_service) = health_reporter();
    for name in service_names {
        reporter
            .set_service_status(*name, ServingStatus::Serving)
            .await;
    }

    let names = std::iter::once(SERVER)
        .chain(service_names.iter().copied())
        .collect();
    tokio::spawn(end_on_shutdown(reporter, names, shutdown));

    let mut builder = RoutesBuilder::default();
    builder.add_service(health_service);
    builder
}

async fn end_on_shutdown(
    mut reporter: HealthReporter,
    names: Vec<&'static str>,
    shutdown: ShutdownSignal,
) {
    // The source stays alive while any copy of its shutdown token exists, so release this copy
    // at once and let the server hold the source open until it finishes.
    drop(shutdown.await);

    for name in &names {
        reporter
            .set_service_status(*name, ServingStatus::NotServing)
            .await;
    }
    for name in &names {
        reporter.clear_service_status(name).await;
    }
}
