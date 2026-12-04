//! Receipt-scoped visibility renewal. It never acknowledges an event.
use std::{future::Future, time::Duration};

use aws_sdk_sqs::{Client, types::ChangeMessageVisibilityBatchRequestEntry};
use tokio::{task::JoinHandle, time::Instant};
use vector_lib::internal_event::emit;

use crate::internal_events::SqsVisibilityRenewalError;

const MAX_RECEIPT_LIFETIME: Duration = Duration::from_hours(12);
// Leave room for the request to reach AWS near the lifetime limit.
const DEADLINE_MARGIN: Duration = Duration::from_secs(10);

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
                        }
                        Err(error) => {
                            let code = error
                                .as_service_error()
                                .and_then(|error| error.meta().code())
                                .unwrap_or("TransportError");
                            emit(SqsVisibilityRenewalError { code });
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
    Fut: Future<Output = ()>,
{
    let period = Duration::from_secs(u64::from(visibility_secs)) / 2;
    let mut next = received_at + period;
    loop {
        tokio::time::sleep_until(next).await;
        let Some(seconds) = renewal_seconds(visibility_secs, received_at, Instant::now()) else {
            emit(SqsVisibilityRenewalError {
                code: "ReceiptLifetimeExceeded",
            });
            return;
        };
        // Do not let slow SDK retries consume the entire remaining lease.
        let interval = period.min(Duration::from_secs(u64::from(seconds)) / 2);
        if tokio::time::timeout(interval.min(Duration::from_secs(10)) / 2, renew(seconds))
            .await
            .is_err()
        {
            emit(SqsVisibilityRenewalError {
                code: "RequestTimeout",
            });
        }
        next = Instant::now() + interval;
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
                std::future::ready(())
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
            std::future::ready(())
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
                std::future::pending::<()>()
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
}
