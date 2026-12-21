use std::{
    collections::HashSet,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use chrono::{DateTime, Utc};
use tokio::{
    sync::{Mutex as AsyncMutex, watch},
    time::{Instant, sleep_until},
};
use vector_lib::sensitive_string::SensitiveString;

use super::SecretBackends;
use crate::signal;

const MAX_REFRESH_LEAD: Duration = Duration::from_secs(300);
const RETRY_DELAY: Duration = Duration::from_secs(5);

pub(crate) struct SecretValue {
    pub value: SensitiveString,
    pub refresh_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
}

impl From<String> for SecretValue {
    fn from(value: String) -> Self {
        Self {
            value: value.into(),
            refresh_at: None,
            expires_at: None,
        }
    }
}

#[derive(Clone, Debug)]
struct Snapshot<T> {
    value: T,
    refresh_at: Option<Instant>,
    expires_at: Option<Instant>,
}

impl<T> Snapshot<T> {
    fn prepare(
        secret: &SecretValue,
        prepare: fn(&SensitiveString) -> crate::Result<T>,
    ) -> crate::Result<Self> {
        let now = Instant::now();
        let utc_now = Utc::now();
        let deadline = |time: DateTime<Utc>| {
            now.checked_add((time - utc_now).to_std().unwrap_or_default())
                .ok_or("Secret deadline is out of range")
        };
        let expires_at = secret.expires_at.map(deadline).transpose()?;
        let refresh_at = secret
            .refresh_at
            .map(deadline)
            .transpose()?
            .filter(|refresh| expires_at.is_none_or(|expiry| *refresh < expiry))
            .or_else(|| {
                expires_at.map(|expiry| {
                    expiry - MAX_REFRESH_LEAD.min(expiry.saturating_duration_since(now) / 10)
                })
            });
        Ok(Self {
            value: prepare(&secret.value)?,
            refresh_at,
            expires_at,
        })
    }

    fn usable(&self) -> bool {
        self.expires_at.is_none_or(|expiry| Instant::now() < expiry)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RefreshableSecret<T>(Arc<RefreshState<T>>);

impl<T> PartialEq for RefreshableSecret<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Debug)]
struct RefreshState<T> {
    backend: Arc<AsyncMutex<SecretBackends>>,
    key: String,
    signals: signal::SignalTx,
    initial: Snapshot<T>,
    prepare: fn(&SensitiveString) -> crate::Result<T>,
    subscribers: Mutex<Weak<watch::Receiver<Snapshot<T>>>>,
}

#[derive(Clone, Debug)]
pub(crate) struct SecretSubscription<T>(Arc<watch::Receiver<Snapshot<T>>>);

impl<T: Clone + Send + Sync + 'static> RefreshableSecret<T> {
    pub(crate) fn new(
        backend: Arc<AsyncMutex<SecretBackends>>,
        key: String,
        signals: signal::SignalTx,
        initial: &SecretValue,
        prepare: fn(&SensitiveString) -> crate::Result<T>,
    ) -> crate::Result<Self> {
        Ok(Self(Arc::new(RefreshState {
            backend,
            key,
            signals,
            initial: Snapshot::prepare(initial, prepare)?,
            prepare,
            subscribers: Mutex::new(Weak::new()),
        })))
    }

    pub(crate) fn subscribe(&self) -> SecretSubscription<T> {
        let mut subscribers = self
            .0
            .subscribers
            .lock()
            .expect("secret subscribers lock poisoned");
        if let Some(receiver) = subscribers.upgrade() {
            return SecretSubscription(receiver);
        }

        let (sender, receiver) = watch::channel(self.0.initial.clone());
        let receiver = Arc::new(receiver);
        *subscribers = Arc::downgrade(&receiver);
        crate::spawn_in_current_span(Arc::clone(&self.0).refresh(sender));
        SecretSubscription(receiver)
    }
}

impl<T: Clone> SecretSubscription<T> {
    pub(crate) async fn value(&self) -> crate::Result<T> {
        {
            let current = self.0.borrow();
            if current.usable() {
                return Ok(current.value.clone());
            }
        }

        let mut updates = self.0.as_ref().clone();
        let current = updates.wait_for(Snapshot::usable).await?;
        Ok(current.value.clone())
    }
}

impl<T: Send + Sync + 'static> RefreshState<T> {
    async fn refresh(self: Arc<Self>, sender: watch::Sender<Snapshot<T>>) {
        let mut signal_rx = self.signals.subscribe();
        let mut refresh_at = self.initial.refresh_at;
        while let Some(deadline) = refresh_at {
            tokio::select! {
                () = sender.closed() => return,
                () = sleep_until(deadline) => {}
            }
            let result = tokio::select! {
                () = sender.closed() => return,
                result = self.retrieve(&mut signal_rx) => result,
            };

            let retry_at = Instant::now() + RETRY_DELAY;
            if let Ok(snapshot) = result {
                refresh_at = snapshot.refresh_at.map(|time| {
                    if time <= Instant::now() {
                        retry_at
                    } else {
                        time
                    }
                });
                sender.send_replace(snapshot);
            } else {
                // Exec backend errors may contain credential material.
                warn!(message = "Secret refresh failed.", key = %self.key, internal_log_rate_limit = true);
                refresh_at = Some(retry_at);
            }
        }
    }

    async fn retrieve(&self, signal_rx: &mut signal::SignalRx) -> crate::Result<Snapshot<T>> {
        let keys = HashSet::from([self.key.clone()]);
        let secret = self
            .backend
            .lock()
            .await
            .retrieve_values(keys, signal_rx)
            .await?
            .remove(&self.key)
            .ok_or("Secret backend did not return the requested key")?;
        let snapshot = Snapshot::prepare(&secret, self.prepare)?;
        if !snapshot.usable() || snapshot.refresh_at.is_none() {
            return Err(
                "Refreshable secret returned an expired value or no refresh deadline".into(),
            );
        }
        Ok(snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn refreshable_secret_waits_for_replacement_after_expiry() {
        let expiry = Instant::now() + Duration::from_secs(1);
        let (sender, receiver) = watch::channel(Snapshot {
            value: "old",
            refresh_at: Some(Instant::now()),
            expires_at: Some(expiry),
        });
        let subscription = SecretSubscription(Arc::new(receiver));

        assert_eq!(subscription.value().await.unwrap(), "old");
        tokio::time::advance(Duration::from_secs(1)).await;
        let next = subscription.value();
        tokio::pin!(next);
        assert!(futures::poll!(&mut next).is_pending());

        sender.send_replace(Snapshot {
            value: "new",
            refresh_at: None,
            expires_at: None,
        });
        assert_eq!(next.await.unwrap(), "new");
    }
}
