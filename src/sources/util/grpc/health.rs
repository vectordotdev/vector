//! The standard `grpc.health.v1.Health` service that gRPC sources serve beside their data services.

use std::{
    sync::Arc,
    task::{Context, Poll},
};

use tokio::task::JoinHandle;
use tonic::{server::NamedService, service::RoutesBuilder};
use tonic_health::{
    ServingStatus,
    pb::health_server::HealthServer,
    server::{HealthReporter, HealthService, health_reporter},
};
use tower::Service;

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
/// A task waits for `shutdown`. Then it marks every service as not serving and removes it. The
/// removal ends each open `Watch` stream, because the server waits for open streams before it
/// completes a graceful shutdown. After the removal, a `Check` during the drain gets `NOT_FOUND`
/// instead of `NOT_SERVING`. A probe fails on both.
///
/// The routes own the task, so the task stops when the server drops them. A build that fails or a
/// server that exits early leaves no task to hold the shutdown token of the source.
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
    let task = tokio::spawn(end_on_shutdown(reporter, names, shutdown));

    let mut builder = RoutesBuilder::default();
    builder.add_service(OwnedTask {
        inner: health_service,
        _task: Arc::new(AbortOnDrop(task)),
    });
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

/// A service that keeps a task alive while any clone of the service exists.
#[derive(Clone)]
struct OwnedTask<S> {
    inner: S,
    _task: Arc<AbortOnDrop>,
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<S: NamedService> NamedService for OwnedTask<S> {
    const NAME: &'static str = S::NAME;
}

impl<S: Service<R>, R> Service<R> for OwnedTask<S> {
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: R) -> Self::Future {
        self.inner.call(request)
    }
}
