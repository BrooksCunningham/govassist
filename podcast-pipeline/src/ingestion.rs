use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use tracing::{debug, warn};

/// A discovered City Council meeting transcript (with optional matched agenda/packet context).
#[derive(Debug, Clone)]
pub struct MeetingTranscript {
    /// Stable URL-safe identifier (e.g., `2026-11-12-city-council-meeting`).
    pub meeting_id: String,
    /// Original filename in the transcriptions directory.
    pub source_filename: String,
    /// Path to the transcript file on disk.
    pub transcript_path: PathBuf,
    /// Calendar date of the meeting.
    pub meeting_date: NaiveDate,
    /// Approximate UTC timestamp of the meeting start (converted from Youngsville local Central Time).
    pub meeting_datetime_utc: DateTime<Utc>,
    /// Cleaned human-readable meeting title.
    pub meeting_title: String,
    /// Whether this filename matches the canonical published archive format (`THHMM_City_Council_...`).
    pub is_canonical_recording: bool,
    /// Optional paths to matching scraped official approved minutes files for the same date.
    pub matched_minutes_paths: Vec<PathBuf>,
    /// Optional paths to matching scraped agenda/packet files for the same date.
    pub matched_agenda_paths: Vec<PathBuf>,
    /// Transcript file size in bytes.
    pub file_size_bytes: u64,
}

impl MeetingTranscript {
    /// Reads the transcript text and computes its SHA-256 hex digest.
    pub fn read_content_and_hash(&self) -> Result<(String, String)> {
        let raw = fs::read_to_string(&self.transcript_path).with_context(|| {
            format!(
                "Failed to read transcript {}",
                self.transcript_path.display()
            )
        })?;
        let cleaned = clean_whisper_artifacts(&raw);
        let mut hasher = Sha256::new();
        hasher.update(raw.as_bytes());
        let hash = hex::encode(hasher.finalize());
        Ok((cleaned, hash))
    }

    /// Reads any matched official approved minutes files and combines them into a bounded context string.
    pub fn read_minutes_context(&self, max_chars: usize) -> Result<Option<String>> {
        read_combined_docs(
            &self.matched_minutes_paths,
            max_chars,
            "Official minutes context truncated for prompt length",
        )
    }

    /// Reads any matched agenda/packet files and combines them into a bounded context string.
    pub fn read_agenda_context(&self, max_chars: usize) -> Result<Option<String>> {
        read_combined_docs(
            &self.matched_agenda_paths,
            max_chars,
            "Agenda/packet context truncated for prompt length",
        )
    }
}

/// Options controlling transcript discovery and deduplication.
#[derive(Debug, Clone)]
pub struct DiscoveryOptions {
    pub since: Option<NaiveDate>,
    pub meeting_filter: Option<String>,
    pub dedup_same_day: bool,
}

impl Default for DiscoveryOptions {
    fn default() -> Self {
        Self {
            since: None,
            meeting_filter: None,
            dedup_same_day: true,
        }
    }
}

/// Discovers meeting transcripts in `transcripts_dir`, parses dates/titles, optionally matches
/// agenda/packet documents from `agendas_dir`, and deduplicates same-meeting livestream duplicates.
pub fn discover_transcripts(
    transcripts_dir: &Path,
    agendas_dir: Option<&Path>,
    options: &DiscoveryOptions,
) -> Result<Vec<MeetingTranscript>> {
    if !transcripts_dir.is_dir() {
        anyhow::bail!(
            "Transcripts directory does not exist: {}",
            transcripts_dir.display()
        );
    }

    let docs_index = build_docs_index(agendas_dir);
    let mut discovered = Vec::new();

    for entry in fs::read_dir(transcripts_dir)
        .with_context(|| format!("Failed to read directory {}", transcripts_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_txt = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("txt"))
            .unwrap_or(false);
        if !is_txt {
            continue;
        }

        let filename = match path.file_name().and_then(|n| n.to_str()) {
            Some(name) => name.to_string(),
            None => continue,
        };

        let meta = entry.metadata()?;
        if meta.len() == 0 {
            debug!("Skipping empty transcript file: {filename}");
            continue;
        }

        match parse_transcript_filename(&filename) {
            Some(parsed) => {
                let (matched_minutes_paths, matched_agenda_paths) = docs_index
                    .get(&parsed.meeting_date)
                    .map(|date_docs| {
                        (
                            select_docs_for_meeting(&date_docs.minutes, &parsed.meeting_title),
                            select_docs_for_meeting(&date_docs.agendas, &parsed.meeting_title),
                        )
                    })
                    .unwrap_or_default();

                discovered.push(MeetingTranscript {
                    meeting_id: parsed.meeting_id,
                    source_filename: filename,
                    transcript_path: path,
                    meeting_date: parsed.meeting_date,
                    meeting_datetime_utc: parsed.meeting_datetime_utc,
                    meeting_title: parsed.meeting_title,
                    is_canonical_recording: parsed.is_canonical_recording,
                    matched_minutes_paths,
                    matched_agenda_paths,
                    file_size_bytes: meta.len(),
                });
            }
            None => {
                warn!("Skipping transcript with unrecognized filename format: {filename}");
            }
        }
    }

    // Apply --since filter
    if let Some(since_date) = options.since {
        discovered.retain(|m| m.meeting_date >= since_date);
    }

    // Apply --meeting filter (matches meeting_id, exact filename, or filename stem)
    if let Some(ref filter) = options.meeting_filter {
        let needle = filter.trim().to_lowercase();
        discovered.retain(|m| {
            m.meeting_id.to_lowercase() == needle
                || m.source_filename.to_lowercase() == needle
                || m.source_filename
                    .trim_end_matches(".txt")
                    .to_lowercase()
                    == needle
                || m.source_filename.to_lowercase().contains(&needle)
        });
    } else if options.dedup_same_day {
        discovered = deduplicate_same_session(discovered);
    }

    // Sort newest meeting first
    discovered.sort_by(|a, b| {
        b.meeting_datetime_utc
            .cmp(&a.meeting_datetime_utc)
            .then_with(|| a.source_filename.cmp(&b.source_filename))
    });

    Ok(discovered)
}

#[derive(Debug, Clone)]
pub struct ParsedFilename {
    pub meeting_id: String,
    pub meeting_date: NaiveDate,
    pub meeting_datetime_utc: DateTime<Utc>,
    pub meeting_title: String,
    pub is_canonical_recording: bool,
}

/// Parses Govassist transcript filenames across both real-world archive conventions:
/// 1. 24-hour canonical: `2024-01-11T1800_City_Council_Regular_Meeting.txt`
/// 2. 12-hour stream:    `2025-02-13T555_PM_2.13.25_Council_Meeting.txt`
///                       `2025-08-22T857_AM_Spec_Council_Meeting_8.22.25.txt`
/// 3. Generic dated:     `2026-05-14_Special_Session.txt`
pub fn parse_transcript_filename(filename: &str) -> Option<ParsedFilename> {
    let stem = filename
        .strip_suffix(".txt")
        .or_else(|| filename.strip_suffix(".TXT"))
        .unwrap_or(filename);

    // Pattern 1: YYYY-MM-DDTHMM_AM|PM_<rest> (e.g. 2025-01-09T559_PM_01.09.2025)
    let re_12h = Regex::new(
        r"^(\d{4}-\d{2}-\d{2})T(\d{1,2})(\d{2})_(AM|PM)(?:_(.*))?$",
    )
    .expect("valid 12h regex");

    // Pattern 2: YYYY-MM-DDTHHMM_<rest> (e.g. 2024-01-11T1800_City_Council_Regular_Meeting)
    let re_24h =
        Regex::new(r"^(\d{4}-\d{2}-\d{2})T(\d{2})(\d{2})_(.*)$").expect("valid 24h regex");

    // Pattern 3: YYYY-MM-DD_<rest>
    let re_date_only = Regex::new(r"^(\d{4}-\d{2}-\d{2})[_\- ]+(.*)$").expect("valid date regex");

    if let Some(caps) = re_12h.captures(stem) {
        let date = NaiveDate::parse_from_str(&caps[1], "%Y-%m-%d").ok()?;
        let mut hour: u32 = caps[2].parse().ok()?;
        let min: u32 = caps[3].parse().ok()?;
        let meridiem = &caps[4];
        if hour == 12 {
            hour = if meridiem == "AM" { 0 } else { 12 };
        } else if meridiem == "PM" {
            hour += 12;
        }
        let time = NaiveTime::from_hms_opt(hour.min(23), min.min(59), 0)?;
        let raw_title = caps.get(5).map(|m| m.as_str()).unwrap_or("");
        let title = normalize_meeting_title(raw_title);
        let slug = slugify_title(&title);
        let meeting_id = format!("{}-{slug}", date.format("%Y-%m-%d"));
        return Some(ParsedFilename {
            meeting_id,
            meeting_date: date,
            meeting_datetime_utc: youngsville_local_to_utc(date, time),
            meeting_title: title,
            is_canonical_recording: false,
        });
    }

    if let Some(caps) = re_24h.captures(stem) {
        let date = NaiveDate::parse_from_str(&caps[1], "%Y-%m-%d").ok()?;
        let hour: u32 = caps[2].parse().ok()?;
        let min: u32 = caps[3].parse().ok()?;
        let time = NaiveTime::from_hms_opt(hour.min(23), min.min(59), 0)?;
        let raw_title = &caps[4];
        let title = normalize_meeting_title(raw_title);
        let slug = slugify_title(&title);
        let meeting_id = format!("{}-{slug}", date.format("%Y-%m-%d"));
        return Some(ParsedFilename {
            meeting_id,
            meeting_date: date,
            meeting_datetime_utc: youngsville_local_to_utc(date, time),
            meeting_title: title,
            is_canonical_recording: true,
        });
    }

    if let Some(caps) = re_date_only.captures(stem) {
        let date = NaiveDate::parse_from_str(&caps[1], "%Y-%m-%d").ok()?;
        let time = NaiveTime::from_hms_opt(18, 0, 0)?;
        let title = normalize_meeting_title(&caps[2]);
        let slug = slugify_title(&title);
        let meeting_id = format!("{}-{slug}", date.format("%Y-%m-%d"));
        return Some(ParsedFilename {
            meeting_id,
            meeting_date: date,
            meeting_datetime_utc: youngsville_local_to_utc(date, time),
            meeting_title: title,
            is_canonical_recording: true,
        });
    }

    None
}

/// Converts a Youngsville, Louisiana local date/time (US Central Time: CST UTC-6 / CDT UTC-5) to UTC.
fn youngsville_local_to_utc(date: NaiveDate, time: NaiveTime) -> DateTime<Utc> {
    let naive = NaiveDateTime::new(date, time);
    // Approximate US Central Daylight Time (2nd Sunday in March to 1st Sunday in November)
    let is_dst = match date.month() {
        4..=10 => true,
        3 => date.day() >= 10,
        11 => date.day() < 4,
        _ => false,
    };
    let offset_hours = if is_dst { 5 } else { 6 };
    Utc.from_utc_datetime(&(naive + chrono::Duration::hours(offset_hours)))
}

/// Cleans raw filename title fragments (like `5.8.25_Council_Meeting` or `Spec_Council_Meeting_8.22.25`)
/// into readable meeting titles.
fn normalize_meeting_title(raw: &str) -> String {
    // Convert underscores to spaces first so embedded dates like `_11.12.26` have word boundaries
    let spaced = raw.replace("__", " / ").replace('_', " ");
    // Strip embedded dates like `01.09.2025`, `2.13.25`, `11.12.26`
    let re_embedded_date = Regex::new(r"(?i)\b\d{1,2}\.\d{1,2}\.\d{2,4}\b").expect("valid regex");
    let cleaned = re_embedded_date.replace_all(&spaced, " ");

    let tokens: Vec<String> = cleaned
        .split_whitespace()
        .map(|tok| match tok.to_lowercase().as_str() {
            "spec" | "spec." => "Special".to_string(),
            "council" => "Council".to_string(),
            "meeting" => "Meeting".to_string(),
            "city" => "City".to_string(),
            _ => tok.to_string(),
        })
        .collect();

    let joined = tokens.join(" ").trim().to_string();
    if joined.is_empty() {
        return "City Council Regular Meeting".to_string();
    }

    // Normalize shorthand titles like "Council" or "Council Meeting" or "Special Council Meeting"
    match joined.to_lowercase().as_str() {
        "council" | "council meeting" => "City Council Regular Meeting".to_string(),
        "special council meeting" | "special council" => "City Council Special Meeting".to_string(),
        _ => joined,
    }
}

fn slugify_title(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut prev_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "council-meeting".to_string()
    } else {
        trimmed
    }
}

/// Deduplicates duplicate recordings of the same council session (for example, when both
/// `2026-01-08T1800_City_Council_Regular_Meeting.txt` and `2026-01-08T552_PM_Council_1.8.2025.txt`
/// exist for the same meeting). Distinct meetings on the same day (e.g. a 17:45 Preliminary Plat
/// Public Hearing and an 18:00 City Council Regular Meeting) have different `meeting_id`s and are
/// both preserved.
fn deduplicate_same_session(items: Vec<MeetingTranscript>) -> Vec<MeetingTranscript> {
    let mut by_id: HashMap<String, MeetingTranscript> = HashMap::new();

    for item in items {
        match by_id.get(&item.meeting_id) {
            None => {
                by_id.insert(item.meeting_id.clone(), item);
            }
            Some(existing) => {
                let replace = match (item.is_canonical_recording, existing.is_canonical_recording) {
                    (true, false) => true,
                    (false, true) => false,
                    _ => item.file_size_bytes > existing.file_size_bytes,
                };
                if replace {
                    debug!(
                        "Deduplicating same session '{}': preferring '{}' over '{}'",
                        item.meeting_id, item.source_filename, existing.source_filename
                    );
                    by_id.insert(item.meeting_id.clone(), item);
                } else {
                    debug!(
                        "Deduplicating same session '{}': keeping '{}' over '{}'",
                        item.meeting_id, existing.source_filename, item.source_filename
                    );
                }
            }
        }
    }

    by_id.into_values().collect()
}

#[derive(Debug, Default)]
struct DateDocs {
    minutes: Vec<PathBuf>,
    agendas: Vec<PathBuf>,
}

fn read_combined_docs(
    paths: &[PathBuf],
    max_chars: usize,
    truncation_note: &str,
) -> Result<Option<String>> {
    if paths.is_empty() {
        return Ok(None);
    }

    let mut combined = String::new();
    for path in paths {
        match fs::read_to_string(path) {
            Ok(text) => {
                if !combined.is_empty() {
                    combined.push_str("\n\n---\n\n");
                }
                combined.push_str(&text);
            }
            Err(err) => {
                warn!("Could not read matched meeting document {}: {err}", path.display());
            }
        }
    }

    if combined.trim().is_empty() {
        return Ok(None);
    }

    if combined.chars().count() > max_chars {
        let truncated: String = combined.chars().take(max_chars).collect();
        Ok(Some(format!("{truncated}\n\n[{truncation_note}]")))
    } else {
        Ok(Some(combined))
    }
}

/// Filters same-day documents by meeting kind (`special`, `public_hearing`, `regular`) when
/// multiple meetings occurred on the same calendar date; falls back to all date-matched files.
fn select_docs_for_meeting(paths: &[PathBuf], meeting_title: &str) -> Vec<PathBuf> {
    if paths.len() <= 1 {
        return paths.to_vec();
    }

    let title_lower = meeting_title.to_ascii_lowercase();
    let kind_token = if title_lower.contains("special") {
        Some("special")
    } else if title_lower.contains("public hearing") {
        Some("public_hearing")
    } else if title_lower.contains("regular") {
        Some("regular")
    } else {
        None
    };

    if let Some(token) = kind_token {
        let filtered: Vec<PathBuf> = paths
            .iter()
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.to_ascii_lowercase().contains(token))
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        if !filtered.is_empty() {
            return filtered;
        }
    }

    paths.to_vec()
}

/// Builds a map of `NaiveDate -> DateDocs` separating official minutes from agendas/packets.
fn build_docs_index(docs_dir: Option<&Path>) -> HashMap<NaiveDate, DateDocs> {
    let mut index: HashMap<NaiveDate, DateDocs> = HashMap::new();
    let Some(dir) = docs_dir else {
        return index;
    };
    if !dir.is_dir() {
        return index;
    }

    let re_date = Regex::new(r"^(\d{4}-\d{2}-\d{2})").expect("valid date prefix regex");
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            if !lower.ends_with(".txt") {
                continue;
            }
            if let Some(caps) = re_date.captures(name) {
                if let Ok(date) = NaiveDate::parse_from_str(&caps[1], "%Y-%m-%d") {
                    let entry_docs = index.entry(date).or_default();
                    if lower.contains("minutes") {
                        entry_docs.minutes.push(path);
                    } else {
                        entry_docs.agendas.push(path);
                    }
                }
            }
        }
    }

    for date_docs in index.values_mut() {
        date_docs.minutes.sort();
        date_docs.agendas.sort();
    }

    index
}

/// Removes repetitive Whisper silence hallucinations (e.g. leading `"you you you you..."`)
/// while preserving all actual meeting dialogue.
pub fn clean_whisper_artifacts(raw: &str) -> String {
    let re_repeated_you = Regex::new(r"(?i)(?:\b(?:you|thank you)\b[\s,\.]*){5,}")
        .expect("valid whisper artifact regex");
    let cleaned = re_repeated_you.replace_all(raw, " ");
    let re_ws = Regex::new(r"\s{2,}").expect("valid whitespace regex");
    re_ws.replace_all(cleaned.trim(), " ").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_canonical_24h_filename() {
        let p = parse_transcript_filename("2024-01-11T1800_City_Council_Regular_Meeting.txt")
            .expect("should parse");
        assert_eq!(p.meeting_date, NaiveDate::from_ymd_opt(2024, 1, 11).unwrap());
        assert_eq!(p.meeting_title, "City Council Regular Meeting");
        assert_eq!(p.meeting_id, "2024-01-11-city-council-regular-meeting");
        assert!(p.is_canonical_recording);
    }

    #[test]
    fn parses_12h_stream_filenames() {
        let p1 = parse_transcript_filename("2026-11-12T550_PM_Council_Meeting_11.12.26.txt")
            .expect("should parse");
        assert_eq!(p1.meeting_date, NaiveDate::from_ymd_opt(2026, 11, 12).unwrap());
        assert_eq!(p1.meeting_title, "City Council Regular Meeting");
        assert_eq!(p1.meeting_id, "2026-11-12-city-council-regular-meeting");
        assert!(!p1.is_canonical_recording);

        let p2 = parse_transcript_filename("2025-08-22T857_AM_Spec_Council_Meeting_8.22.25.txt")
            .expect("should parse");
        assert_eq!(p2.meeting_date, NaiveDate::from_ymd_opt(2025, 8, 22).unwrap());
        assert_eq!(p2.meeting_title, "City Council Special Meeting");
        assert_eq!(p2.meeting_id, "2025-08-22-city-council-special-meeting");
    }

    #[test]
    fn cleans_whisper_you_hallucinations() {
        let raw = " you you you you you you you you Lord, I pray that we let thanksgiving...";
        let cleaned = clean_whisper_artifacts(raw);
        assert!(cleaned.starts_with("Lord, I pray"));
    }

    #[test]
    fn separates_minutes_from_agendas_and_matches_meeting_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let tx_dir = tmp.path().join("transcriptions");
        let docs_dir = tmp.path().join("meeting_documents");
        fs::create_dir_all(&tx_dir).unwrap();
        fs::create_dir_all(&docs_dir).unwrap();

        fs::write(
            tx_dir.join("2026-11-12T550_PM_Council_Meeting_11.12.26.txt"),
            "Transcript text for Nov 12.",
        )
        .unwrap();
        fs::write(
            docs_dir.join("2026-11-12_regular_minutes.txt"),
            "Official minutes: Ordinance No. 520-2026 passed 3-2.",
        )
        .unwrap();
        fs::write(
            docs_dir.join("2026-11-12_special_minutes.txt"),
            "Special meeting minutes.",
        )
        .unwrap();
        fs::write(
            docs_dir.join("2026-11-12_regular_agenda.txt"),
            "Agenda text for Nov 12.",
        )
        .unwrap();

        let meetings =
            discover_transcripts(&tx_dir, Some(&docs_dir), &DiscoveryOptions::default()).unwrap();
        assert_eq!(meetings.len(), 1);
        assert_eq!(meetings[0].matched_minutes_paths.len(), 1);
        assert!(meetings[0].matched_minutes_paths[0]
            .to_string_lossy()
            .contains("2026-11-12_regular_minutes.txt"));
        assert_eq!(meetings[0].matched_agenda_paths.len(), 1);

        let min_ctx = meetings[0].read_minutes_context(24_000).unwrap().unwrap();
        assert!(min_ctx.contains("Ordinance No. 520-2026"));
        let ag_ctx = meetings[0].read_agenda_context(16_000).unwrap().unwrap();
        assert!(ag_ctx.contains("Agenda text"));
    }
}
