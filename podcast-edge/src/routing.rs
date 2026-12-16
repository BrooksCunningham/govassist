/// Edge caching and response header policy applied to cacheable origin responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachePolicy {
    pub edge_ttl_secs: u64,
    pub swr_secs: u64,
    pub surrogate_key: &'static str,
    pub content_type: &'static str,
    pub cache_control: &'static str,
    pub accept_ranges: bool,
    pub cors_wildcard: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyntheticResponse {
    LandingHtml,
    HealthJson,
    StatusError {
        status: u16,
        message: &'static str,
        allow_get_head: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginRoute {
    /// Clean normalized object path without leading slash (e.g., `feed.xml`, `episodes/foo.mp3`).
    pub object_path: String,
    pub policy: CachePolicy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteDecision {
    Synthetic(SyntheticResponse),
    Origin(OriginRoute),
}

/// Classifies an incoming HTTP method and request path into a synthetic response or an
/// allowlisted Fastly Object Storage route with its edge caching policy.
pub fn classify_request(method: &str, raw_path: &str) -> RouteDecision {
    if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
        return RouteDecision::Synthetic(SyntheticResponse::StatusError {
            status: 405,
            message: "Method Not Allowed",
            allow_get_head: true,
        });
    }

    // Strip any query string defensively (callers normally pass path-only)
    let path = raw_path.split('?').next().unwrap_or(raw_path);

    // Reject path traversal or malformed characters
    if path.contains("..")
        || path.contains('\\')
        || path.contains('\0')
        || path.contains("//")
        || !path.starts_with('/')
    {
        return RouteDecision::Synthetic(SyntheticResponse::StatusError {
            status: 400,
            message: "Bad Request",
            allow_get_head: false,
        });
    }

    // Block public access to internal pipeline state manifest
    if path.eq_ignore_ascii_case("/processed_meetings.json") {
        return RouteDecision::Synthetic(SyntheticResponse::StatusError {
            status: 403,
            message: "Forbidden",
            allow_get_head: false,
        });
    }

    if path == "/" || path.eq_ignore_ascii_case("/index.html") {
        return RouteDecision::Synthetic(SyntheticResponse::LandingHtml);
    }

    if path == "/health" {
        return RouteDecision::Synthetic(SyntheticResponse::HealthJson);
    }

    if path == "/feed.xml" {
        return RouteDecision::Origin(OriginRoute {
            object_path: "feed.xml".to_string(),
            policy: CachePolicy {
                edge_ttl_secs: 300,
                swr_secs: 60,
                surrogate_key: "feed.xml",
                content_type: "application/rss+xml; charset=utf-8",
                cache_control: "public, max-age=300, stale-while-revalidate=60",
                accept_ranges: false,
                cors_wildcard: true,
            },
        });
    }

    if let Some(rest) = path.strip_prefix("/episodes/") {
        if is_single_safe_filename(rest) && has_ext_ci(rest, ".mp3") {
            return RouteDecision::Origin(OriginRoute {
                object_path: format!("episodes/{rest}"),
                policy: CachePolicy {
                    edge_ttl_secs: 2_592_000, // 30 days
                    swr_secs: 86_400,
                    surrogate_key: "episodes",
                    content_type: "audio/mpeg",
                    cache_control: "public, max-age=31536000, immutable",
                    accept_ranges: true,
                    cors_wildcard: false,
                },
            });
        }
    }

    if let Some(rest) = path.strip_prefix("/transcripts/") {
        if is_single_safe_filename(rest) && has_ext_ci(rest, ".vtt") {
            return RouteDecision::Origin(OriginRoute {
                object_path: format!("transcripts/{rest}"),
                policy: CachePolicy {
                    edge_ttl_secs: 86_400, // 1 day
                    swr_secs: 3_600,
                    surrogate_key: "episode-assets",
                    content_type: "text/vtt; charset=utf-8",
                    cache_control: "public, max-age=86400",
                    accept_ranges: false,
                    cors_wildcard: true,
                },
            });
        }
    }

    if let Some(rest) = path.strip_prefix("/chapters/") {
        if is_single_safe_filename(rest) && has_ext_ci(rest, ".json") {
            return RouteDecision::Origin(OriginRoute {
                object_path: format!("chapters/{rest}"),
                policy: CachePolicy {
                    edge_ttl_secs: 86_400, // 1 day
                    swr_secs: 3_600,
                    surrogate_key: "episode-assets",
                    content_type: "application/json+chapters; charset=utf-8",
                    cache_control: "public, max-age=86400",
                    accept_ranges: false,
                    cors_wildcard: true,
                },
            });
        }
    }

    if let Some(rest) = path.strip_prefix("/artwork/") {
        if is_single_safe_filename(rest) {
            if has_ext_ci(rest, ".jpg") || has_ext_ci(rest, ".jpeg") {
                return RouteDecision::Origin(OriginRoute {
                    object_path: format!("artwork/{rest}"),
                    policy: CachePolicy {
                        edge_ttl_secs: 604_800, // 7 days
                        swr_secs: 86_400,
                        surrogate_key: "artwork",
                        content_type: "image/jpeg",
                        cache_control: "public, max-age=604800",
                        accept_ranges: false,
                        cors_wildcard: false,
                    },
                });
            }
            if has_ext_ci(rest, ".png") {
                return RouteDecision::Origin(OriginRoute {
                    object_path: format!("artwork/{rest}"),
                    policy: CachePolicy {
                        edge_ttl_secs: 604_800, // 7 days
                        swr_secs: 86_400,
                        surrogate_key: "artwork",
                        content_type: "image/png",
                        cache_control: "public, max-age=604800",
                        accept_ranges: false,
                        cors_wildcard: false,
                    },
                });
            }
        }
    }

    RouteDecision::Synthetic(SyntheticResponse::StatusError {
        status: 404,
        message: "Not Found",
        allow_get_head: false,
    })
}

fn is_single_safe_filename(segment: &str) -> bool {
    !segment.is_empty()
        && !segment.contains('/')
        && !segment.starts_with('.')
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn has_ext_ci(name: &str, ext: &str) -> bool {
    name.len() > ext.len()
        && name[name.len() - ext.len()..].eq_ignore_ascii_case(ext)
}

/// Validates and normalizes an incoming HTTP `Range` header for `bytes=` byte-range requests.
/// Returns `None` for non-byte ranges, malformed characters, or overly long headers so untrusted
/// `Range` values cannot disrupt SigV4 signing or non-range origin requests.
pub fn sanitize_range_header(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return None;
    }
    let prefix = trimmed.get(..6)?;
    if !prefix.eq_ignore_ascii_case("bytes=") {
        return None;
    }
    let spec = &trimmed[6..];
    if spec.is_empty()
        || !spec.bytes().any(|b| b.is_ascii_digit())
        || !spec
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b',' | b' '))
    {
        return None;
    }
    let collapsed = spec.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(format!("bytes={collapsed}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_landing_and_health() {
        assert_eq!(
            classify_request("GET", "/"),
            RouteDecision::Synthetic(SyntheticResponse::LandingHtml)
        );
        assert_eq!(
            classify_request("HEAD", "/health"),
            RouteDecision::Synthetic(SyntheticResponse::HealthJson)
        );
    }

    #[test]
    fn routes_feed_episodes_vtt_chapters_and_artwork() {
        match classify_request("GET", "/feed.xml") {
            RouteDecision::Origin(r) => {
                assert_eq!(r.object_path, "feed.xml");
                assert_eq!(r.policy.surrogate_key, "feed.xml");
                assert_eq!(r.policy.edge_ttl_secs, 300);
            }
            other => panic!("unexpected: {other:?}"),
        }

        match classify_request("GET", "/episodes/2026-11-12-city-council-regular-meeting.mp3") {
            RouteDecision::Origin(r) => {
                assert_eq!(
                    r.object_path,
                    "episodes/2026-11-12-city-council-regular-meeting.mp3"
                );
                assert_eq!(r.policy.surrogate_key, "episodes");
                assert!(r.policy.accept_ranges);
            }
            other => panic!("unexpected: {other:?}"),
        }

        match classify_request("GET", "/transcripts/ep1.vtt") {
            RouteDecision::Origin(r) => {
                assert_eq!(r.policy.content_type, "text/vtt; charset=utf-8");
                assert!(r.policy.cors_wildcard);
            }
            other => panic!("unexpected: {other:?}"),
        }

        match classify_request("GET", "/chapters/ep1.chapters.json") {
            RouteDecision::Origin(r) => {
                assert_eq!(r.policy.content_type, "application/json+chapters; charset=utf-8");
            }
            other => panic!("unexpected: {other:?}"),
        }

        match classify_request("GET", "/artwork/cover.jpg") {
            RouteDecision::Origin(r) => {
                assert_eq!(r.policy.content_type, "image/jpeg");
                assert_eq!(r.policy.surrogate_key, "artwork");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn blocks_manifest_traversal_and_unsafe_methods() {
        assert_eq!(
            classify_request("GET", "/processed_meetings.json"),
            RouteDecision::Synthetic(SyntheticResponse::StatusError {
                status: 403,
                message: "Forbidden",
                allow_get_head: false,
            })
        );
        assert_eq!(
            classify_request("GET", "/episodes/../secret.mp3"),
            RouteDecision::Synthetic(SyntheticResponse::StatusError {
                status: 400,
                message: "Bad Request",
                allow_get_head: false,
            })
        );
        assert_eq!(
            classify_request("POST", "/feed.xml"),
            RouteDecision::Synthetic(SyntheticResponse::StatusError {
                status: 405,
                message: "Method Not Allowed",
                allow_get_head: true,
            })
        );
        assert_eq!(
            classify_request("GET", "/random/unknown.txt"),
            RouteDecision::Synthetic(SyntheticResponse::StatusError {
                status: 404,
                message: "Not Found",
                allow_get_head: false,
            })
        );
    }

    #[test]
    fn validates_and_normalizes_range_headers() {
        assert_eq!(
            sanitize_range_header("bytes=0-1023"),
            Some("bytes=0-1023".to_string())
        );
        assert_eq!(
            sanitize_range_header("  BYTES=0-99,   200-299  "),
            Some("bytes=0-99, 200-299".to_string())
        );
        assert_eq!(
            sanitize_range_header("bytes=-500"),
            Some("bytes=-500".to_string())
        );
        assert_eq!(sanitize_range_header("items=0-5"), None);
        assert_eq!(sanitize_range_header("bytes="), None);
        assert_eq!(sanitize_range_header("bytes=---"), None);
        assert_eq!(sanitize_range_header("bytes=0-9\r\nX-Injected: 1"), None);
        assert_eq!(sanitize_range_header(&format!("bytes={}", "0".repeat(130))), None);
    }
}
