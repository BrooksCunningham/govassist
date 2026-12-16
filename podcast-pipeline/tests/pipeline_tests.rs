use base64::Engine;
use chrono::{NaiveDate, TimeZone, Utc};
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use youngsville_podcast_pipeline::assets::{
    build_chapters_json, compute_turn_timings, render_webvtt,
};
use youngsville_podcast_pipeline::audio::{stitch_and_master_episode, AudioMetadata};
use youngsville_podcast_pipeline::config::{
    AudioConfig, FastlyCdnConfig, FastlyStorageConfig, GeminiConfig, PodcastChannelConfig,
};
use youngsville_podcast_pipeline::fastly::FastlyPurgeClient;
use youngsville_podcast_pipeline::gemini::{
    GeminiClient, SynthesizedChunk, DEFAULT_TTS_SAMPLE_RATE,
};
use youngsville_podcast_pipeline::ingestion::{discover_transcripts, DiscoveryOptions};
use youngsville_podcast_pipeline::rss::{build_rss_feed, validate_feed_xml};
use youngsville_podcast_pipeline::state::{make_episode_guid, ProcessedManifest, PublishedEpisode};
use youngsville_podcast_pipeline::storage::FastlyObjectStorage;

/// Generates a 24 kHz mono 16-bit signed LE sine wave PCM buffer for testing `ffmpeg` mastering.
fn synthetic_pcm_tone(duration_secs: f64, freq_hz: f64) -> Vec<u8> {
    let sample_count = (DEFAULT_TTS_SAMPLE_RATE as f64 * duration_secs) as usize;
    let mut pcm = Vec::with_capacity(sample_count * 2);
    for i in 0..sample_count {
        let t = i as f64 / DEFAULT_TTS_SAMPLE_RATE as f64;
        let sample = (2.0 * std::f64::consts::PI * freq_hz * t).sin() * 12_000.0;
        let s16 = sample as i16;
        pcm.extend_from_slice(&s16.to_le_bytes());
    }
    pcm
}

#[test]
fn discovers_real_youngsville_transcripts_and_matches_agendas() {
    let transcripts_dir = Path::new("../transcriptions");
    if !transcripts_dir.is_dir() {
        return;
    }
    let agendas_dir = Path::new("../scraped_content");
    let meetings = discover_transcripts(
        transcripts_dir,
        agendas_dir.is_dir().then_some(agendas_dir),
        &DiscoveryOptions::default(),
    )
    .expect("discovery should succeed");

    assert!(!meetings.is_empty(), "should discover Youngsville transcripts");

    // Verify 2026-01-08 duplicate livestream vs canonical recording was deduplicated to 1 entry
    let jan_2026: Vec<_> = meetings
        .iter()
        .filter(|m| m.meeting_date == NaiveDate::from_ymd_opt(2026, 1, 8).unwrap())
        .collect();
    assert_eq!(jan_2026.len(), 1, "same-session duplicate should collapse to one meeting");
    assert!(jan_2026[0].is_canonical_recording);
    if agendas_dir.is_dir() {
        assert!(
            !jan_2026[0].matched_agenda_paths.is_empty(),
            "2026-01-08 should match scraped agenda/packet files"
        );
    }
}

#[tokio::test]
async fn stitches_masters_audio_with_ffmpeg_and_builds_valid_rss_vtt_chapters() {
    let tmp = tempfile::tempdir().unwrap();
    let mp3_path = tmp.path().join("2026-11-12-city-council-regular-meeting.mp3");

    let chunks = vec![
        SynthesizedChunk {
            chunk_index: 0,
            turn_indices: vec![0, 1],
            audio_bytes: synthetic_pcm_tone(1.5, 440.0),
            mime_type: "audio/L16;codec=pcm;rate=24000".to_string(),
            sample_rate: DEFAULT_TTS_SAMPLE_RATE,
            channels: 1,
        },
        SynthesizedChunk {
            chunk_index: 1,
            turn_indices: vec![2],
            audio_bytes: synthetic_pcm_tone(1.2, 523.25),
            mime_type: "audio/L16;codec=pcm;rate=24000".to_string(),
            sample_rate: DEFAULT_TTS_SAMPLE_RATE,
            channels: 1,
        },
    ];

    let audio_cfg = AudioConfig {
        ffmpeg_bin: std::env::var("FFMPEG_BIN").unwrap_or_else(|_| "ffmpeg".to_string()),
        ffprobe_bin: std::env::var("FFPROBE_BIN").unwrap_or_else(|_| "ffprobe".to_string()),
        bitrate_kbps: 128,
        channels: 2,
        sample_rate: 44_100,
        target_lufs: -16.0,
        target_tp: -1.0,
        target_lra: 11.0,
    };

    let mastered = stitch_and_master_episode(
        &chunks,
        250,
        &audio_cfg,
        &AudioMetadata {
            title: "Nov 12, 2026 Youngsville City Council Briefing",
            artist: "Youngsville Civic Briefing",
            album: "Youngsville Council Briefing",
            date: "2026-11-12",
        },
        &mp3_path,
    )
    .await
    .expect("ffmpeg stitching and mastering should succeed");

    assert!(mp3_path.exists());
    assert!(mastered.byte_length > 5_000, "MP3 should be non-trivial");
    assert!(
        mastered.duration_seconds >= 2 && mastered.duration_seconds <= 5,
        "expected ~3s duration, got {}s",
        mastered.duration_seconds
    );

    // Build script, VTT, chapters, manifest, and RSS feed
    let script = youngsville_podcast_pipeline::gemini::PodcastScript {
        episode_title: "Nov 12, 2026: Annexation Debate & Verot School Road".into(),
        episode_summary: "Council approves roadway resolutions and debates a 196-acre annexation.".into(),
        show_notes: "<p>Key takeaways from the Nov 12, 2026 Youngsville City Council meeting.</p><ul><li>Resolution 2026-33 passed unanimously.</li></ul>".into(),
        chapters: vec![
            youngsville_podcast_pipeline::gemini::ScriptChapter {
                title: "Welcome & Overview".into(),
                start_turn_index: 0,
                summary: "".into(),
            },
            youngsville_podcast_pipeline::gemini::ScriptChapter {
                title: "Annexation Public Hearing".into(),
                start_turn_index: 2,
                summary: "".into(),
            },
        ],
        turns: vec![
            youngsville_podcast_pipeline::gemini::DialogueTurn {
                speaker: "Maya".into(),
                spoken_text: "Welcome back to Youngsville Council Briefing.".into(),
                delivery_style: Some("warm".into()),
            },
            youngsville_podcast_pipeline::gemini::DialogueTurn {
                speaker: "Caleb".into(),
                spoken_text: "Big infrastructure votes on the agenda tonight.".into(),
                delivery_style: Some("analytical".into()),
            },
            youngsville_podcast_pipeline::gemini::DialogueTurn {
                speaker: "Maya".into(),
                spoken_text: "Let's unpack the annexation public comments next.".into(),
                delivery_style: None,
            },
        ],
    };

    let timings = compute_turn_timings(&script, &mastered.chunk_timings, mastered.duration_exact_secs);
    let vtt = render_webvtt(&timings);
    assert!(vtt.contains("WEBVTT"));
    assert!(vtt.contains("<v Maya>"));
    assert!(vtt.contains("<v Caleb>"));

    let chapters = build_chapters_json(&script, &timings, "Youngsville Civic Briefing");
    assert_eq!(chapters.chapters.len(), 2);
    assert!(chapters.chapters[1].start_time > 1.0);

    let cdn = FastlyCdnConfig {
        public_base_url: "https://podcast.youngsville.example.com".into(),
        service_id: Some("svc_123".into()),
        api_token: Some("tok_456".into()),
        feed_surrogate_key: "feed.xml".into(),
        purge_url_too: false,
        api_base_url: "https://api.fastly.com".into(),
    };
    let channel = PodcastChannelConfig {
        title: "Youngsville Council Briefing".into(),
        link: "https://www.youngsville.us".into(),
        description: "Two-host summaries of Youngsville City Council meetings.".into(),
        language: "en-us".into(),
        author: "Youngsville Civic Briefing".into(),
        owner_name: "Youngsville Civic Briefing".into(),
        owner_email: "podcast@youngsville.example.com".into(),
        category: "Government".into(),
        subcategory: Some("Local".into()),
        artwork_url: "https://podcast.youngsville.example.com/artwork/cover.jpg".into(),
        explicit: false,
        copyright: "© Youngsville Civic Briefing".into(),
        podcast_guid: None,
    };

    let mut manifest = ProcessedManifest::default();
    manifest.upsert(PublishedEpisode {
        meeting_id: "2026-11-12-city-council-regular-meeting".into(),
        guid: make_episode_guid("2026-11-12-city-council-regular-meeting"),
        source_filename: "2026-11-12T550_PM_Council_Meeting_11.12.26.txt".into(),
        transcript_sha256: "deadbeef".into(),
        meeting_date: NaiveDate::from_ymd_opt(2026, 11, 12).unwrap(),
        meeting_title: "City Council Regular Meeting".into(),
        episode_title: script.episode_title.clone(),
        episode_summary: script.episode_summary.clone(),
        show_notes_html: script.show_notes.clone(),
        pub_date: Utc.with_ymd_and_hms(2026, 11, 13, 0, 0, 0).unwrap(),
        audio_object_key: "episodes/2026-11-12-city-council-regular-meeting.mp3".into(),
        audio_url: cdn.public_url("episodes/2026-11-12-city-council-regular-meeting.mp3"),
        audio_bytes: mastered.byte_length,
        duration_seconds: mastered.duration_seconds,
        vtt_object_key: Some("transcripts/2026-11-12-city-council-regular-meeting.vtt".into()),
        vtt_url: Some(cdn.public_url("transcripts/2026-11-12-city-council-regular-meeting.vtt")),
        chapters_object_key: Some(
            "chapters/2026-11-12-city-council-regular-meeting.chapters.json".into(),
        ),
        chapters_url: Some(
            cdn.public_url("chapters/2026-11-12-city-council-regular-meeting.chapters.json"),
        ),
        script_model: "gemini-3.1-pro-preview".into(),
        tts_model: "gemini-3.8-flash-tts".into(),
        included_minutes: true,
        generated_at: Utc::now(),
    });

    let rss_xml = build_rss_feed(&channel, &cdn, &manifest).expect("RSS build should succeed");
    let report = validate_feed_xml(&rss_xml);
    assert!(
        report.is_valid(),
        "RSS feed should be valid Apple Podcasts XML, errors: {:?}",
        report.errors
    );
    assert_eq!(report.item_count, 1);
    assert!(rss_xml.contains(&format!("length=\"{}\"", mastered.byte_length)));
    assert!(rss_xml.contains("isPermaLink=\"false\""));
    assert!(rss_xml.contains("podcast:transcript"));
    assert!(rss_xml.contains("podcast:chapters"));
}

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

/// Minimal in-process HTTP/1.1 mock server for verifying real Gemini, S3, and Fastly API calls.
async fn spawn_mock_server<F>(handler: F) -> (String, Arc<Mutex<Vec<RecordedRequest>>>)
where
    F: Fn(&RecordedRequest) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_clone = recorded.clone();
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let recorded = recorded_clone.clone();
            let handler = handler.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end;
                loop {
                    let n = match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }

                let header_str = String::from_utf8_lossy(&buf[..header_end]);
                let mut lines = header_str.lines();
                let request_line = lines.next().unwrap_or("");
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();

                let mut headers = HashMap::new();
                let mut content_length = 0usize;
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        let key = k.trim().to_ascii_lowercase();
                        let val = v.trim().to_string();
                        if key == "content-length" {
                            content_length = val.parse().unwrap_or(0);
                        }
                        headers.insert(key, val);
                    }
                }

                while buf.len() - header_end < content_length {
                    let n = match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                }

                let body = buf[header_end..].to_vec();
                let req = RecordedRequest {
                    method,
                    path,
                    headers,
                    body,
                };
                let (status, content_type, resp_body) = handler(&req);
                recorded.lock().unwrap().push(req);

                let status_text = match status {
                    200 => "OK",
                    404 => "Not Found",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {status_text}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(&resp_body).await;
            });
        }
    });

    (format!("http://{addr}"), recorded)
}

#[tokio::test]
async fn verifies_gemini_script_and_multispeaker_tts_http_contracts() {
    let pcm_b64 = base64::engine::general_purpose::STANDARD.encode(synthetic_pcm_tone(0.5, 440.0));
    let pcm_b64_clone = pcm_b64.clone();

    let (base_url, recorded) = spawn_mock_server(move |req| {
        if req.path.contains("gemini-3.1-pro-preview:generateContent") {
            let script_json = json!({
                "episode_title": "Youngsville Council: Nov 12, 2026",
                "episode_summary": "Summary of roadway resolutions and annexation.",
                "show_notes": "<p>Show notes</p>",
                "chapters": [{"title": "Intro", "start_turn_index": 0, "summary": "Intro"}],
                "turns": [
                    {"speaker": "Maya", "spoken_text": "Welcome to Youngsville Council Briefing.", "delivery_style": "warm"},
                    {"speaker": "Caleb", "spoken_text": "Glad to be here.", "delivery_style": "upbeat"}
                ]
            });
            let body = json!({
                "candidates": [{
                    "content": { "parts": [{ "text": script_json.to_string() }] }
                }]
            });
            (200, "application/json", body.to_string().into_bytes())
        } else if req.path.contains("gemini-3.8-flash-tts:generateContent") {
            let body = json!({
                "candidates": [{
                    "content": {
                        "parts": [{
                            "inlineData": {
                                "mimeType": "audio/L16;codec=pcm;rate=24000",
                                "data": pcm_b64_clone
                            }
                        }]
                    }
                }]
            });
            (200, "application/json", body.to_string().into_bytes())
        } else {
            (404, "text/plain", b"not found".to_vec())
        }
    })
    .await;

    let cfg = GeminiConfig {
        api_key: Some("test-api-key".into()),
        api_base_url: base_url,
        script_model: "gemini-3.1-pro-preview".into(),
        tts_model: "gemini-3.8-flash-tts".into(),
        host_a_name: "Maya".into(),
        host_a_voice: "Kore".into(),
        host_b_name: "Caleb".into(),
        host_b_voice: "Charon".into(),
        max_chunk_chars: 2200,
        max_chunk_turns: 10,
        chunk_gap_ms: 250,
    };

    let client = GeminiClient::new("test-api-key".into(), cfg).unwrap();
    let meeting = youngsville_podcast_pipeline::ingestion::MeetingTranscript {
        meeting_id: "2026-11-12-city-council-regular-meeting".into(),
        source_filename: "2026-11-12T550_PM_Council_Meeting_11.12.26.txt".into(),
        transcript_path: Path::new("dummy.txt").to_path_buf(),
        meeting_date: NaiveDate::from_ymd_opt(2026, 11, 12).unwrap(),
        meeting_datetime_utc: Utc.with_ymd_and_hms(2026, 11, 13, 0, 0, 0).unwrap(),
        meeting_title: "City Council Regular Meeting".into(),
        is_canonical_recording: false,
        matched_minutes_paths: vec![],
        matched_agenda_paths: vec![],
        file_size_bytes: 100,
    };

    let script = client
        .generate_podcast_script(
            &meeting,
            "Council approved Resolution 2026-33.",
            Some("OFFICIAL MINUTES: Ordinance No. 520-2026 passed 3-2."),
            Some("Agenda item 7.3: Resolution 2026-33."),
        )
        .await
        .expect("script generation should succeed");
    assert_eq!(script.turns.len(), 2);

    let chunks = client
        .synthesize_podcast_audio(&script)
        .await
        .expect("TTS synthesis should succeed");
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].sample_rate, 24_000);

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].headers.get("x-goog-api-key").map(String::as_str), Some("test-api-key"));
    let script_req_body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert_eq!(script_req_body["generationConfig"]["responseMimeType"], "application/json");
    assert!(script_req_body["generationConfig"]["responseSchema"].is_object());
    let prompt_text = script_req_body["contents"][0]["parts"][0]["text"]
        .as_str()
        .expect("prompt text should be present");
    let min_pos = prompt_text
        .find("OFFICIAL APPROVED MEETING MINUTES")
        .expect("prompt should include minutes section");
    let agenda_pos = prompt_text
        .find("OFFICIAL AGENDA / PACKET CONTEXT")
        .expect("prompt should include agenda section");
    let tx_pos = prompt_text
        .find("MEETING TRANSCRIPT")
        .expect("prompt should include transcript section");
    assert!(min_pos < agenda_pos && agenda_pos < tx_pos);

    let tts_req_body: serde_json::Value = serde_json::from_slice(&reqs[1].body).unwrap();
    assert_eq!(tts_req_body["generationConfig"]["responseModalities"][0], "AUDIO");
    assert_eq!(tts_req_body["contents"][0]["parts"][0]["speechMetadata"]["speaker"], "Maya");
    assert_eq!(tts_req_body["contents"][0]["parts"][0]["speechMetadata"]["style"], "warm");
    assert_eq!(tts_req_body["contents"][0]["parts"][1]["speechMetadata"]["speaker"], "Caleb");
    assert_eq!(
        tts_req_body["generationConfig"]["speechConfig"]["multiSpeakerVoiceConfig"]["speakerVoiceConfigs"][0]["voiceConfig"]["prebuiltVoiceConfig"]["voiceName"],
        "Kore"
    );
    assert_eq!(
        tts_req_body["generationConfig"]["speechConfig"]["multiSpeakerVoiceConfig"]["speakerVoiceConfigs"][1]["voiceConfig"]["prebuiltVoiceConfig"]["voiceName"],
        "Charon"
    );
}

#[tokio::test]
async fn verifies_fastly_s3_storage_and_instant_purge_http_contracts() {
    let store: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
    let store_clone = store.clone();

    let (base_url, recorded) = spawn_mock_server(move |req| {
        if req.method == "PUT" {
            store_clone
                .lock()
                .unwrap()
                .insert(req.path.clone(), req.body.clone());
            (200, "text/plain", b"OK".to_vec())
        } else if req.method == "GET" {
            if let Some(data) = store_clone.lock().unwrap().get(&req.path) {
                (200, "application/octet-stream", data.clone())
            } else {
                (404, "application/xml", b"<Error><Code>NoSuchKey</Code></Error>".to_vec())
            }
        } else if req.method == "POST" && req.path.contains("/purge/") {
            (200, "application/json", br#"{"status":"ok","id":"purge-123"}"#.to_vec())
        } else {
            (404, "text/plain", b"not found".to_vec())
        }
    })
    .await;

    let s3 = FastlyObjectStorage::new(FastlyStorageConfig {
        endpoint: base_url.clone(),
        region: "us-east".into(),
        bucket: "youngsville-podcast".into(),
        access_key_id: "TESTKEY".into(),
        secret_access_key: "TESTSECRET".into(),
        key_prefix: String::new(),
    })
    .unwrap();

    // Missing manifest returns None
    assert!(s3
        .get_object_if_exists("processed_meetings.json")
        .await
        .unwrap()
        .is_none());

    // Put and read back
    s3.put_object(
        "feed.xml",
        b"<rss version=\"2.0\"/>".to_vec(),
        "application/rss+xml; charset=utf-8",
        "public, max-age=300",
    )
    .await
    .unwrap();

    let fetched = s3
        .get_object_if_exists("feed.xml")
        .await
        .unwrap()
        .expect("feed.xml should exist");
    assert_eq!(fetched, b"<rss version=\"2.0\"/>");

    // Verify Fastly Instant Purge
    let purge = FastlyPurgeClient::new(FastlyCdnConfig {
        public_base_url: "https://podcast.youngsville.example.com".into(),
        service_id: Some("svc_abc".into()),
        api_token: Some("fastly_secret_token".into()),
        feed_surrogate_key: "feed.xml".into(),
        purge_url_too: true,
        api_base_url: base_url,
    })
    .unwrap();
    purge.purge_feed().await.unwrap();

    let reqs = recorded.lock().unwrap();
    let put_req = reqs.iter().find(|r| r.method == "PUT").unwrap();
    assert_eq!(put_req.path, "/youngsville-podcast/feed.xml");
    assert!(put_req
        .headers
        .get("authorization")
        .unwrap()
        .starts_with("AWS4-HMAC-SHA256 Credential=TESTKEY/"));
    assert_eq!(
        put_req.headers.get("content-type").map(String::as_str),
        Some("application/rss+xml; charset=utf-8")
    );

    let key_purge = reqs
        .iter()
        .find(|r| r.method == "POST" && r.path == "/service/svc_abc/purge/feed.xml")
        .expect("should issue surrogate-key instant purge");
    assert_eq!(
        key_purge.headers.get("fastly-key").map(String::as_str),
        Some("fastly_secret_token")
    );
}
