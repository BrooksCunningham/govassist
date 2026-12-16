use anyhow::{bail, Context, Result};
use std::env;
use std::fmt;
use std::path::PathBuf;

/// Top-level runtime configuration loaded from environment variables (and `.env` if present).
#[derive(Debug, Clone)]
pub struct PipelineConfig {
    pub transcripts_dir: PathBuf,
    pub agendas_dir: Option<PathBuf>,
    pub local_output_dir: PathBuf,
    pub gemini: GeminiConfig,
    pub audio: AudioConfig,
    pub storage: Option<FastlyStorageConfig>,
    pub cdn: FastlyCdnConfig,
    pub channel: PodcastChannelConfig,
}

#[derive(Clone)]
pub struct GeminiConfig {
    pub api_key: Option<String>,
    pub api_base_url: String,
    pub script_model: String,
    pub tts_model: String,
    pub host_a_name: String,
    pub host_a_voice: String,
    pub host_b_name: String,
    pub host_b_voice: String,
    pub max_chunk_chars: usize,
    pub max_chunk_turns: usize,
    pub chunk_gap_ms: u32,
}

impl fmt::Debug for GeminiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiConfig")
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("api_base_url", &self.api_base_url)
            .field("script_model", &self.script_model)
            .field("tts_model", &self.tts_model)
            .field("host_a_name", &self.host_a_name)
            .field("host_a_voice", &self.host_a_voice)
            .field("host_b_name", &self.host_b_name)
            .field("host_b_voice", &self.host_b_voice)
            .field("max_chunk_chars", &self.max_chunk_chars)
            .field("max_chunk_turns", &self.max_chunk_turns)
            .field("chunk_gap_ms", &self.chunk_gap_ms)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct AudioConfig {
    pub ffmpeg_bin: String,
    pub ffprobe_bin: String,
    pub bitrate_kbps: u32,
    pub channels: u8,
    pub sample_rate: u32,
    pub target_lufs: f64,
    pub target_tp: f64,
    pub target_lra: f64,
}

#[derive(Clone)]
pub struct FastlyStorageConfig {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub key_prefix: String,
}

impl fmt::Debug for FastlyStorageConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FastlyStorageConfig")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("access_key_id", &"[REDACTED]")
            .field("secret_access_key", &"[REDACTED]")
            .field("key_prefix", &self.key_prefix)
            .finish()
    }
}

#[derive(Clone)]
pub struct FastlyCdnConfig {
    pub public_base_url: String,
    pub service_id: Option<String>,
    pub api_token: Option<String>,
    pub feed_surrogate_key: String,
    pub purge_url_too: bool,
    pub api_base_url: String,
}

impl fmt::Debug for FastlyCdnConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FastlyCdnConfig")
            .field("public_base_url", &self.public_base_url)
            .field("service_id", &self.service_id.as_ref().map(|_| "[REDACTED]"))
            .field("api_token", &self.api_token.as_ref().map(|_| "[REDACTED]"))
            .field("feed_surrogate_key", &self.feed_surrogate_key)
            .field("purge_url_too", &self.purge_url_too)
            .field("api_base_url", &self.api_base_url)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct PodcastChannelConfig {
    pub title: String,
    pub link: String,
    pub description: String,
    pub language: String,
    pub author: String,
    pub owner_name: String,
    pub owner_email: String,
    pub category: String,
    pub subcategory: Option<String>,
    pub artwork_url: String,
    pub explicit: bool,
    pub copyright: String,
    pub podcast_guid: Option<String>,
}

impl FastlyStorageConfig {
    /// Joins the configured key prefix with a relative object key, ensuring no leading slash.
    pub fn object_key(&self, relative_key: &str) -> String {
        let rel = relative_key.trim_start_matches('/');
        let prefix = self.key_prefix.trim_matches('/');
        if prefix.is_empty() {
            rel.to_string()
        } else {
            format!("{prefix}/{rel}")
        }
    }
}

impl FastlyCdnConfig {
    /// Builds the public HTTPS CDN URL for a relative asset path (e.g. `episodes/foo.mp3`).
    pub fn public_url(&self, relative_path: &str) -> String {
        let base = self.public_base_url.trim_end_matches('/');
        let rel = relative_path.trim_start_matches('/');
        format!("{base}/{rel}")
    }
}

impl PipelineConfig {
    /// Loads configuration from environment variables (reading `.env` first if present).
    pub fn from_env(
        transcripts_override: Option<PathBuf>,
        agendas_override: Option<PathBuf>,
        output_override: Option<PathBuf>,
    ) -> Result<Self> {
        let _ = dotenvy::dotenv();

        let transcripts_dir = transcripts_override
            .or_else(|| env_opt("TRANSCRIPTS_DIR").map(PathBuf::from))
            .unwrap_or_else(default_transcripts_dir);

        let agendas_dir = agendas_override
            .or_else(|| env_opt("AGENDAS_DIR").map(PathBuf::from))
            .or_else(default_agendas_dir);

        let local_output_dir = output_override
            .or_else(|| env_opt("LOCAL_OUTPUT_DIR").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("./output"));

        let gemini = GeminiConfig {
            api_key: env_opt("GEMINI_API_KEY"),
            api_base_url: env_or(
                "GEMINI_API_BASE_URL",
                "https://generativelanguage.googleapis.com",
            ),
            script_model: env_or("GEMINI_SCRIPT_MODEL", "gemini-3.1-pro-preview"),
            tts_model: env_or("GEMINI_TTS_MODEL", "gemini-3.8-flash-tts"),
            host_a_name: env_or("HOST_A_NAME", "Maya"),
            host_a_voice: env_or("HOST_A_VOICE", "Kore"),
            host_b_name: env_or("HOST_B_NAME", "Caleb"),
            host_b_voice: env_or("HOST_B_VOICE", "Charon"),
            max_chunk_chars: env_parse("TTS_MAX_CHUNK_CHARS", 2200usize)?,
            max_chunk_turns: env_parse("TTS_MAX_CHUNK_TURNS", 10usize)?,
            chunk_gap_ms: env_parse("TTS_CHUNK_GAP_MS", 250u32)?,
        };

        let audio = AudioConfig {
            ffmpeg_bin: env_or("FFMPEG_BIN", "ffmpeg"),
            ffprobe_bin: env_or("FFPROBE_BIN", "ffprobe"),
            bitrate_kbps: env_parse("AUDIO_BITRATE_KBPS", 128u32)?,
            channels: env_parse("AUDIO_CHANNELS", 2u8)?,
            sample_rate: env_parse("AUDIO_SAMPLE_RATE", 44_100u32)?,
            target_lufs: env_parse("AUDIO_TARGET_LUFS", -16.0f64)?,
            target_tp: env_parse("AUDIO_TARGET_TP", -1.0f64)?,
            target_lra: env_parse("AUDIO_TARGET_LRA", 11.0f64)?,
        };

        let storage = match (
            env_opt("FASTLY_OS_ENDPOINT"),
            env_opt("FASTLY_OS_REGION"),
            env_opt("FASTLY_OS_BUCKET"),
            env_opt("FASTLY_OS_ACCESS_KEY_ID"),
            env_opt("FASTLY_OS_SECRET_ACCESS_KEY"),
        ) {
            (
                Some(endpoint),
                Some(region),
                Some(bucket),
                Some(access_key_id),
                Some(secret_access_key),
            ) => Some(FastlyStorageConfig {
                endpoint: endpoint.trim_end_matches('/').to_string(),
                region,
                bucket,
                access_key_id,
                secret_access_key,
                key_prefix: env_opt("FASTLY_OS_KEY_PREFIX").unwrap_or_default(),
            }),
            _ => None,
        };

        let public_base_url = env_or(
            "PUBLIC_CDN_BASE_URL",
            "https://govassist.brookscunningham.com",
        );

        let cdn = FastlyCdnConfig {
            public_base_url: public_base_url.trim_end_matches('/').to_string(),
            service_id: env_opt("FASTLY_SERVICE_ID"),
            api_token: env_opt("FASTLY_API_TOKEN"),
            feed_surrogate_key: env_or("FASTLY_FEED_SURROGATE_KEY", "feed.xml"),
            purge_url_too: env_parse("FASTLY_PURGE_URL_TOO", false)?,
            api_base_url: env_or("FASTLY_API_BASE_URL", "https://api.fastly.com"),
        };

        let default_artwork = cdn.public_url("artwork/cover.jpg");
        let channel = PodcastChannelConfig {
            title: env_or("PODCAST_TITLE", "Youngsville Council Briefing"),
            link: env_or("PODCAST_LINK", "https://www.youngsville.us"),
            description: env_or(
                "PODCAST_DESCRIPTION",
                "An independent, two-host audio briefing summarizing City of Youngsville, Louisiana City Council meetings—covering agenda items, motions, votes, public comments, infrastructure updates, and local impact.",
            ),
            language: env_or("PODCAST_LANGUAGE", "en-us"),
            author: env_or("PODCAST_AUTHOR", "Youngsville Civic Briefing"),
            owner_name: env_or("PODCAST_OWNER_NAME", "Youngsville Civic Briefing"),
            owner_email: env_or(
                "PODCAST_OWNER_EMAIL",
                "podcast@youngsvillebriefing.example.com",
            ),
            category: env_or("PODCAST_CATEGORY", "Government"),
            subcategory: env_opt("PODCAST_SUBCATEGORY"),
            artwork_url: env_opt("PODCAST_ARTWORK_URL").unwrap_or(default_artwork),
            explicit: env_parse("PODCAST_EXPLICIT", false)?,
            copyright: env_or(
                "PODCAST_COPYRIGHT",
                "© City of Youngsville Public Meeting Summaries",
            ),
            podcast_guid: env_opt("PODCAST_GUID"),
        };

        if audio.channels != 1 && audio.channels != 2 {
            bail!(
                "AUDIO_CHANNELS must be 1 (mono) or 2 (stereo), got {}",
                audio.channels
            );
        }
        if gemini.host_a_name.eq_ignore_ascii_case(&gemini.host_b_name) {
            bail!("HOST_A_NAME and HOST_B_NAME must be distinct speaker names");
        }

        Ok(Self {
            transcripts_dir,
            agendas_dir,
            local_output_dir,
            gemini,
            audio,
            storage,
            cdn,
            channel,
        })
    }

    pub fn require_gemini_key(&self) -> Result<&str> {
        self.gemini
            .api_key
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .context("GEMINI_API_KEY must be set in environment or .env")
    }

    pub fn require_storage(&self) -> Result<&FastlyStorageConfig> {
        self.storage.as_ref().context(
            "Fastly Object Storage credentials missing: set FASTLY_OS_ENDPOINT, FASTLY_OS_REGION, FASTLY_OS_BUCKET, FASTLY_OS_ACCESS_KEY_ID, and FASTLY_OS_SECRET_ACCESS_KEY",
        )
    }
}

fn default_transcripts_dir() -> PathBuf {
    let local = PathBuf::from("./transcriptions");
    if local.is_dir() {
        local
    } else {
        PathBuf::from("../transcriptions")
    }
}

fn default_agendas_dir() -> Option<PathBuf> {
    for candidate in [
        "./meeting_documents",
        "../meeting_documents",
        "./scraped_content",
        "../scraped_content",
    ] {
        let p = PathBuf::from(candidate);
        if p.is_dir() {
            return Some(p);
        }
    }
    None
}

fn env_opt(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_or(key: &str, default: &str) -> String {
    env_opt(key).unwrap_or_else(|| default.to_string())
}

fn env_parse<T>(key: &str, default: T) -> Result<T>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    match env_opt(key) {
        Some(raw) => raw
            .parse::<T>()
            .map_err(|e| anyhow::anyhow!("Invalid value for {key}='{raw}': {e}")),
        None => Ok(default),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_all_secret_fields() {
        let gemini = GeminiConfig {
            api_key: Some("SUPER_SECRET_GEMINI_KEY".into()),
            api_base_url: "https://generativelanguage.googleapis.com".into(),
            script_model: "m1".into(),
            tts_model: "m2".into(),
            host_a_name: "Maya".into(),
            host_a_voice: "Kore".into(),
            host_b_name: "Caleb".into(),
            host_b_voice: "Charon".into(),
            max_chunk_chars: 2200,
            max_chunk_turns: 10,
            chunk_gap_ms: 250,
        };
        let storage = FastlyStorageConfig {
            endpoint: "https://us-east.object.fastlystorage.app".into(),
            region: "us-east".into(),
            bucket: "b".into(),
            access_key_id: "SUPER_SECRET_ACCESS_KEY".into(),
            secret_access_key: "SUPER_SECRET_S3_KEY".into(),
            key_prefix: "".into(),
        };
        let cdn = FastlyCdnConfig {
            public_base_url: "https://example.com".into(),
            service_id: Some("SUPER_SECRET_SERVICE_ID".into()),
            api_token: Some("SUPER_SECRET_FASTLY_TOKEN".into()),
            feed_surrogate_key: "feed.xml".into(),
            purge_url_too: false,
            api_base_url: "https://api.fastly.com".into(),
        };

        let rendered = format!("{gemini:?} {storage:?} {cdn:?}");
        assert!(!rendered.contains("SUPER_SECRET_"));
        assert!(rendered.contains("[REDACTED]"));
    }
}
