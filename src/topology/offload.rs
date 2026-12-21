use std::{
    future::poll_fn,
    pin::Pin,
    task::{Context, Poll},
};

use tokio::task::{JoinError, JoinHandle};
use vector_lib::cpu_time::spawn_timed;

/// Work moved off a component's task so that the component can keep going, e.g. a transform
/// sending its output while it processes its next input.
///
/// The work is aborted when this is dropped, as it would be if it ran on the component's task.
pub(super) struct Offloaded<T>(JoinHandle<T>);

impl<T: Send + 'static> Offloaded<T> {
    /// Spawns `future`, then yields so that it can run in parallel with the calling task.
    ///
    /// Tokio puts a task spawned from a worker in that worker's LIFO slot, which other workers
    /// can't steal, so the spawned task would only run once the caller yields. Waking the caller
    /// before yielding makes Tokio requeue it on the worker's stealable run queue and notify an
    /// idle worker, which can then take it over. `tokio::task::yield_now` doesn't do that: it
    /// defers the wake until the worker is idle.
    pub(super) async fn spawn(future: impl Future<Output = T> + Send + 'static) -> Self {
        let handle = spawn_timed(future);
        let mut yielded = false;
        poll_fn(|cx| {
            if yielded {
                Poll::Ready(())
            } else {
                yielded = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await;
        Self(handle)
    }
}

impl<T> Future for Offloaded<T> {
    type Output = Result<T, JoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}

impl<T> Drop for Offloaded<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };

    use super::Offloaded;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn offloaded_work_runs_while_caller_is_busy() {
        // Runs on a worker, unlike the test body, so that the spawn lands in that worker's LIFO
        // slot.
        tokio::spawn(async {
            let ran = Arc::new(AtomicBool::new(false));
            let offloaded = Offloaded::spawn({
                let ran = Arc::clone(&ran);
                async move { ran.store(true, Ordering::Release) }
            })
            .await;

            // Busy without yielding, like a transform.
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ran.load(Ordering::Acquire) {
                assert!(
                    Instant::now() < deadline,
                    "offloaded work didn't run while the caller was busy"
                );
                std::hint::spin_loop();
            }
            offloaded.await.unwrap();
        })
        .await
        .unwrap();
    }
}
