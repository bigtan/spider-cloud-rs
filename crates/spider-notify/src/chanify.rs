use crate::config::validate_notify_url;
use crate::{Notifier, Result, safe_redirect_policy};
use anyhow::Context;
use reqwest::blocking::Client;
use reqwest::header::CONTENT_TYPE;
use serde_json::json;
use spider_common::retry::{backoff_with_jitter, is_retryable_http_status};
use std::fmt;
use std::thread::sleep;
use std::time::Duration;
use tracing::{debug, error, info, warn};
use zeroize::Zeroizing;

const NOTIFY_MAX_RETRIES: u32 = 2;
const NOTIFY_BACKOFF_BASE_MS: u64 = 250;
const NOTIFY_BACKOFF_MAX_MS: u64 = 2_000;

/// Chanify webhook notifier.
pub struct ChanifyNotifier {
    url: String,
    token: Zeroizing<String>,
    client: Client,
}

impl fmt::Debug for ChanifyNotifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChanifyNotifier")
            .field("url", &self.url)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl ChanifyNotifier {
    /// Construct a new [`ChanifyNotifier`], validating the endpoint URL and building the HTTP client.
    pub fn new(url: String, token: String) -> Result<Self> {
        validate_notify_url(&url, "chanify.url")?;
        if token.trim().is_empty() {
            anyhow::bail!("Chanify token cannot be empty");
        }
        let client = Client::builder()
            .redirect(safe_redirect_policy())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .context("Failed to build Chanify HTTP client")?;
        Ok(Self {
            url: url.trim().to_string(),
            token: Zeroizing::new(token),
            client,
        })
    }
}

impl Notifier for ChanifyNotifier {
    fn name(&self) -> &str {
        "Chanify"
    }

    fn send(&self, subject: &str, message: &str) -> Result<()> {
        let payload = json!({
            "token": self.token.as_str(),
            "title": subject,
            "text": message,
            "autocopy": 1,
            "sound": 1,
            "priority": 10,
            "interruptionlevel": 0,
        });

        debug!("Sending Chanify notification to: {}", self.url);

        let mut attempt = 0u32;
        loop {
            let result = self
                .client
                .post(&self.url)
                .header(CONTENT_TYPE, "application/json; charset=utf-8")
                .json(&payload)
                .send();

            match result {
                Ok(response) if response.status().is_success() => {
                    info!("Chanify notification sent: {}", subject);
                    return Ok(());
                }
                Ok(response) => {
                    let status = response.status();
                    if is_retryable_http_status(status.as_u16()) && attempt < NOTIFY_MAX_RETRIES {
                        let delay = backoff_with_jitter(
                            attempt,
                            NOTIFY_BACKOFF_BASE_MS,
                            NOTIFY_BACKOFF_MAX_MS,
                        );
                        warn!(
                            "Chanify returned retryable status {} (attempt {}/{}), retrying in {:?}",
                            status,
                            attempt + 1,
                            NOTIFY_MAX_RETRIES,
                            delay
                        );
                        attempt += 1;
                        sleep(delay);
                        continue;
                    }
                    error!("Failed to send Chanify notification: {}", status);
                    anyhow::bail!("chanify request failed: {}", status);
                }
                Err(err) => {
                    if err.is_timeout() && attempt < NOTIFY_MAX_RETRIES {
                        let delay = backoff_with_jitter(
                            attempt,
                            NOTIFY_BACKOFF_BASE_MS,
                            NOTIFY_BACKOFF_MAX_MS,
                        );
                        warn!(
                            "Chanify request timed out (attempt {}/{}), retrying in {:?}",
                            attempt + 1,
                            NOTIFY_MAX_RETRIES,
                            delay
                        );
                        attempt += 1;
                        sleep(delay);
                        continue;
                    }
                    return Err(err).context("Chanify HTTP request failed");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_token_and_rejects_external_http() {
        assert!(
            ChanifyNotifier::new(
                "http://example.com/v1/sender".to_string(),
                "secret-tok".to_string()
            )
            .is_err()
        );

        let notifier = ChanifyNotifier::new(
            "https://chanify.example.com/v1/sender".to_string(),
            "secret-tok".to_string(),
        )
        .unwrap();
        let dbg = format!("{notifier:?}");
        assert!(!dbg.contains("secret-tok"));
        assert!(dbg.contains("<redacted>"));
    }
}
