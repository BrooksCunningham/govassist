use crate::config::FastlyStorageConfig;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use reqwest::StatusCode;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::time::Duration;
use tracing::{debug, info, warn};
use url::Url;

type HmacSha256 = Hmac<Sha256>;

const MAX_RETRIES: usize = 3;
const EMPTY_PAYLOAD_SHA256: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Lightweight S3-compatible client for Fastly Object Storage using AWS Signature Version 4.
/// Avoids non-standard S3 checksum extensions so uploads work reliably across Fastly Object Storage regions.
pub struct FastlyObjectStorage {
    http: reqwest::Client,
    config: FastlyStorageConfig,
}

impl FastlyObjectStorage {
    pub fn new(config: FastlyStorageConfig) -> Result<Self> {
        // Validate endpoint URL upfront
        Url::parse(&config.endpoint).with_context(|| {
            format!("Invalid FASTLY_OS_ENDPOINT URL: '{}'", config.endpoint)
        })?;

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(180))
            .connect_timeout(Duration::from_secs(30))
            .build()
            .context("Failed to create HTTP client for Fastly Object Storage")?;

        Ok(Self { http, config })
    }

    pub fn config(&self) -> &FastlyStorageConfig {
        &self.config
    }

    /// Uploads raw bytes to Fastly Object Storage at `relative_key` (prefixed by `FASTLY_OS_KEY_PREFIX` if configured).
    pub async fn put_object(
        &self,
        relative_key: &str,
        body: Vec<u8>,
        content_type: &str,
        cache_control: &str,
    ) -> Result<String> {
        let full_key = self.config.object_key(relative_key);
        let (request_url, canonical_uri, host_header) = self.build_object_url(&full_key)?;
        let payload_hash = sha256_hex(&body);
        let byte_len = body.len();

        for attempt in 0..=MAX_RETRIES {
            let now = Utc::now();
            let mut extra_headers = BTreeMap::new();
            extra_headers.insert("content-type".to_string(), content_type.to_string());
            extra_headers.insert("cache-control".to_string(), cache_control.to_string());

            let signed = sign_aws_v4(
                "PUT",
                &canonical_uri,
                "",
                &host_header,
                &payload_hash,
                &extra_headers,
                &self.config.access_key_id,
                &self.config.secret_access_key,
                &self.config.region,
                "s3",
                now,
            );

            let resp_res = self
                .http
                .put(&request_url)
                .header("host", &host_header)
                .header("content-type", content_type)
                .header("cache-control", cache_control)
                .header("x-amz-date", &signed.amz_date)
                .header("x-amz-content-sha256", &payload_hash)
                .header("authorization", &signed.authorization)
                .body(body.clone())
                .send()
                .await;

            match resp_res {
                Ok(resp) if resp.status().is_success() => {
                    info!(
                        "Uploaded s3://{}/{} ({} bytes, {})",
                        self.config.bucket, full_key, byte_len, content_type
                    );
                    return Ok(full_key);
                }
                Ok(resp) => {
                    let status = resp.status();
                    let err_body = resp.text().await.unwrap_or_default();
                    let retryable =
                        status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS;
                    if !retryable || attempt == MAX_RETRIES {
                        bail!(
                            "Fastly Object Storage PUT '{}' failed ({status}): {}",
                            full_key,
                            truncate_log(&err_body)
                        );
                    }
                    let delay = Duration::from_secs(2u64.pow(attempt as u32));
                    warn!(
                        "Transient S3 PUT error ({status}) for '{}'; retrying in {:?}...",
                        full_key, delay
                    );
                    tokio::time::sleep(delay).await;
                }
                Err(err) => {
                    if attempt == MAX_RETRIES {
                        return Err(err).with_context(|| {
                            format!("Fastly Object Storage PUT '{}' network error", full_key)
                        });
                    }
                    let delay = Duration::from_secs(2u64.pow(attempt as u32));
                    warn!(
                        "Transient S3 PUT network error for '{}': {err}; retrying in {:?}...",
                        full_key, delay
                    );
                    tokio::time::sleep(delay).await;
                }
            }
        }

        bail!("Fastly Object Storage PUT '{}' exhausted retries", full_key)
    }

    /// Downloads an object from Fastly Object Storage, returning `Ok(None)` on 404 Not Found.
    pub async fn get_object_if_exists(&self, relative_key: &str) -> Result<Option<Vec<u8>>> {
        let full_key = self.config.object_key(relative_key);
        let (request_url, canonical_uri, host_header) = self.build_object_url(&full_key)?;

        for attempt in 0..=MAX_RETRIES {
            let now = Utc::now();
            let extra_headers = BTreeMap::new();
            let signed = sign_aws_v4(
                "GET",
                &canonical_uri,
                "",
                &host_header,
                EMPTY_PAYLOAD_SHA256,
                &extra_headers,
                &self.config.access_key_id,
                &self.config.secret_access_key,
                &self.config.region,
                "s3",
                now,
            );

            let resp_res = self
                .http
                .get(&request_url)
                .header("host", &host_header)
                .header("x-amz-date", &signed.amz_date)
                .header("x-amz-content-sha256", EMPTY_PAYLOAD_SHA256)
                .header("authorization", &signed.authorization)
                .send()
                .await;

            match resp_res {
                Ok(resp) if resp.status() == StatusCode::NOT_FOUND => {
                    debug!("Object s3://{}/{} not found (404)", self.config.bucket, full_key);
                    return Ok(None);
                }
                Ok(resp) if resp.status().is_success() => {
                    let bytes = resp.bytes().await?.to_vec();
                    debug!(
                        "Fetched s3://{}/{} ({} bytes)",
                        self.config.bucket,
                        full_key,
                        bytes.len()
                    );
                    return Ok(Some(bytes));
                }
                Ok(resp) => {
                    let status = resp.status();
                    let err_body = resp.text().await.unwrap_or_default();
                    let retryable =
                        status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS;
                    if !retryable || attempt == MAX_RETRIES {
                        bail!(
                            "Fastly Object Storage GET '{}' failed ({status}): {}",
                            full_key,
                            truncate_log(&err_body)
                        );
                    }
                    let delay = Duration::from_secs(2u64.pow(attempt as u32));
                    warn!(
                        "Transient S3 GET error ({status}) for '{}'; retrying in {:?}...",
                        full_key, delay
                    );
                    tokio::time::sleep(delay).await;
                }
                Err(err) => {
                    if attempt == MAX_RETRIES {
                        return Err(err).with_context(|| {
                            format!("Fastly Object Storage GET '{}' network error", full_key)
                        });
                    }
                    let delay = Duration::from_secs(2u64.pow(attempt as u32));
                    tokio::time::sleep(delay).await;
                }
            }
        }

        bail!("Fastly Object Storage GET '{}' exhausted retries", full_key)
    }

    fn build_object_url(&self, full_key: &str) -> Result<(String, String, String)> {
        let base = Url::parse(&self.config.endpoint)?;
        let host = base
            .host_str()
            .context("FASTLY_OS_ENDPOINT is missing host")?;
        let host_header = match base.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        };

        let encoded_bucket = aws_uri_encode(&self.config.bucket, false);
        let encoded_key = aws_uri_encode(full_key.trim_start_matches('/'), true);
        let base_path = base.path().trim_end_matches('/');
        let canonical_uri = if base_path.is_empty() {
            format!("/{encoded_bucket}/{encoded_key}")
        } else {
            format!("{base_path}/{encoded_bucket}/{encoded_key}")
        };

        let request_url = format!(
            "{}://{}{}",
            base.scheme(),
            host_header,
            canonical_uri
        );

        Ok((request_url, canonical_uri, host_header))
    }
}

#[derive(Debug, Clone)]
pub struct AwsV4Signature {
    pub amz_date: String,
    pub authorization: String,
    pub canonical_request: String,
}

/// Computes AWS Signature Version 4 headers for S3-compatible requests.
#[allow(clippy::too_many_arguments)]
pub fn sign_aws_v4(
    method: &str,
    canonical_uri: &str,
    canonical_query: &str,
    host: &str,
    payload_sha256: &str,
    extra_headers: &BTreeMap<String, String>,
    access_key_id: &str,
    secret_access_key: &str,
    region: &str,
    service: &str,
    timestamp: DateTime<Utc>,
) -> AwsV4Signature {
    let amz_date = timestamp.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = timestamp.format("%Y%m%d").to_string();

    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    headers.insert("host".to_string(), host.trim().to_string());
    headers.insert(
        "x-amz-content-sha256".to_string(),
        payload_sha256.to_string(),
    );
    headers.insert("x-amz-date".to_string(), amz_date.clone());
    for (k, v) in extra_headers {
        headers.insert(k.to_ascii_lowercase(), collapse_spaces(v));
    }

    let mut canonical_headers = String::new();
    let mut signed_header_names = Vec::with_capacity(headers.len());
    for (k, v) in &headers {
        canonical_headers.push_str(k);
        canonical_headers.push(':');
        canonical_headers.push_str(v);
        canonical_headers.push('\n');
        signed_header_names.push(k.as_str());
    }
    let signed_headers = signed_header_names.join(";");

    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_sha256}"
    );

    let credential_scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );

    let k_date = hmac_sha256(format!("AWS4{secret_access_key}").as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={access_key_id}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}"
    );

    AwsV4Signature {
        amz_date,
        authorization,
        canonical_request,
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts key of any size");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn collapse_spaces(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_log(s: &str) -> String {
    if s.chars().count() > 600 {
        let cut: String = s.chars().take(600).collect();
        format!("{cut}... (truncated)")
    } else {
        s.to_string()
    }
}

/// Percent-encodes URI components per AWS SigV4 rules (RFC 3986 unreserved characters only).
pub fn aws_uri_encode(input: &str, preserve_slash: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'~')
            || (preserve_slash && b == b'/');
        if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn signs_get_range_request_with_sigv4() {
        let ts = Utc.with_ymd_and_hms(2026, 12, 15, 0, 0, 0).unwrap();
        let mut extra = BTreeMap::new();
        extra.insert("range".to_string(), "bytes=0-9".to_string());

        let sig = sign_aws_v4(
            "GET",
            "/test.txt",
            "",
            "examplebucket.object.fastlystorage.app",
            EMPTY_PAYLOAD_SHA256,
            &extra,
            "TEST_ACCESS_KEY_ID",
            "test-secret-access-key",
            "us-east",
            "s3",
            ts,
        );

        assert_eq!(
            sig.authorization,
            "AWS4-HMAC-SHA256 Credential=TEST_ACCESS_KEY_ID/20261215/us-east/s3/aws4_request, SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, Signature=b9d1bbd7a4d0468645a6d34f09474a101d8ec4258d2bdbf02c365ea6835bfbb7"
        );
    }

    #[test]
    fn uri_encodes_spaces_and_preserves_slashes() {
        assert_eq!(
            aws_uri_encode("episodes/2026-11-12 council.mp3", true),
            "episodes/2026-11-12%20council.mp3"
        );
    }
}
