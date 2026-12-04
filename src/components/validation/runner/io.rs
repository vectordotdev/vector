use std::convert::Infallible;

use http::{Request, Response};
use tokio::{pin, select, sync::mpsc};
use tonic::{
    Status,
    body::Body as TonicBody,
    server::NamedService,
    transport::{Channel, Endpoint},
};
use tower::Service;
use vector_lib::{event::Event, shutdown::ShutdownSignal, tls::MaybeTlsSettings};

use crate::{
    components::validation::{
        TestEvent,
        sync::{Configuring, TaskCoordinator},
        util::GrpcAddress,
    },
    proto::vector::{
        Client as VectorClient, HealthCheckRequest, HealthCheckResponse, PushEventsRequest,
        PushEventsResponse, Server as VectorServer, Service as VectorService, ServingStatus,
    },
    sources::util::grpc::{GrpcKeepaliveConfig, run_grpc_server},
};

#[derive(Clone)]
pub(super) struct EventForwardService {
    tx: mpsc::Sender<Vec<Event>>,
}

impl From<mpsc::Sender<Vec<Event>>> for EventForwardService {
    fn from(tx: mpsc::Sender<Vec<Event>>) -> Self {
        Self { tx }
    }
}

#[tonic::async_trait]
impl VectorService for EventForwardService {
    async fn push_events(
        &self,
        request: tonic::Request<PushEventsRequest>,
    ) -> Result<tonic::Response<PushEventsResponse>, Status> {
        let events = request
            .into_inner()
            .events
            .into_iter()
            .map(|wrapper| {
                Event::try_from(wrapper).expect("validation events are encoded by Vector")
            })
            .collect();

        self.tx
            .send(events)
            .await
            .expect("event forward rx should not close first");

        Ok(tonic::Response::new(PushEventsResponse {}))
    }

    async fn health_check(
        &self,
        _: tonic::Request<HealthCheckRequest>,
    ) -> Result<tonic::Response<HealthCheckResponse>, Status> {
        let message = HealthCheckResponse {
            status: ServingStatus::Serving.into(),
        };

        Ok(tonic::Response::new(message))
    }
}

pub(super) struct InputEdge {
    #[allow(dead_code)]
    client: VectorClient<Channel>,
}

pub(super) struct OutputEdge {
    listen_addr: GrpcAddress,
    service: VectorServer<EventForwardService>,
    rx: mpsc::Receiver<Vec<Event>>,
}

impl InputEdge {
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::needless_pass_by_value,
        reason = "Preserve ownership and drop timing"
    )]
    pub(super) fn from_address(address: GrpcAddress) -> Self {
        let channel = Endpoint::from(address.as_uri()).connect_lazy();
        Self {
            client: VectorClient::new(channel),
        }
    }

    pub(super) fn spawn_input_client(
        self,
        task_coordinator: &TaskCoordinator<Configuring>,
    ) -> mpsc::Sender<TestEvent> {
        let (tx, mut rx) = mpsc::channel::<TestEvent>(1024);
        let started = task_coordinator.track_started();
        let completed = task_coordinator.track_completed();

        crate::spawn_in_current_span(async move {
            let mut client = self.client;

            started.mark_as_done();

            while let Some(test_event) = rx.recv().await {
                let request = PushEventsRequest {
                    events: vec![test_event.into_event().into()],
                };

                if let Err(e) = client.push_events(request).await {
                    error!(error = ?e, "Failed to send input event to controlled input edge.");
                }
            }

            completed.mark_as_done();
        });

        tx
    }
}

impl OutputEdge {
    pub(super) fn from_address(listen_addr: GrpcAddress) -> Self {
        let (tx, rx) = mpsc::channel(1024);

        Self {
            listen_addr,
            service: VectorServer::new(EventForwardService::from(tx)),
            rx,
        }
    }

    pub(super) fn spawn_output_server(
        self,
        task_coordinator: &TaskCoordinator<Configuring>,
    ) -> mpsc::Receiver<Vec<Event>> {
        spawn_grpc_server(self.listen_addr, self.service, task_coordinator);
        self.rx
    }
}

pub(super) fn spawn_grpc_server<S>(
    listen_addr: GrpcAddress,
    service: S,
    task_coordinator: &TaskCoordinator<Configuring>,
) where
    S: Service<Request<TonicBody>, Response = Response<TonicBody>, Error = Infallible>
        + NamedService
        + Clone
        + Send
        + Sync
        + 'static,
    S::Future: Send + 'static,
{
    let started = task_coordinator.track_started();
    let completed = task_coordinator.track_completed();
    let mut shutdown_handle = task_coordinator.register_for_shutdown();

    crate::spawn_in_current_span(async move {
        started.mark_as_done();

        let (trigger_shutdown, shutdown_signal, _) = ShutdownSignal::new_wired();
        let mut trigger_shutdown = Some(trigger_shutdown);
        let tls_settings = MaybeTlsSettings::from_config(None, true)
            .expect("should not fail to get empty TLS settings");

        let server = run_grpc_server(
            listen_addr.as_socket_addr(),
            tls_settings,
            None,
            service,
            GrpcKeepaliveConfig::default(),
            shutdown_signal,
        );
        pin!(server);

        loop {
            select! {
                // Propagate our shutdown signal to the shutdown signal that `run_grpc_server` needs.
                () = shutdown_handle.wait(), if trigger_shutdown.is_some() => {
                    trigger_shutdown.take().unwrap().cancel();
                },
                // TODO: Should we check the return value here to see if its an `Err`?
                _ = &mut server => break,
            }
        }

        completed.mark_as_done();
    });
}

pub struct ControlledEdges {
    pub input: Option<mpsc::Sender<TestEvent>>,
    pub output: Option<mpsc::Receiver<Vec<Event>>>,
}
