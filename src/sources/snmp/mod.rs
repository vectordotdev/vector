//! The `snmp` source polls SNMP agents and emits the values it collects as metrics.

use std::time::Duration;

use futures::{FutureExt as _, future::try_join_all};
use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at};
use vector_lib::{EstimatedJsonEncodedSizeOf, internal_event::emit, source_sender::SendResult};

use crate::{
    SourceSender,
    config::SourceContext,
    event::metric::Metric,
    internal_events::{
        CollectionCompleted, EndpointBytesReceived, SnmpEventsReceived, SnmpRequestError,
        SnmpValueError, StreamClosedError,
    },
    shutdown::ShutdownSignal,
    sources::{Source, source_with_error},
};

mod address;
mod config;
mod convert;
mod poller;
mod transport;

pub use config::SnmpConfig;
use poller::{Agent, PollPlan};

fn run(agents: Vec<Agent>, plan: PollPlan, interval: Duration, cx: SourceContext) -> Source {
    let SourceContext { shutdown, out, .. } = cx;
    source_with_error(async move {
        // Every agent is polled on its own timer, so a slow or unreachable agent delays neither the
        // results nor the next poll of the others.
        let polls = agents
            .into_iter()
            .map(|agent| poll_agent(agent, &plan, interval, shutdown.clone(), out.clone()));
        try_join_all(polls).await.map(|_| ())
    })
}

/// Polls one agent at every interval until shutdown.
async fn poll_agent(
    mut agent: Agent,
    plan: &PollPlan,
    interval: Duration,
    mut shutdown: ShutdownSignal,
    mut out: SourceSender,
) -> SendResult {
    let mut timer = poll_timer(interval);
    loop {
        let start = std::time::Instant::now();
        // A poll can take several timeouts and retries, so shutdown must interrupt it.
        let metrics = tokio::select! {
            metrics = collect(&mut agent, plan) => metrics,
            _ = &mut shutdown => return Ok(()),
        };
        let count = metrics.len();
        if let Err(error) = out.send_batch(metrics).await {
            emit(StreamClosedError { count });
            return Err(error);
        }
        emit(CollectionCompleted {
            start,
            end: std::time::Instant::now(),
        });

        tokio::select! {
            () = next_poll(&mut timer) => {}
            _ = &mut shutdown => return Ok(()),
        }
    }
}

/// Creates the poll timer. Its first tick is due one interval from now.
fn poll_timer(interval: Duration) -> Interval {
    let mut timer = interval_at(Instant::now() + interval, interval);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    timer
}

/// Waits for the next multiple of the poll interval.
///
/// When a poll runs past its interval, the timer still has one overdue tick that fires right away.
/// That tick is discarded, so polls stay aligned to the interval and never run back to back.
async fn next_poll(timer: &mut Interval) {
    timer.tick().now_or_never();
    timer.tick().await;
}

async fn collect(agent: &mut Agent, plan: &PollPlan) -> Vec<Metric> {
    let outcome = agent.poll(plan).await;
    let endpoint = agent.endpoint.as_str();

    for error in outcome.request_errors {
        emit(SnmpRequestError {
            error: &error,
            endpoint,
        });
    }
    for error in outcome.value_errors {
        emit(SnmpValueError {
            field: &error.field,
            reason: &error.reason,
            endpoint,
        });
    }
    if outcome.bytes > 0 {
        emit(EndpointBytesReceived {
            byte_size: outcome.bytes,
            protocol: "udp",
            endpoint,
        });
    }

    let metrics = outcome.metrics;
    emit(SnmpEventsReceived {
        count: metrics.len(),
        byte_size: metrics.estimated_json_encoded_size_of(),
        endpoint,
    });
    metrics
}

#[cfg(all(test, feature = "snmp-integration-tests"))]
mod integration_tests;
#[cfg(test)]
mod tests;
