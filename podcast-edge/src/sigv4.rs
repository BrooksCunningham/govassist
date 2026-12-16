use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

type HmacSha256 = Hmac<Sha256>;

/// SHA-256 hex digest of an empty request body (used for GET / HEAD requests to S3-compatible storage).
pub const EMPTY_PAYLOAD_SHA256: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedHeaders {
    pub amz_date: String,
    pub authorization: String,
}

/// Builds a path-style canonical S3 URI for Fastly Object Storage:
/// `/<bucket>/<optional_prefix>/<object_path>` with AWS SigV4 RFC 3986 percent-encoding.
pub fn build_object_uri(bucket: &str, key_prefix: &str, object_path: &str) -> String {
    let encoded_bucket = aws_uri_encode(bucket.trim_matches('/'), false);
    let prefix = key_prefix.trim_matches('/');
    let rel = object_path.trim_start_matches('/');
    let full_key = if prefix.is_empty() {
        rel.to_string()
    } else {
        format!("{prefix}/{rel}")
    };
    let encoded_key = aws_uri_encode(&full_key, true);
    format!("/{encoded_bucket}/{encoded_key}")
}

/// Computes AWS Signature Version 4 headers for a `GET` or `HEAD` request to private Fastly Object Storage.
/// Explicitly includes `range` in `SignedHeaders` when `range_header` is present so `206 Partial Content`
/// requests validate cleanly against private buckets.
#[allow(clippy::too_many_arguments)]
pub fn sign_get_or_head(
    method: &str,
    canonical_uri: &str,
    host: &str,
    range_header: Option<&str>,
    access_key_id: &str,
    secret_access_key: &str,
    region: &str,
    timestamp: DateTime<Utc>,
) -> SignedHeaders {
    let amz_date = timestamp.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = timestamp.format("%Y%m%d").to_string();

    let mut headers: BTreeMap<&str, String> = BTreeMap::new();
    headers.insert("host", collapse_spaces(host));
    headers.insert("x-amz-content-sha256", EMPTY_PAYLOAD_SHA256.to_string());
    headers.insert("x-amz-date", amz_date.clone());
    if let Some(range) = range_header {
        let normalized = collapse_spaces(range);
        if !normalized.is_empty() {
            headers.insert("range", normalized);
        }
    }

    let mut canonical_headers = String::new();
    let mut signed_header_names = Vec::with_capacity(headers.len());
    for (k, v) in &headers {
        canonical_headers.push_str(k);
        canonical_headers.push(':');
        canonical_headers.push_str(v);
        canonical_headers.push('\n');
        signed_header_names.push(*k);
    }
    let signed_headers = signed_header_names.join(";");

    let canonical_request = format!(
        "{method}\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{EMPTY_PAYLOAD_SHA256}"
    );

    let credential_scope = format!("{date_stamp}/{region}/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );

    let k_date = hmac_sha256(
        format!("AWS4{secret_access_key}").as_bytes(),
        date_stamp.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={access_key_id}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}"
    );

    SignedHeaders {
        amz_date,
        authorization,
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn collapse_spaces(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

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
        let signed = sign_get_or_head(
            "GET",
            "/test.txt",
            "examplebucket.object.fastlystorage.app",
            Some("bytes=0-9"),
            "TEST_ACCESS_KEY_ID",
            "test-secret-access-key",
            "us-east",
            ts,
        );

        assert_eq!(signed.amz_date, "20261215T000000Z");
        assert_eq!(
            signed.authorization,
            "AWS4-HMAC-SHA256 Credential=TEST_ACCESS_KEY_ID/20261215/us-east/s3/aws4_request, SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, Signature=b9d1bbd7a4d0468645a6d34f09474a101d8ec4258d2bdbf02c365ea6835bfbb7"
        );
    }

    #[test]
    fn builds_object_uri_with_and_without_prefix() {
        assert_eq!(
            build_object_uri("youngsville-council-podcast", "", "feed.xml"),
            "/youngsville-council-podcast/feed.xml"
        );
        assert_eq!(
            build_object_uri("youngsville-council-podcast", "/podcast/", "episodes/ep 1.mp3"),
            "/youngsville-council-podcast/podcast/episodes/ep%201.mp3"
        );
    }

    #[test]
    fn collapses_internal_whitespace_in_signed_range_header() {
        let ts = Utc.with_ymd_and_hms(2026, 12, 15, 0, 0, 0).unwrap();
        let clean = sign_get_or_head(
            "GET",
            "/test.txt",
            "examplebucket.object.fastlystorage.app",
            Some("bytes=0-9, 20-29"),
            "TEST_ACCESS_KEY_ID",
            "test-secret-access-key",
            "us-east",
            ts,
        );
        let padded = sign_get_or_head(
            "GET",
            "/test.txt",
            "  examplebucket.object.fastlystorage.app  ",
            Some("  bytes=0-9,    20-29  "),
            "TEST_ACCESS_KEY_ID",
            "test-secret-access-key",
            "us-east",
            ts,
        );
        assert_eq!(clean, padded);
    }
}
