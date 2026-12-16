use crate::audio::ChunkTiming;
use crate::gemini::PodcastScript;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Estimated per-turn timing anchored to measured TTS chunk durations.
#[derive(Debug, Clone)]
pub struct TurnTiming {
    pub turn_index: usize,
    pub speaker: String,
    pub text: String,
    pub start_secs: f64,
    pub end_secs: f64,
}

/// Podcasting 2.0 JSON Chapters format (spec v1.2.0).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PodcastChaptersFile {
    pub version: String,
    pub author: String,
    pub title: String,
    pub chapters: Vec<PodcastChapterEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PodcastChapterEntry {
    #[serde(rename = "startTime")]
    pub start_time: f64,
    pub title: String,
}

/// Estimates per-turn start/end timestamps by distributing each stitched TTS chunk's real
/// measured duration across its turns proportionally to spoken character length.
pub fn compute_turn_timings(
    script: &PodcastScript,
    chunk_timings: &[ChunkTiming],
    total_duration_secs: f64,
) -> Vec<TurnTiming> {
    let mut results = Vec::with_capacity(script.turns.len());
    let mut by_turn: HashMap<usize, (f64, f64)> = HashMap::new();

    for ct in chunk_timings {
        let chunk_dur = (ct.end_secs - ct.start_secs).max(0.1);
        let weights: Vec<f64> = ct
            .turn_indices
            .iter()
            .map(|&idx| {
                script
                    .turns
                    .get(idx)
                    .map(|t| clean_caption_text(&t.spoken_text).chars().count().max(10) as f64)
                    .unwrap_or(10.0)
            })
            .collect();
        let total_weight: f64 = weights.iter().sum::<f64>().max(1.0);

        let mut cursor = ct.start_secs;
        for (&turn_idx, weight) in ct.turn_indices.iter().zip(weights.iter()) {
            let dur = chunk_dur * (weight / total_weight);
            let end = (cursor + dur).min(total_duration_secs.max(ct.end_secs));
            by_turn.insert(turn_idx, (cursor, end));
            cursor = end;
        }
    }

    // Scale gently if final mastered MP3 duration differs slightly from raw PCM sum
    let raw_end = chunk_timings
        .last()
        .map(|c| c.end_secs)
        .unwrap_or(total_duration_secs)
        .max(0.1);
    let scale = if total_duration_secs > 0.1 {
        total_duration_secs / raw_end
    } else {
        1.0
    };

    for (idx, turn) in script.turns.iter().enumerate() {
        let (start, end) = by_turn
            .get(&idx)
            .copied()
            .unwrap_or((0.0, total_duration_secs));
        results.push(TurnTiming {
            turn_index: idx,
            speaker: turn.speaker.clone(),
            text: clean_caption_text(&turn.spoken_text),
            start_secs: (start * scale).max(0.0),
            end_secs: (end * scale).max(start * scale + 0.1),
        });
    }

    results
}

/// Renders an Apple Podcasts–compatible WebVTT (`.vtt`) caption file with `<v Speaker>` voice tags.
pub fn render_webvtt(turn_timings: &[TurnTiming]) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for (cue_idx, turn) in turn_timings.iter().enumerate() {
        let start = format_vtt_timestamp(turn.start_secs);
        let end = format_vtt_timestamp(turn.end_secs);
        let speaker = sanitize_vtt_speaker(&turn.speaker);
        let text = sanitize_vtt_text(&turn.text);
        out.push_str(&format!(
            "{}\n{} --> {}\n<v {}>{}\n\n",
            cue_idx + 1,
            start,
            end,
            speaker,
            text
        ));
    }
    out
}

/// Builds a Podcasting 2.0 JSON Chapters document (`version: "1.2.0"`) anchored to actual turn timings.
pub fn build_chapters_json(
    script: &PodcastScript,
    turn_timings: &[TurnTiming],
    author: &str,
) -> PodcastChaptersFile {
    let mut chapters = Vec::new();
    for ch in &script.chapters {
        let start_time = turn_timings
            .get(ch.start_turn_index)
            .map(|t| (t.start_secs * 10.0).round() / 10.0)
            .unwrap_or(0.0);
        chapters.push(PodcastChapterEntry {
            start_time,
            title: ch.title.clone(),
        });
    }
    if chapters.is_empty() {
        chapters.push(PodcastChapterEntry {
            start_time: 0.0,
            title: script.episode_title.clone(),
        });
    }

    PodcastChaptersFile {
        version: "1.2.0".to_string(),
        author: author.to_string(),
        title: script.episode_title.clone(),
        chapters,
    }
}

/// Strips inline TTS-only tags (of any length), stray angle brackets, newlines, and WebVTT
/// cue separators (`-->`) so captions render as clean, single-line prose without cue injection.
fn clean_caption_text(spoken: &str) -> String {
    sanitize_vtt_text(spoken)
}

fn sanitize_vtt_text(raw: &str) -> String {
    let re_tags = Regex::new(r"<[^>]*>").expect("valid cue regex");
    let re_ws = Regex::new(r"\s+").expect("valid ws regex");
    let stripped = re_tags.replace_all(raw, " ");
    let no_arrows = stripped.replace("-->", "- ->").replace(['<', '>'], "");
    re_ws.replace_all(no_arrows.trim(), " ").to_string()
}

fn sanitize_vtt_speaker(raw: &str) -> String {
    let cleaned = raw.replace("-->", "").replace(['<', '>', '\r', '\n'], " ");
    let trimmed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if trimmed.is_empty() {
        "Host".to_string()
    } else {
        trimmed
    }
}

fn format_vtt_timestamp(secs: f64) -> String {
    let total_ms = (secs.max(0.0) * 1000.0).round() as u64;
    let hours = total_ms / 3_600_000;
    let mins = (total_ms % 3_600_000) / 60_000;
    let seconds = (total_ms % 60_000) / 1000;
    let millis = total_ms % 1000;
    format!("{hours:02}:{mins:02}:{seconds:02}.{millis:03}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gemini::{DialogueTurn, ScriptChapter};

    #[test]
    fn generates_valid_webvtt_and_chapters() {
        let script = PodcastScript {
            episode_title: "Youngsville Council: Nov 12, 2026".into(),
            episode_summary: "Summary".into(),
            show_notes: "<p>Notes</p>".into(),
            chapters: vec![
                ScriptChapter {
                    title: "Opening".into(),
                    start_turn_index: 0,
                    summary: "".into(),
                },
                ScriptChapter {
                    title: "Roadway Resolution".into(),
                    start_turn_index: 1,
                    summary: "".into(),
                },
            ],
            turns: vec![
                DialogueTurn {
                    speaker: "Maya".into(),
                    spoken_text: "Welcome back <short pause> to Youngsville Council Briefing.".into(),
                    delivery_style: None,
                },
                DialogueTurn {
                    speaker: "Caleb".into(),
                    spoken_text: "Big votes tonight on Verot School Road.".into(),
                    delivery_style: None,
                },
            ],
        };

        let chunk_timings = vec![ChunkTiming {
            chunk_index: 0,
            turn_indices: vec![0, 1],
            start_secs: 0.0,
            end_secs: 10.0,
        }];

        let timings = compute_turn_timings(&script, &chunk_timings, 10.0);
        let vtt = render_webvtt(&timings);
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt.contains("<v Maya>Welcome back to Youngsville Council Briefing."));
        assert!(vtt.contains("<v Caleb>Big votes tonight on Verot School Road."));

        let chapters = build_chapters_json(&script, &timings, "Youngsville Civic Briefing");
        assert_eq!(chapters.version, "1.2.0");
        assert_eq!(chapters.chapters.len(), 2);
        assert_eq!(chapters.chapters[0].start_time, 0.0);
        assert!(chapters.chapters[1].start_time > 0.0);
    }

    #[test]
    fn sanitizes_webvtt_cue_injection_and_long_tags() {
        let timings = vec![TurnTiming {
            turn_index: 0,
            speaker: "Maya\n00:00:01.000 --> 00:00:02.000<script>".into(),
            text: "Line one\n\n00:00:05.000 --> 00:00:09.000\n<c.evil_very_long_class_name_over_30_chars>Injected</c>".into(),
            start_secs: 0.0,
            end_secs: 4.0,
        }];
        let vtt = render_webvtt(&timings);
        // Only one valid WebVTT timing arrow line should exist (the real cue header)
        assert_eq!(vtt.matches("-->").count(), 1);
        assert!(!vtt.contains("<c.evil"));
        assert!(!vtt.contains("<script>"));
    }
}
