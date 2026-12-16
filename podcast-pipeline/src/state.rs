use crate::storage::FastlyObjectStorage;
use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use tracing::info;

pub const MANIFEST_KEY: &str = "processed_meetings.json";
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Persistent manifest stored at `processed_meetings.json` in Fastly Object Storage
/// (or locally in `--dry-run` mode). Tracks every processed meeting and serves as the
/// canonical episode registry for deterministic, atomic `feed.xml` generation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessedManifest {
    pub schema_version: u32,
    pub updated_at: DateTime<Utc>,
    /// Map of `meeting_id` -> published episode metadata.
    pub meetings: BTreeMap<String, PublishedEpisode>,
}

impl Default for ProcessedManifest {
    fn default() -> Self {
        Self {
            schema_version: MANIFEST_SCHEMA_VERSION,
            updated_at: Utc::now(),
            meetings: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishedEpisode {
    pub meeting_id: String,
    /// Immutable `<guid isPermaLink="false">` value for Apple Podcasts.
    pub guid: String,
    pub source_filename: String,
    pub transcript_sha256: String,
    pub meeting_date: NaiveDate,
    pub meeting_title: String,
    pub episode_title: String,
    pub episode_summary: String,
    pub show_notes_html: String,
    pub pub_date: DateTime<Utc>,
    pub audio_object_key: String,
    pub audio_url: String,
    pub audio_bytes: u64,
    pub duration_seconds: u64,
    #[serde(default)]
    pub vtt_object_key: Option<String>,
    #[serde(default)]
    pub vtt_url: Option<String>,
    #[serde(default)]
    pub chapters_object_key: Option<String>,
    #[serde(default)]
    pub chapters_url: Option<String>,
    pub script_model: String,
    pub tts_model: String,
    #[serde(default)]
    pub included_minutes: bool,
    pub generated_at: DateTime<Utc>,
}

impl ProcessedManifest {
    /// Returns true if the meeting has already been processed (matching either `meeting_id`
    /// or `source_filename`).
    pub fn is_processed(&self, meeting_id: &str, source_filename: &str) -> bool {
        self.meetings.contains_key(meeting_id)
            || self
                .meetings
                .values()
                .any(|ep| ep.source_filename == source_filename)
    }

    /// Returns the previously assigned immutable GUID if this meeting was already published.
    pub fn existing_guid(&self, meeting_id: &str) -> Option<String> {
        self.meetings.get(meeting_id).map(|ep| ep.guid.clone())
    }

    /// Inserts or updates a published episode record.
    pub fn upsert(&mut self, episode: PublishedEpisode) {
        self.updated_at = Utc::now();
        self.meetings.insert(episode.meeting_id.clone(), episode);
    }

    /// Returns all episodes ordered newest `pub_date` first (standard podcast RSS ordering).
    pub fn episodes_newest_first(&self) -> Vec<&PublishedEpisode> {
        let mut episodes: Vec<&PublishedEpisode> = self.meetings.values().collect();
        episodes.sort_by(|a, b| {
            b.pub_date
                .cmp(&a.pub_date)
                .then_with(|| b.meeting_id.cmp(&a.meeting_id))
        });
        episodes
    }

    /// Loads the manifest from Fastly Object Storage; returns an empty manifest if not found yet.
    pub async fn load_remote(storage: &FastlyObjectStorage) -> Result<Self> {
        match storage.get_object_if_exists(MANIFEST_KEY).await? {
            Some(bytes) => {
                let manifest: Self = serde_json::from_slice(&bytes)
                    .context("Failed to parse remote processed_meetings.json")?;
                info!(
                    "Loaded remote manifest ({} processed meetings)",
                    manifest.meetings.len()
                );
                Ok(manifest)
            }
            None => {
                info!("Remote {MANIFEST_KEY} not found yet; starting fresh manifest");
                Ok(Self::default())
            }
        }
    }

    /// Uploads the manifest to Fastly Object Storage with `Cache-Control: no-store`.
    pub async fn save_remote(&self, storage: &FastlyObjectStorage) -> Result<()> {
        let json = serde_json::to_vec_pretty(self)?;
        storage
            .put_object(MANIFEST_KEY, json, "application/json", "no-store")
            .await
            .context("Failed to upload processed_meetings.json to Fastly Object Storage")?;
        info!(
            "Uploaded updated {MANIFEST_KEY} ({} episodes)",
            self.meetings.len()
        );
        Ok(())
    }

    /// Loads the manifest from a local directory (used in `--dry-run` mode).
    pub fn load_local(dir: &Path) -> Result<Self> {
        let path = dir.join(MANIFEST_KEY);
        if !path.exists() {
            return Ok(Self::default());
        }
        let bytes = std::fs::read(&path)
            .with_context(|| format!("Failed to read local manifest {}", path.display()))?;
        serde_json::from_slice(&bytes)
            .with_context(|| format!("Failed to parse local manifest {}", path.display()))
    }

    /// Saves the manifest to a local directory (used in `--dry-run` mode).
    pub fn save_local(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(MANIFEST_KEY);
        let json = serde_json::to_vec_pretty(self)?;
        std::fs::write(&path, json)
            .with_context(|| format!("Failed to write local manifest {}", path.display()))?;
        Ok(())
    }
}

/// Builds a stable, immutable, non-URL GUID for a meeting episode.
pub fn make_episode_guid(meeting_id: &str) -> String {
    format!("youngsville-council:{meeting_id}")
}
