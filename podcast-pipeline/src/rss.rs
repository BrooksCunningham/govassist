use crate::config::{FastlyCdnConfig, PodcastChannelConfig};
use crate::state::ProcessedManifest;
use anyhow::{Context, Result};
use chrono::Utc;
use quick_xml::events::{BytesCData, BytesDecl, BytesEnd, BytesStart, BytesText, Event};
use quick_xml::{Reader, Writer};
use regex::Regex;
use std::collections::HashSet;
use std::io::Cursor;
use uuid::Uuid;

pub const FEED_KEY: &str = "feed.xml";

/// Podcasting 2.0 UUIDv5 namespace for deriving deterministic channel `<podcast:guid>` values.
const PODCAST_GUID_NAMESPACE: Uuid = Uuid::from_bytes([
    0xea, 0xd4, 0xc2, 0x36, 0xbf, 0x58, 0x58, 0xc6, 0xa2, 0xc6, 0xa6, 0xb2, 0x8d, 0x12, 0x8c,
    0xb6,
]);

/// Generates an Apple Podcasts–compatible RSS 2.0 XML document (`feed.xml`) with `xmlns:itunes`,
/// `xmlns:podcast`, `xmlns:content`, and `xmlns:atom` namespaces from the canonical episode manifest.
pub fn build_rss_feed(
    channel: &PodcastChannelConfig,
    cdn: &FastlyCdnConfig,
    manifest: &ProcessedManifest,
) -> Result<String> {
    let mut writer = Writer::new_with_indent(Cursor::new(Vec::new()), b' ', 2);

    writer.write_event(Event::Decl(BytesDecl::new("1.0", Some("UTF-8"), None)))?;

    let mut rss = BytesStart::new("rss");
    rss.push_attribute(("version", "2.0"));
    rss.push_attribute(("xmlns:itunes", "http://www.itunes.com/dtds/podcast-1.0.dtd"));
    rss.push_attribute(("xmlns:podcast", "https://podcastindex.org/namespace/1.0"));
    rss.push_attribute(("xmlns:content", "http://purl.org/rss/1.0/modules/content/"));
    rss.push_attribute(("xmlns:atom", "http://www.w3.org/2005/Atom"));
    writer.write_event(Event::Start(rss))?;

    writer.write_event(Event::Start(BytesStart::new("channel")))?;

    let feed_self_url = cdn.public_url(FEED_KEY);
    let channel_guid = channel
        .podcast_guid
        .clone()
        .unwrap_or_else(|| derive_podcast_guid(&feed_self_url));

    write_text_elem(&mut writer, "title", &channel.title)?;
    write_text_elem(&mut writer, "link", &channel.link)?;

    let mut atom_link = BytesStart::new("atom:link");
    atom_link.push_attribute(("href", feed_self_url.as_str()));
    atom_link.push_attribute(("rel", "self"));
    atom_link.push_attribute(("type", "application/rss+xml"));
    writer.write_event(Event::Empty(atom_link))?;

    write_text_elem(&mut writer, "language", &channel.language)?;
    write_text_elem(&mut writer, "copyright", &channel.copyright)?;
    write_text_elem(&mut writer, "description", &channel.description)?;
    write_text_elem(&mut writer, "lastBuildDate", &Utc::now().to_rfc2822())?;
    write_text_elem(&mut writer, "generator", "youngsville-podcast-pipeline/0.1.0")?;

    // Apple Podcasts / iTunes channel metadata
    write_text_elem(&mut writer, "itunes:author", &channel.author)?;
    write_text_elem(&mut writer, "itunes:summary", &channel.description)?;
    write_text_elem(&mut writer, "itunes:type", "episodic")?;
    write_text_elem(
        &mut writer,
        "itunes:explicit",
        if channel.explicit { "true" } else { "false" },
    )?;

    writer.write_event(Event::Start(BytesStart::new("itunes:owner")))?;
    write_text_elem(&mut writer, "itunes:name", &channel.owner_name)?;
    write_text_elem(&mut writer, "itunes:email", &channel.owner_email)?;
    writer.write_event(Event::End(BytesEnd::new("itunes:owner")))?;

    let mut image = BytesStart::new("itunes:image");
    image.push_attribute(("href", channel.artwork_url.as_str()));
    writer.write_event(Event::Empty(image))?;

    // Standard RSS <image> mirror for broader podcast client compatibility
    writer.write_event(Event::Start(BytesStart::new("image")))?;
    write_text_elem(&mut writer, "url", &channel.artwork_url)?;
    write_text_elem(&mut writer, "title", &channel.title)?;
    write_text_elem(&mut writer, "link", &channel.link)?;
    writer.write_event(Event::End(BytesEnd::new("image")))?;

    let mut cat = BytesStart::new("itunes:category");
    cat.push_attribute(("text", channel.category.as_str()));
    if let Some(ref sub) = channel.subcategory {
        writer.write_event(Event::Start(cat))?;
        let mut sub_cat = BytesStart::new("itunes:category");
        sub_cat.push_attribute(("text", sub.as_str()));
        writer.write_event(Event::Empty(sub_cat))?;
        writer.write_event(Event::End(BytesEnd::new("itunes:category")))?;
    } else {
        writer.write_event(Event::Empty(cat))?;
    }

    // Podcasting 2.0 channel tags
    write_text_elem(&mut writer, "podcast:guid", &channel_guid)?;
    let mut locked = BytesStart::new("podcast:locked");
    locked.push_attribute(("owner", channel.owner_email.as_str()));
    writer.write_event(Event::Start(locked))?;
    writer.write_event(Event::Text(BytesText::new("no")))?;
    writer.write_event(Event::End(BytesEnd::new("podcast:locked")))?;

    // Episode items (newest pubDate first)
    for ep in manifest.episodes_newest_first() {
        writer.write_event(Event::Start(BytesStart::new("item")))?;

        write_text_elem(&mut writer, "title", &ep.episode_title)?;
        write_text_elem(&mut writer, "itunes:title", &ep.episode_title)?;

        let mut guid = BytesStart::new("guid");
        guid.push_attribute(("isPermaLink", "false"));
        writer.write_event(Event::Start(guid))?;
        writer.write_event(Event::Text(BytesText::new(&ep.guid)))?;
        writer.write_event(Event::End(BytesEnd::new("guid")))?;

        write_text_elem(&mut writer, "pubDate", &ep.pub_date.to_rfc2822())?;
        write_text_elem(&mut writer, "description", &ep.episode_summary)?;
        write_text_elem(&mut writer, "itunes:summary", &ep.episode_summary)?;

        // Rich HTML show notes in <content:encoded> CDATA (sanitized against strict tag allowlist)
        writer.write_event(Event::Start(BytesStart::new("content:encoded")))?;
        let safe_html = sanitize_show_notes_html(&ep.show_notes_html)
            .replace("]]>", "]]]]><![CDATA[>");
        writer.write_event(Event::CData(BytesCData::new(&safe_html)))?;
        writer.write_event(Event::End(BytesEnd::new("content:encoded")))?;

        let mut enclosure = BytesStart::new("enclosure");
        enclosure.push_attribute(("url", ep.audio_url.as_str()));
        let len_str = ep.audio_bytes.to_string();
        enclosure.push_attribute(("length", len_str.as_str()));
        enclosure.push_attribute(("type", "audio/mpeg"));
        writer.write_event(Event::Empty(enclosure))?;

        let dur_str = ep.duration_seconds.to_string();
        write_text_elem(&mut writer, "itunes:duration", &dur_str)?;
        write_text_elem(
            &mut writer,
            "itunes:explicit",
            if channel.explicit { "true" } else { "false" },
        )?;
        write_text_elem(&mut writer, "itunes:episodeType", "full")?;

        if let Some(ref vtt_url) = ep.vtt_url {
            let mut transcript = BytesStart::new("podcast:transcript");
            transcript.push_attribute(("url", vtt_url.as_str()));
            transcript.push_attribute(("type", "text/vtt"));
            transcript.push_attribute(("language", "en"));
            transcript.push_attribute(("rel", "captions"));
            writer.write_event(Event::Empty(transcript))?;
        }

        if let Some(ref chapters_url) = ep.chapters_url {
            let mut chapters = BytesStart::new("podcast:chapters");
            chapters.push_attribute(("url", chapters_url.as_str()));
            chapters.push_attribute(("type", "application/json+chapters"));
            writer.write_event(Event::Empty(chapters))?;
        }

        writer.write_event(Event::End(BytesEnd::new("item")))?;
    }

    writer.write_event(Event::End(BytesEnd::new("channel")))?;
    writer.write_event(Event::End(BytesEnd::new("rss")))?;

    let bytes = writer.into_inner().into_inner();
    let mut xml = String::from_utf8(bytes).context("RSS XML is not valid UTF-8")?;
    xml.push('\n');
    Ok(xml)
}

fn write_text_elem(writer: &mut Writer<Cursor<Vec<u8>>>, tag: &str, text: &str) -> Result<()> {
    writer.write_event(Event::Start(BytesStart::new(tag)))?;
    writer.write_event(Event::Text(BytesText::new(text)))?;
    writer.write_event(Event::End(BytesEnd::new(tag)))?;
    Ok(())
}

/// Derives a Podcasting 2.0 UUIDv5 channel GUID from the normalized feed URL (scheme stripped).
pub fn derive_podcast_guid(feed_url: &str) -> String {
    let stripped = feed_url
        .trim()
        .strip_prefix("https://")
        .or_else(|| feed_url.trim().strip_prefix("http://"))
        .unwrap_or(feed_url.trim())
        .trim_end_matches('/');
    Uuid::new_v5(&PODCAST_GUID_NAMESPACE, stripped.as_bytes()).to_string()
}

/// Summary of Apple Podcasts RSS 2.0 validation checks.
#[derive(Debug, Default)]
pub struct FeedValidationReport {
    pub item_count: usize,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl FeedValidationReport {
    pub fn is_valid(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Validates an RSS 2.0 XML feed string against core Apple Podcasts requirements.
pub fn validate_feed_xml(xml: &str) -> FeedValidationReport {
    let mut report = FeedValidationReport::default();
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut has_rss_2 = false;
    let mut has_itunes_ns = false;
    let mut has_channel_title = false;
    let mut has_channel_desc = false;
    let mut has_channel_lang = false;
    let mut has_channel_image = false;
    let mut has_channel_category = false;
    let mut has_channel_explicit = false;
    let mut has_owner_email = false;

    let mut in_item = false;
    let mut current_tag = String::new();
    let mut seen_guids: HashSet<String> = HashSet::new();

    // Per-item validation state
    let mut item_has_title = false;
    let mut item_has_guid = false;
    let mut item_has_pubdate = false;
    let mut item_has_enclosure = false;
    let mut item_has_duration = false;

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(ref ev @ (Event::Start(ref e) | Event::Empty(ref e))) => {
                let is_empty = matches!(ev, Event::Empty(_));
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();

                if name == "rss" {
                    for attr in e.attributes().flatten() {
                        let k = String::from_utf8_lossy(attr.key.as_ref());
                        let v = attr.unescape_value().unwrap_or_default();
                        if k == "version" && v == "2.0" {
                            has_rss_2 = true;
                        }
                        if k == "xmlns:itunes"
                            && v == "http://www.itunes.com/dtds/podcast-1.0.dtd"
                        {
                            has_itunes_ns = true;
                        }
                    }
                } else if name == "item" {
                    in_item = true;
                    report.item_count += 1;
                    item_has_title = false;
                    item_has_guid = false;
                    item_has_pubdate = false;
                    item_has_enclosure = false;
                    item_has_duration = false;
                } else if !in_item {
                    if name == "itunes:image" {
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == b"href" {
                                let href = attr.unescape_value().unwrap_or_default();
                                if href.starts_with("https://") {
                                    has_channel_image = true;
                                } else {
                                    report.errors.push(format!(
                                        "Channel <itunes:image> href must use HTTPS: '{href}'"
                                    ));
                                }
                            }
                        }
                    } else if name == "itunes:category" {
                        has_channel_category = true;
                    }
                } else if name == "enclosure" {
                    let mut url_ok = false;
                    let mut len_ok = false;
                    let mut type_ok = false;
                    for attr in e.attributes().flatten() {
                        let k = String::from_utf8_lossy(attr.key.as_ref());
                        let v = attr.unescape_value().unwrap_or_default();
                        match k.as_ref() {
                            "url" => {
                                if v.starts_with("https://") {
                                    url_ok = true;
                                } else {
                                    report.errors.push(format!(
                                        "Item {} <enclosure> url must use HTTPS: '{v}'",
                                        report.item_count
                                    ));
                                }
                            }
                            "length" => {
                                if v.parse::<u64>().map(|n| n > 0).unwrap_or(false) {
                                    len_ok = true;
                                } else {
                                    report.errors.push(format!(
                                        "Item {} <enclosure> length must be positive bytes: '{v}'",
                                        report.item_count
                                    ));
                                }
                            }
                            "type" => {
                                if v == "audio/mpeg" {
                                    type_ok = true;
                                } else {
                                    report.warnings.push(format!(
                                        "Item {} <enclosure> type is '{v}' (expected 'audio/mpeg')",
                                        report.item_count
                                    ));
                                    type_ok = true;
                                }
                            }
                            _ => {}
                        }
                    }
                    if url_ok && len_ok && type_ok {
                        item_has_enclosure = true;
                    }
                }

                if !is_empty {
                    current_tag = name;
                }
            }
            Ok(Event::Text(ref e)) => {
                let text = e.unescape().unwrap_or_default().trim().to_string();
                if text.is_empty() {
                    continue;
                }
                if !in_item {
                    match current_tag.as_str() {
                        "title" => has_channel_title = true,
                        "description" => has_channel_desc = true,
                        "language" => has_channel_lang = true,
                        "itunes:explicit" => has_channel_explicit = true,
                        "itunes:email" => {
                            if text.contains('@') {
                                has_owner_email = true;
                            }
                        }
                        _ => {}
                    }
                } else {
                    match current_tag.as_str() {
                        "title" => item_has_title = true,
                        "guid" => {
                            item_has_guid = true;
                            if !seen_guids.insert(text.clone()) {
                                report
                                    .errors
                                    .push(format!("Duplicate episode <guid>: '{text}'"));
                            }
                        }
                        "pubDate" => {
                            if chrono::DateTime::parse_from_rfc2822(&text).is_ok() {
                                item_has_pubdate = true;
                            } else {
                                report.errors.push(format!(
                                    "Item {} has invalid RFC 2822 <pubDate>: '{text}'",
                                    report.item_count
                                ));
                            }
                        }
                        "itunes:duration" => item_has_duration = true,
                        _ => {}
                    }
                }
            }
            Ok(Event::End(ref e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if name == "item" {
                    if !item_has_title {
                        report
                            .errors
                            .push(format!("Item {} missing <title>", report.item_count));
                    }
                    if !item_has_guid {
                        report
                            .errors
                            .push(format!("Item {} missing <guid>", report.item_count));
                    }
                    if !item_has_pubdate {
                        report
                            .errors
                            .push(format!("Item {} missing valid <pubDate>", report.item_count));
                    }
                    if !item_has_enclosure {
                        report.errors.push(format!(
                            "Item {} missing valid <enclosure>",
                            report.item_count
                        ));
                    }
                    if !item_has_duration {
                        report.warnings.push(format!(
                            "Item {} missing <itunes:duration>",
                            report.item_count
                        ));
                    }
                    in_item = false;
                }
                current_tag.clear();
            }
            Ok(Event::Eof) => break,
            Err(err) => {
                report.errors.push(format!("XML parse error: {err}"));
                break;
            }
            _ => {}
        }
        buf.clear();
    }

    if !has_rss_2 {
        report
            .errors
            .push("Missing <rss version=\"2.0\"> root element".to_string());
    }
    if !has_itunes_ns {
        report.errors.push(
            "Missing xmlns:itunes=\"http://www.itunes.com/dtds/podcast-1.0.dtd\"".to_string(),
        );
    }
    if !has_channel_title {
        report.errors.push("Channel missing <title>".to_string());
    }
    if !has_channel_desc {
        report
            .errors
            .push("Channel missing <description>".to_string());
    }
    if !has_channel_lang {
        report.errors.push("Channel missing <language>".to_string());
    }
    if !has_channel_image {
        report
            .errors
            .push("Channel missing HTTPS <itunes:image href=\"...\" />".to_string());
    }
    if !has_channel_category {
        report
            .errors
            .push("Channel missing <itunes:category>".to_string());
    }
    if !has_channel_explicit {
        report
            .errors
            .push("Channel missing <itunes:explicit>".to_string());
    }
    if !has_owner_email {
        report
            .warnings
            .push("Channel missing <itunes:owner><itunes:email>".to_string());
    }
    if report.item_count == 0 {
        report
            .warnings
            .push("Feed has zero <item> episodes (Apple Podcasts requires at least 1 episode before submission)".to_string());
    }

    report
}

/// Sanitizes LLM-generated HTML show notes against a strict structural tag allowlist
/// (`p`, `h3`, `ul`, `li`, `strong`, `em`, `br`) with all attributes stripped, removing
/// `<script>`, `<style>`, comments, event handlers, and arbitrary tags before embedding
/// into `<content:encoded>` CDATA.
pub fn sanitize_show_notes_html(raw: &str) -> String {
    let re_script = Regex::new(r"(?is)<script\b[^>]*>.*?</script\s*>").expect("valid script regex");
    let re_style = Regex::new(r"(?is)<style\b[^>]*>.*?</style\s*>").expect("valid style regex");
    let re_comment = Regex::new(r"(?s)<!--.*?-->").expect("valid comment regex");

    let stripped = re_script.replace_all(raw, "");
    let stripped = re_style.replace_all(&stripped, "");
    let stripped = re_comment.replace_all(&stripped, "");

    let mut out = String::with_capacity(stripped.len());
    let mut rest = stripped.as_ref();

    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        let after_lt = &rest[lt + 1..];
        let Some(gt) = after_lt.find('>') else {
            // Unclosed '<' — escape literally
            out.push_str("&lt;");
            rest = after_lt;
            continue;
        };

        let tag_body = after_lt[..gt].trim();
        rest = &after_lt[gt + 1..];

        let (is_closing, name_part) = if let Some(s) = tag_body.strip_prefix('/') {
            (true, s.trim_start())
        } else {
            (false, tag_body)
        };

        let tag_name: String = name_part
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();

        match tag_name.as_str() {
            "br" => {
                if !is_closing {
                    out.push_str("<br />");
                }
            }
            "p" | "h3" | "ul" | "li" | "strong" | "em" => {
                if is_closing {
                    out.push_str(&format!("</{tag_name}>"));
                } else {
                    out.push_str(&format!("<{tag_name}>"));
                }
            }
            _ => {
                // Disallowed tag (e.g., script, img, iframe, a, svg) — drop tag
            }
        }
    }

    out.push_str(rest);
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_xss_payloads_while_preserving_safe_show_notes_html() {
        let dirty = concat!(
            r#"<h3 onclick="alert(1)">Key Votes</h3>"#,
            r#"<script>alert('xss')</script>"#,
            r#"<style>body{display:none}</style>"#,
            r#"<p class="x">Council passed <strong>Ordinance 520-2026</strong>.<br></p>"#,
            r#"<img src=x onerror="fetch('https://evil.test')">"#,
            r#"<ul><li><a href="javascript:alert(1)">Drainage update</a></li></ul>"#,
            r#"<!-- hidden comment -->"#,
        );

        let clean = sanitize_show_notes_html(dirty);
        assert_eq!(
            clean,
            "<h3>Key Votes</h3><p>Council passed <strong>Ordinance 520-2026</strong>.<br /></p><ul><li>Drainage update</li></ul>"
        );
        assert!(!clean.to_ascii_lowercase().contains("script"));
        assert!(!clean.to_ascii_lowercase().contains("onerror"));
        assert!(!clean.to_ascii_lowercase().contains("onclick"));
        assert!(!clean.to_ascii_lowercase().contains("javascript:"));
        assert!(!clean.contains("<img"));
        assert!(!clean.contains("<a"));
    }
}
