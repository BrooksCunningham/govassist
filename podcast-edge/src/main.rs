use chrono::Utc;
use fastly::http::{header, Method, StatusCode};
use fastly::{ConfigStore, Error, Request, Response, SecretStore};
use govassist_podcast_edge::landing::{
    render_landing_html, FRAME_OPTIONS_VALUE, HSTS_VALUE, LANDING_CSP_VALUE, NOSNIFF_VALUE,
    PUBLIC_DOMAIN, REFERRER_POLICY_VALUE,
};
use govassist_podcast_edge::routing::{
    classify_request, sanitize_range_header, RouteDecision, SyntheticResponse,
};
use govassist_podcast_edge::sigv4::{build_object_uri, sign_get_or_head, EMPTY_PAYLOAD_SHA256};
use std::time::Duration;

const BACKEND_NAME: &str = "fos_origin";
const CONFIG_STORE_NAME: &str = "fos_config";
const SECRET_STORE_NAME: &str = "fos_secrets";

#[fastly::main]
fn main(req: Request) -> Result<Response, Error> {
    let method_str = req.get_method_str().to_string();
    let path = req.get_path().to_string();

    let origin_route = match classify_request(&method_str, &path) {
        RouteDecision::Synthetic(synth) => return Ok(build_synthetic_response(synth, &method_str)),
        RouteDecision::Origin(route) => route,
    };

    let config = ConfigStore::open(CONFIG_STORE_NAME);
    let bucket = match config.get("bucket") {
        Some(b) if !b.trim().is_empty() => b.trim().to_string(),
        _ => {
            let mut resp = Response::from_status(StatusCode::INTERNAL_SERVER_ERROR)
                .with_header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                .with_header(header::CACHE_CONTROL, "no-store")
                .with_body("Misconfigured edge service: missing 'bucket' in fos_config\n");
            apply_base_security_headers(&mut resp);
            return Ok(resp);
        }
    };
    let region = config
        .get("region")
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "us-east".to_string());
    let key_prefix = config.get("key_prefix").unwrap_or_default();

    let fos_host = format!("{region}.object.fastlystorage.app");
    let canonical_uri = build_object_uri(&bucket, &key_prefix, &origin_route.object_path);
    let origin_url = format!("https://{fos_host}{canonical_uri}");

    let method = if method_str.eq_ignore_ascii_case("HEAD") {
        Method::HEAD
    } else {
        Method::GET
    };

    let mut bereq = Request::new(method, &origin_url);
    bereq.set_header(header::HOST, &fos_host);

    if origin_route.policy.accept_ranges {
        if let Some(range) = req
            .get_header_str(header::RANGE)
            .and_then(sanitize_range_header)
        {
            bereq.set_header(header::RANGE, range);
        }
    }

    // Sign outgoing backend requests ONLY on cache miss via `set_before_send`
    // so cache hits incur zero SecretStore / SigV4 overhead and cache keys remain clean.
    let sign_uri = canonical_uri.clone();
    let sign_host = fos_host.clone();
    let sign_region = region.clone();
    bereq.set_before_send(move |out_req| {
        let secrets = SecretStore::open(SECRET_STORE_NAME).map_err(|err| {
            fastly::http::request::SendErrorCause::Custom(Error::msg(format!(
                "Failed to open Secret Store '{SECRET_STORE_NAME}': {err}"
            )))
        })?;
        let access_key_secret = secrets.get("access_key_id").ok_or_else(|| {
            fastly::http::request::SendErrorCause::Custom(Error::msg(
                "Missing 'access_key_id' in Secret Store 'fos_secrets'",
            ))
        })?;
        let secret_key_secret = secrets.get("secret_access_key").ok_or_else(|| {
            fastly::http::request::SendErrorCause::Custom(Error::msg(
                "Missing 'secret_access_key' in Secret Store 'fos_secrets'",
            ))
        })?;

        let access_key_bytes = access_key_secret.plaintext();
        let secret_key_bytes = secret_key_secret.plaintext();
        let access_key = std::str::from_utf8(&access_key_bytes)
            .map_err(|err| {
                fastly::http::request::SendErrorCause::Custom(Error::msg(format!(
                    "Invalid UTF-8 in access_key_id: {err}"
                )))
            })?
            .trim();
        let secret_key = std::str::from_utf8(&secret_key_bytes)
            .map_err(|err| {
                fastly::http::request::SendErrorCause::Custom(Error::msg(format!(
                    "Invalid UTF-8 in secret_access_key: {err}"
                )))
            })?
            .trim();

        // Remove headers that could interfere with canonical S3 signing
        out_req.remove_header(header::ACCEPT_ENCODING);
        out_req.remove_header(header::COOKIE);
        out_req.remove_header(header::AUTHORIZATION);

        let range = out_req.get_header_str(header::RANGE).map(str::to_string);
        let signed = sign_get_or_head(
            out_req.get_method_str(),
            &sign_uri,
            &sign_host,
            range.as_deref(),
            access_key,
            secret_key,
            &sign_region,
            Utc::now(),
        );

        out_req.set_header(header::HOST, &sign_host);
        out_req.set_header("x-amz-date", signed.amz_date);
        out_req.set_header("x-amz-content-sha256", EMPTY_PAYLOAD_SHA256);
        out_req.set_header(header::AUTHORIZATION, signed.authorization);
        Ok(())
    });

    // Normalize response headers, TTLs, and Surrogate-Key BEFORE Fastly caches the response
    let policy = origin_route.policy;
    bereq.set_after_send(move |cand| {
        for internal in [
            "x-amz-request-id",
            "x-amz-id-2",
            "x-amz-version-id",
            "x-amz-server-side-encryption",
        ] {
            cand.remove_header(internal);
        }

        let status = cand.get_status();
        if status.is_success() {
            cand.set_ttl(Duration::from_secs(policy.edge_ttl_secs));
            cand.set_stale_while_revalidate(Duration::from_secs(policy.swr_secs));
            cand.set_surrogate_keys([policy.surrogate_key]);
            cand.set_header(header::CONTENT_TYPE, policy.content_type);
            cand.set_header(header::CACHE_CONTROL, policy.cache_control);
            if policy.accept_ranges {
                cand.set_header(header::ACCEPT_RANGES, "bytes");
            }
            if policy.cors_wildcard {
                cand.set_header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
            }
        } else if status == StatusCode::NOT_FOUND {
            // Brief negative cache so missing objects don't hammer Object Storage
            cand.set_ttl(Duration::from_secs(15));
        } else {
            cand.set_uncacheable(true);
        }
        Ok(())
    });

    let mut resp = bereq.send(BACKEND_NAME)?;

    // Convert raw S3 XML 404/403 error bodies into clean plain-text responses for public clients
    if resp.get_status() == StatusCode::NOT_FOUND {
        let mut not_found = Response::from_status(StatusCode::NOT_FOUND)
            .with_header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .with_header(header::CACHE_CONTROL, "public, max-age=15");
        apply_base_security_headers(&mut not_found);
        if !method_str.eq_ignore_ascii_case("HEAD") {
            not_found.set_body("Not Found\n");
        }
        return Ok(not_found);
    }

    // Never leak internal S3 error details on auth/server errors
    if resp.get_status().is_server_error() || resp.get_status() == StatusCode::FORBIDDEN {
        let mut err_resp = Response::from_status(StatusCode::BAD_GATEWAY)
            .with_header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .with_header(header::CACHE_CONTROL, "no-store");
        apply_base_security_headers(&mut err_resp);
        if !method_str.eq_ignore_ascii_case("HEAD") {
            err_resp.set_body("Upstream storage unavailable\n");
        }
        return Ok(err_resp);
    }

    // Ensure Accept-Ranges header is always present on MP3 responses
    if policy.accept_ranges && resp.get_status().is_success() {
        resp.set_header(header::ACCEPT_RANGES, "bytes");
    }

    apply_base_security_headers(&mut resp);
    Ok(resp)
}

fn apply_base_security_headers(resp: &mut Response) {
    resp.set_header(header::STRICT_TRANSPORT_SECURITY, HSTS_VALUE);
    resp.set_header(header::X_CONTENT_TYPE_OPTIONS, NOSNIFF_VALUE);
    resp.set_header(header::REFERRER_POLICY, REFERRER_POLICY_VALUE);
}

fn build_synthetic_response(synth: SyntheticResponse, method: &str) -> Response {
    let is_head = method.eq_ignore_ascii_case("HEAD");
    let mut resp = match synth {
        SyntheticResponse::LandingHtml => {
            let mut resp = Response::from_status(StatusCode::OK)
                .with_header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                .with_header(header::CACHE_CONTROL, "public, max-age=300")
                .with_header(header::X_FRAME_OPTIONS, FRAME_OPTIONS_VALUE)
                .with_header(header::CONTENT_SECURITY_POLICY, LANDING_CSP_VALUE);
            if !is_head {
                resp.set_body(render_landing_html());
            }
            resp
        }
        SyntheticResponse::HealthJson => {
            let mut resp = Response::from_status(StatusCode::OK)
                .with_header(header::CONTENT_TYPE, "application/json; charset=utf-8")
                .with_header(header::CACHE_CONTROL, "no-store");
            if !is_head {
                resp.set_body(format!(
                    r#"{{"status":"ok","service":"govassist-podcast-edge","domain":"{PUBLIC_DOMAIN}"}}"#
                ));
            }
            resp
        }
        SyntheticResponse::StatusError {
            status,
            message,
            allow_get_head,
        } => {
            let status_code =
                StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let mut resp = Response::from_status(status_code)
                .with_header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                .with_header(header::CACHE_CONTROL, "no-store");
            if allow_get_head {
                resp.set_header(header::ALLOW, "GET, HEAD");
            }
            if !is_head {
                resp.set_body(format!("{message}\n"));
            }
            resp
        }
    };
    apply_base_security_headers(&mut resp);
    resp
}
