//! Receipt-scoped visibility renewal. It never acknowledges an event.
use std::{future::Future, time::Duration};

use aws_sdk_sqs::{Client, types::ChangeMessageVisibilityBatchRequestEntry};
use tokio::{task::JoinHandle, time::Instant};
use vector_lib::internal_event::emit;

use crate::internal_events::SqsVisibilityRenewalError;

const MAX_RECEIPT_LIFETIME: Duration = Duration::from_hours(12);
// Leave room for the request to reach AWS near the lifetime limit.
const DEADLINE_MARGIN: Duration = Duration::from_secs(10);
const MAX_REQUEST_DURATION: Duration = Duration::from_secs(5);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(1);
const MIN_RETRY_DELAY: Duration = Duration::from_millis(10);

#[derive(Debug)]
pub(super) struct VisibilityRenewal(JoinHandle<()>);

impl Drop for VisibilityRenewal {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl VisibilityRenewal {
    pub(super) fn start(
        client: Client,
        queue_url: String,
        receipts: Vec<String>,
        visibility_secs: u32,
        received_at: Instant,
    ) -> Self {
        let receipt_count = receipts.len();
        Self(crate::spawn_in_current_span(renew_until_finalized(
            visibility_secs,
            received_at,
            move |seconds| {
                let mut request = client
                    .change_message_visibility_batch()
                    .queue_url(&queue_url);
                for (id, receipt) in receipts.iter().enumerate() {
                    request = request.entries(
                        ChangeMessageVisibilityBatchRequestEntry::builder()
                            .id(id.to_string())
                            .receipt_handle(receipt)
                            .visibility_timeout(
                                i32::try_from(seconds).expect("bounded SQS timeout"),
                            )
                            .build()
                            .expect("all required builder parameters specified"),
                    );
                }
                async move {
                    match request.send().await {
                        Ok(response) => {
                            // Batch APIs can return HTTP 200 with failed entries.
                            // Never log receipt handles or message contents.
                            for failure in response.failed() {
                                emit(SqsVisibilityRenewalError {
                                    code: failure.code(),
                                });
                            }
                            let complete = response.successful().len() == receipt_count;
                            if !complete && response.failed().is_empty() {
                                emit(SqsVisibilityRenewalError {
                                    code: "IncompleteBatchResponse",
                                });
                            }
                            complete && response.failed().is_empty()
                        }
                        Err(error) => {
                            let code = error
                                .as_service_error()
                                .and_then(|error| error.meta().code())
                                .unwrap_or("TransportError");
                            emit(SqsVisibilityRenewalError { code });
                            false
                        }
                    }
                }
            },
        )))
    }
}

fn renewal_seconds(configured: u32, received_at: Instant, now: Instant) -> Option<u32> {
    let remaining = MAX_RECEIPT_LIFETIME
        .checked_sub(now.saturating_duration_since(received_at) + DEADLINE_MARGIN)?
        .as_secs();
    let seconds = u64::from(configured).min(remaining);
    (seconds > 0).then(|| u32::try_from(seconds).expect("bounded SQS lifetime"))
}

async fn renew_until_finalized<F, Fut>(visibility_secs: u32, received_at: Instant, mut renew: F)
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = bool>,
{
    let window = Duration::from_secs(u64::from(visibility_secs));
    let mut lease_until = received_at + window;
    let mut next = received_at + window / 2;
    loop {
        tokio::time::sleep_until(next).await;
        let requested_at = Instant::now();
        let Some(seconds) = renewal_seconds(visibility_secs, received_at, requested_at) else {
            emit(SqsVisibilityRenewalError {
                code: "ReceiptLifetimeExceeded",
            });
            return;
        };
        // Leave time for another attempt within the last confirmed lease. If that
        // lease is already exhausted, keep trying with a bounded request budget.
        let remaining = lease_until.saturating_duration_since(requested_at);
        let budget = if remaining > MIN_RETRY_DELAY {
            remaining / 2
        } else {
            window / 4
        }
        .min(MAX_REQUEST_DURATION);
        let renewed = if let Ok(renewed) = tokio::time::timeout(budget, renew(seconds)).await {
            renewed
        } else {
            emit(SqsVisibilityRenewalError {
                code: "RequestTimeout",
            });
            false
        };
        let now = Instant::now();
        if renewed {
            // Conservatively measure from request start, not response completion.
            // Partial success does not advance this batch-wide lower bound: retry
            // the whole batch so failed entries retain the earlier deadline.
            lease_until = requested_at + Duration::from_secs(u64::from(seconds));
            next = now + lease_until.saturating_duration_since(now) / 2;
        } else {
            let remaining = lease_until.saturating_duration_since(now);
            let delay = if remaining > MIN_RETRY_DELAY {
                (remaining / 4).clamp(MIN_RETRY_DELAY, MAX_RETRY_DELAY)
            } else {
                // Keep retries bounded without outwaiting short visibility windows.
                MAX_RETRY_DELAY.min(window / 4)
            };
            next = now + delay;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[test]
    fn caps_each_extension_at_original_receipt_deadline() {
        let start = Instant::now();
        assert_eq!(renewal_seconds(300, start, start), Some(300));
        assert_eq!(renewal_seconds(43200, start, start), Some(43190));
        assert_eq!(
            renewal_seconds(300, start, start + Duration::from_secs(43185)),
            Some(5)
        );
        assert_eq!(
            renewal_seconds(300, start, start + Duration::from_secs(43190)),
            None
        );
        assert_eq!(
            renewal_seconds(300, start, start + Duration::from_secs(50000)),
            None
        );
    }

    #[tokio::test(start_paused = true)]
    async fn renews_repeatedly_and_cancellation_stops_it() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&calls);
        let guard = VisibilityRenewal(tokio::spawn(renew_until_finalized(
            2,
            Instant::now(),
            move |seconds| {
                observed.lock().unwrap().push(seconds);
                std::future::ready(true)
            },
        )));
        tokio::task::yield_now().await;
        for _ in 0..4 {
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
        }
        assert_eq!(*calls.lock().unwrap(), vec![2; 4]);
        drop(guard);
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        assert_eq!(calls.lock().unwrap().len(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn stops_at_receipt_lifetime_limit() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&calls);
        let received_at = Instant::now() - Duration::from_secs(43189);
        renew_until_finalized(2, received_at, move |seconds| {
            observed.lock().unwrap().push(seconds);
            std::future::ready(true)
        })
        .await;
        assert_eq!(*calls.lock().unwrap(), vec![1]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_request_does_not_stop_future_renewals() {
        let calls = Arc::new(Mutex::new(0));
        let observed = Arc::clone(&calls);
        let guard = VisibilityRenewal(tokio::spawn(renew_until_finalized(
            2,
            Instant::now(),
            move |_| {
                *observed.lock().unwrap() += 1;
                std::future::pending::<bool>()
            },
        )));
        tokio::task::yield_now().await;
        for _ in 0..8 {
            tokio::time::advance(Duration::from_millis(500)).await;
            tokio::task::yield_now().await;
        }
        assert!(*calls.lock().unwrap() >= 2);
        drop(guard);
    }

    #[rstest::rstest]
    #[case::immediate_failure(Some(Duration::ZERO))]
    #[case::delayed_failure(Some(Duration::from_secs(2)))]
    #[case::request_timeout(None)]
    #[tokio::test(start_paused = true)]
    async fn retries_before_the_last_confirmed_lease_expires(
        #[case] fail_after: Option<Duration>,
        #[values(1, 2)] fail_on: usize,
    ) {
        let (attempts, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let mut count = 0;
        let guard = VisibilityRenewal(tokio::spawn(renew_until_finalized(
            30,
            Instant::now(),
            move |_| {
                count += 1;
                attempts.send((count, Instant::now())).unwrap();
                let fail = count == fail_on;
                async move {
                    if fail {
                        if let Some(delay) = fail_after {
                            tokio::time::sleep(delay).await;
                            false
                        } else {
                            std::future::pending().await
                        }
                    } else {
                        true
                    }
                }
            },
        )));
        let failed_at = loop {
            let (attempt, at) = observed.recv().await.unwrap();
            if attempt == fail_on {
                break at;
            }
        };
        // The failure occurs halfway through either the initial lease or a
        // successfully renewed lease. It must not move that lease's deadline.
        let (_, retried_at) = observed.recv().await.unwrap();
        assert!(retried_at > failed_at);
        assert!(retried_at < failed_at + Duration::from_secs(15));
        let (_, normal_at) = observed.recv().await.unwrap();
        assert_eq!(normal_at - retried_at, Duration::from_secs(15));
        drop(guard);
    }

    #[rstest::rstest]
    #[case::immediate_failure(Some(Duration::ZERO))]
    #[case::delayed_failure(Some(Duration::from_millis(50)))]
    #[case::request_timeout(None)]
    #[tokio::test(start_paused = true)]
    async fn short_window_retries_after_a_long_poll(#[case] fail_after: Option<Duration>) {
        let (attempts, mut observed) = tokio::sync::mpsc::unbounded_channel();
        // A message arrives at the end of a long poll. The conservative receive
        // timestamp predates its actual one-second visibility lease.
        let arrived_at = Instant::now();
        let mut first = true;
        let guard = VisibilityRenewal(tokio::spawn(renew_until_finalized(
            1,
            arrived_at - Duration::from_secs(20),
            move |_| {
                attempts.send(Instant::now()).unwrap();
                let fail = std::mem::take(&mut first);
                async move {
                    if fail {
                        if let Some(delay) = fail_after {
                            tokio::time::sleep(delay).await;
                            false
                        } else {
                            std::future::pending().await
                        }
                    } else {
                        true
                    }
                }
            },
        )));
        let first_at = observed.recv().await.unwrap();
        let retry_at = observed.recv().await.unwrap();
        assert_eq!(first_at, arrived_at);
        assert!(retry_at > first_at);
        assert!(retry_at < arrived_at + Duration::from_secs(1));
        let normal_at = observed.recv().await.unwrap();
        assert_eq!(normal_at - retry_at, Duration::from_millis(500));
        drop(guard);
    }

    #[tokio::test(start_paused = true)]
    async fn persistent_failures_do_not_spin_after_lease_expiry() {
        let calls = Arc::new(Mutex::new(0));
        let observed = Arc::clone(&calls);
        let guard = VisibilityRenewal(tokio::spawn(renew_until_finalized(
            30,
            Instant::now(),
            move |_| {
                *observed.lock().unwrap() += 1;
                std::future::ready(false)
            },
        )));
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!((2..100).contains(&*calls.lock().unwrap()));
        drop(guard);
    }
}
