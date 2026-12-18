use std::sync::Arc;
use vector_lib::internal_event::emit;

use futures_util::FutureExt as _;
use tokio::sync::{Mutex, MutexGuard};
use vector_lib::extra_context::ExtraContext;

#[cfg(feature = "api")]
use crate::api;
use crate::{
    config,
    internal_events::{VectorRecoveryError, VectorReloadError, VectorReloaded},
    signal::ShutdownError,
    topology::{ReloadError, RunningTopology},
};

#[derive(Clone, Debug)]
pub struct SharedTopologyController(Arc<Mutex<TopologyController>>);

impl SharedTopologyController {
    #[must_use]
    pub fn new(inner: TopologyController) -> Self {
        Self(Arc::new(Mutex::new(inner)))
    }

    pub fn blocking_lock(&self) -> MutexGuard<'_, TopologyController> {
        self.0.blocking_lock()
    }

    pub async fn lock(&self) -> MutexGuard<'_, TopologyController> {
        self.0.lock().await
    }

    /// Unwraps the controller when no other shared handles remain.
    ///
    /// # Errors
    ///
    /// Returns this handle if another handle still shares the controller.
    pub fn try_into_inner(self) -> Result<Mutex<TopologyController>, Self> {
        Arc::try_unwrap(self.0).map_err(Self)
    }
}

pub struct TopologyController {
    pub topology: RunningTopology,
    pub config_paths: Vec<config::ConfigPath>,
    pub require_healthy: Option<bool>,
    #[cfg(feature = "api")]
    pub api_server: Option<api::GrpcServer>,
    pub extra_context: ExtraContext,
}

impl std::fmt::Debug for TopologyController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TopologyController")
            .field("config_paths", &self.config_paths)
            .field("require_healthy", &self.require_healthy)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub enum ReloadOutcome {
    MissingApiKey,
    /// Carries the diff applied by the reload.
    Success(Box<config::ConfigDiff>),
    RolledBack,
    FatalError(ShutdownError),
}

impl TopologyController {
    pub async fn reload(&mut self, mut new_config: config::Config) -> ReloadOutcome {
        new_config
            .healthchecks
            .set_require_healthy(self.require_healthy);

        // Start the api server or disable it, if necessary
        #[cfg(feature = "api")]
        if !new_config.api.enabled {
            if let Some(server) = self.api_server.take() {
                debug!("Stopping gRPC API server.");
                drop(server);
            }
        } else if self.api_server.is_none() {
            debug!("Starting gRPC API server.");

            match api::GrpcServer::start(self.topology.config(), self.topology.watch()).await {
                Ok(api_server) => {
                    let addr = api_server.addr();
                    info!(
                        message = "GRPC API server started.",
                        addr = %addr,
                    );
                    self.api_server = Some(api_server);
                }
                Err(error) => {
                    let error_string = error.to_string();
                    error!(
                        message = "An error occurred that Vector couldn't handle.",
                        error = %error_string,
                        internal_log_rate_limit = false,
                    );
                    // Fail fast when API is explicitly enabled but fails to start
                    // This ensures users don't run with a broken configuration thinking top/tap will work
                    return ReloadOutcome::FatalError(ShutdownError::ApiFailed {
                        error: error_string,
                    });
                }
            }
        }

        match self
            .topology
            .reload_config_and_respawn(new_config, self.extra_context.clone())
            .await
        {
            Ok(diff) => {
                emit(VectorReloaded {
                    config_paths: &self.config_paths,
                });
                ReloadOutcome::Success(Box::new(diff))
            }
            Err(ReloadError::GlobalOptionsChanged { changed_fields }) => {
                error!(
                    message = "Config reload rejected due to non-reloadable global options.",
                    changed_fields = %changed_fields.join(", "),
                    internal_log_rate_limit = false,
                );
                emit(VectorReloadError {
                    reason: "global_options_changed",
                });
                ReloadOutcome::RolledBack
            }
            Err(ReloadError::GlobalDiffFailed { source }) => {
                error!(
                    message = "Config reload rejected because computing global diff failed.",
                    error = %source,
                    internal_log_rate_limit = false,
                );
                emit(VectorReloadError {
                    reason: "global_diff_failed",
                });
                ReloadOutcome::RolledBack
            }
            Err(error @ ReloadError::DiskBufferWritersBusy { .. }) => {
                warn!(%error, "Config reload rejected to preserve pending disk buffer writes. If a removed sink's buffer is full, restore its ability to deliver events before retrying.");
                emit(VectorReloadError {
                    reason: "disk_buffer_writers_busy",
                });
                ReloadOutcome::RolledBack
            }
            Err(ReloadError::TopologyBuildFailed) => {
                emit(VectorReloadError {
                    reason: "topology_build_failed",
                });
                ReloadOutcome::RolledBack
            }
            Err(ReloadError::FailedToRestore) => {
                emit(VectorReloadError {
                    reason: "restore_failed",
                });
                emit(VectorRecoveryError);
                ReloadOutcome::FatalError(ShutdownError::ReloadFailedToRestore)
            }
        }
    }

    /// Stops the topology. Returns `true` if every component finished on its own before the
    /// graceful shutdown deadline, or `false` if any component had to be forcefully killed.
    #[cfg_attr(not(feature = "api"), allow(unused_mut))]
    pub async fn stop(mut self) -> bool {
        // Phase 1: Mark the gRPC API as unavailable so that external probes
        // (e.g. Kubernetes readiness) fail early and stop routing traffic
        // to this instance.
        #[cfg(feature = "api")]
        if let Some(server) = self.api_server.as_mut() {
            server.set_not_serving().await;
        }

        // Phase 2: Drain the topology -- shuts down sources, waits for
        // in-flight events to flush through transforms and sinks.
        self.topology.stop().await
    }

    // The `sources_finished` method on `RunningTopology` only considers sources that are currently
    // running at the time the method is called. This presents a problem when the set of running
    // sources can change while we are waiting on the resulting future to resolve.
    //
    // This function resolves that issue by waiting in two stages. The first is the usual asynchronous
    // wait for the future to complete. When it does, we know that all of the sources that existed when
    // the future was built have finished, but we don't know if that's because they were replaced as
    // part of a reload (in which case we don't want to return yet). To differentiate, we acquire the
    // lock on the topology, create a new future, and check whether it resolves immediately or not. If
    // it does resolve, we know all sources are truly finished because we held the lock during the
    // check, preventing anyone else from adding new sources. If it does not resolve, that indicates
    // that new sources have been added since our original call and we should start the process over to
    // continue waiting.
    pub async fn sources_finished(mutex: SharedTopologyController) {
        loop {
            // Do an initial async wait while the topology is running, making sure not the hold the
            // mutex lock while we wait on sources to finish.
            let initial = {
                let tc = mutex.lock().await;
                tc.topology.sources_finished()
            };
            initial.await;

            // Once the initial signal is tripped, hold lock on the topology while checking again. This
            // ensures that no other task is adding new sources.
            let top = mutex.lock().await;
            if top.topology.sources_finished().now_or_never().is_some() {
                return;
            }
        }
    }
}
