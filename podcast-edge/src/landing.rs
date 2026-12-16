pub const PUBLIC_DOMAIN: &str = "govassist.brookscunningham.com";
pub const FEED_URL: &str = "https://govassist.brookscunningham.com/feed.xml";

pub const HSTS_VALUE: &str = "max-age=31536000; includeSubDomains";
pub const NOSNIFF_VALUE: &str = "nosniff";
pub const REFERRER_POLICY_VALUE: &str = "no-referrer";
pub const FRAME_OPTIONS_VALUE: &str = "DENY";
pub const LANDING_CSP_VALUE: &str =
    "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'";

/// Minimal, accessible HTML5 landing page for `https://govassist.brookscunningham.com/`
/// with RSS autodiscovery `<link rel="alternate" type="application/rss+xml">`.
pub fn render_landing_html() -> &'static str {
    r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Youngsville Council Briefing — Podcast RSS Feed</title>
  <meta name="description" content="Two-host audio briefings summarizing City of Youngsville, Louisiana City Council meetings, votes, public comments, and local impact." />
  <link rel="alternate" type="application/rss+xml" title="Youngsville Council Briefing" href="https://govassist.brookscunningham.com/feed.xml" />
  <style>
    :root { color-scheme: light dark; }
    body {
      font-family: system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
      max-width: 42rem;
      margin: 4rem auto;
      padding: 0 1.25rem;
      line-height: 1.6;
    }
    h1 { margin-bottom: 0.4rem; font-size: 1.9rem; }
    .subtitle { opacity: 0.8; margin-top: 0; }
    .card {
      border: 1px solid color-mix(in srgb, currentColor 18%, transparent);
      border-radius: 12px;
      padding: 1.25rem 1.5rem;
      margin: 1.75rem 0;
    }
    .btn {
      display: inline-block;
      padding: 0.65rem 1.1rem;
      border-radius: 8px;
      background: #0b5fff;
      color: #ffffff;
      text-decoration: none;
      font-weight: 600;
    }
    .btn:hover { background: #0849c7; }
    code {
      display: block;
      margin-top: 0.85rem;
      padding: 0.65rem 0.85rem;
      border-radius: 6px;
      background: color-mix(in srgb, currentColor 8%, transparent);
      word-break: break-all;
      font-size: 0.92rem;
    }
  </style>
</head>
<body>
  <main>
    <h1>Youngsville Council Briefing</h1>
    <p class="subtitle">Automated two-host audio summaries of City of Youngsville, Louisiana City Council meetings.</p>

    <section class="card">
      <p>Subscribe in Apple Podcasts or any podcast player using the RSS feed URL below:</p>
      <a class="btn" href="/feed.xml">Open RSS Feed (feed.xml)</a>
      <code>https://govassist.brookscunningham.com/feed.xml</code>
    </section>
  </main>
</body>
</html>
"#
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn landing_page_includes_rss_autodiscovery_tag() {
        let html = render_landing_html();
        assert!(html.contains(r#"<link rel="alternate" type="application/rss+xml""#));
        assert!(html.contains(FEED_URL));
        assert!(html.contains(r#"href="/feed.xml""#));
        assert!(!html.to_ascii_lowercase().contains("fastly"));
    }
}
