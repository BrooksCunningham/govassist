use crate::config::FastlyCdnConfig;
use crate::rss::FEED_KEY;
use anyhow::{bail, Context, Result};
use std::time::Duration;
use tracing::{info, warn};

/// Client for Fastly Instant Purge API (`POST /service/{service_id}/purge/{surrogate_key}`
/// and optional direct URL purge).
pub struct FastlyPurgeClient {
    http: reqwest::Client,
    config: FastlyCdnConfig,
}

impl FastlyPurgeClient {
    pub fn new(config: FastlyCdnConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(15))
            .build()
            .context("Failed to create HTTP client for Fastly Purge API")?;
        Ok(Self { http, config })
    }

    /// Triggers a Fastly Instant Purge for `feed.xml` via Surrogate-Key
    /// (`POST https://api.fastly.com/service/{service_id}/purge/{surrogate_key}`),
    /// and optionally also issues a direct URL purge for the public `feed.xml` URL.
    pub async fn purge_feed(&self) -> Result<()> {
        let Some(ref service_id) = self.config.service_id else {
            warn!("FASTLY_SERVICE_ID not set; skipping Fastly Instant Purge");
            return Ok(());
        };
        let Some(ref api_token) = self.config.api_token else {
            warn!("FASTLY_API_TOKEN not set; skipping Fastly Instant Purge");
            return Ok(());
        };

        let api_base = self.config.api_base_url.trim_end_matches('/');
        let surrogate_key = &self.config.feed_surrogate_key;

        // 1. Surrogate-Key Instant Purge: POST /service/{service_id}/purge/{key}
        let key_purge_url = format!("{api_base}/service/{service_id}/purge/{surrogate_key}");
        let resp = self
            .http
            .post(&key_purge_url)
            .header("Fastly-Key", api_token)
            .header("Accept", "application/json")
            .send()
            .await
            .with_context(|| format!("Failed calling Fastly Instant Purge at {key_purge_url}"))?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!(
                "Fastly Instant Purge (surrogate key '{surrogate_key}') failed ({status}): {body}"
            );
        }
        info!(
            "Fastly Instant Purge succeeded for service '{}' key '{}': {}",
            service_id, surrogate_key, body
        );

        // 2. Optional direct URL purge so caches without Surrogate-Key tagging also refresh immediately
        if self.config.purge_url_too {
            let public_feed_url = self.config.public_url(FEED_KEY);
            let url_purge_endpoint = format!("{api_base}/purge/{public_feed_url}");
            let url_resp = self
                .http
                .post(&url_purge_endpoint)
                .header("Fastly-Key", api_token)
                .header("Accept", "application/json")
                .send()
                .await;

            match url_resp {
                Ok(r) if r.status().is_success() => {
                    let body = r.text().await.unwrap_or_default();
                    info!(
                        "Fastly direct URL purge succeeded for '{}': {}",
                        public_feed_url, body
                    );
                }
                Ok(r) => {
                    let s = r.status();
                    let body = r.text().await.unwrap_or_default();
                    warn!(
                        "Fastly direct URL purge for '{}' returned {s} (surrogate-key purge already succeeded): {body}",
                        public_feed_url
                    );
                }
                Err(err) => {
                    warn!(
                        "Fastly direct URL purge request failed (surrogate-key purge already succeeded): {err}"
                    );
                }
            }
        }

        Ok(())
    }
}
