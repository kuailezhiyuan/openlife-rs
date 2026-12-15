use anyhow::Result;
use std::time::Duration;

/// Backoff policy for retrying USB device discovery and AOA connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconnectPolicy {
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub max_attempts: Option<usize>,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(3),
            max_attempts: None,
        }
    }
}

impl ReconnectPolicy {
    pub fn next_backoff(&self, current: Duration) -> Duration {
        current
            .checked_mul(2)
            .unwrap_or(self.max_backoff)
            .min(self.max_backoff)
    }
}

/// Retry `connect` with exponential backoff until it succeeds or `max_attempts` is reached.
pub async fn connect_with_retry<T, F, Fut>(
    policy: &ReconnectPolicy,
    mut connect: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut attempt = 0usize;
    let mut backoff = policy.initial_backoff;
    loop {
        attempt += 1;
        match connect().await {
            Ok(transport) => return Ok(transport),
            Err(err) => {
                if policy.max_attempts.is_some_and(|max| attempt >= max) {
                    return Err(err);
                }
                tokio::time::sleep(backoff).await;
                backoff = policy.next_backoff(backoff);
            }
        }
    }
}
