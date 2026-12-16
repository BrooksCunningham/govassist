use anyhow::{bail, Context, Result};
use chrono::{NaiveDate, Utc};
use clap::{Args, Parser, Subcommand};
use std::fs;
use std::path::PathBuf;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use youngsville_podcast_pipeline::assets::{
    build_chapters_json, compute_turn_timings, render_webvtt,
};
use youngsville_podcast_pipeline::audio::{stitch_and_master_episode, AudioMetadata};
use youngsville_podcast_pipeline::config::PipelineConfig;
use youngsville_podcast_pipeline::fastly::FastlyPurgeClient;
use youngsville_podcast_pipeline::gemini::GeminiClient;
use youngsville_podcast_pipeline::ingestion::{discover_transcripts, DiscoveryOptions};
use youngsville_podcast_pipeline::rss::{build_rss_feed, validate_feed_xml, FEED_KEY};
use youngsville_podcast_pipeline::state::{make_episode_guid, ProcessedManifest, PublishedEpisode};
use youngsville_podcast_pipeline::storage::FastlyObjectStorage;

/// Automated two-host podcast generation and Apple Podcasts RSS publishing pipeline
/// for City of Youngsville City Council meeting transcripts.
#[derive(Debug, Parser)]
#[command(name = "youngsville-podcast-pipeline", version, about)]
struct Cli {
    /// Override path to the transcriptions directory
    #[arg(long, global = true)]
    transcripts_dir: Option<PathBuf>,

    /// Override path to scraped agendas/packets directory
    #[arg(long, global = true)]
    agendas_dir: Option<PathBuf>,

    /// Override local output directory (used in --dry-run mode)
    #[arg(long, global = true)]
    output_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the full podcast generation and publishing pipeline
    Run(RunArgs),
    /// List discovered transcripts, matched agendas, and manifest status
    List(ListArgs),
    /// Rebuild feed.xml from processed_meetings.json (and upload/purge unless --dry-run)
    RebuildFeed(RebuildFeedArgs),
    /// Validate a local feed.xml file against Apple Podcasts RSS 2.0 rules
    ValidateFeed(ValidateFeedArgs),
}

#[derive(Debug, Args)]
struct RunArgs {
    /// Re-process meetings even if already present in processed_meetings.json
    #[arg(long)]
    force: bool,

    /// Generate scripts, audio, captions, chapters, and feed.xml locally without uploading or purging
    #[arg(long)]
    dry_run: bool,

    /// Process only a specific meeting (match by meeting_id, filename, or substring)
    #[arg(long)]
    meeting: Option<String>,

    /// Process at most N newest eligible meetings in this run
    #[arg(long)]
    limit: Option<usize>,

    /// Only include meetings on or after this date (YYYY-MM-DD)
    #[arg(long)]
    since: Option<NaiveDate>,

    /// Disable automatic deduplication of duplicate same-session recordings
    #[arg(long)]
    no_dedup_same_day: bool,

    /// Upload artifacts and feed.xml, but skip the Fastly Instant Purge API call
    #[arg(long)]
    skip_purge: bool,

    /// Save generated Gemini script JSON files alongside local artifacts for inspection
    #[arg(long)]
    save_scripts: bool,

    /// Skip meetings that do not have scraped Official Approved Minutes yet
    #[arg(long)]
    require_minutes: bool,
}

#[derive(Debug, Args)]
struct ListArgs {
    /// Only include meetings on or after this date (YYYY-MM-DD)
    #[arg(long)]
    since: Option<NaiveDate>,

    /// Disable same-session deduplication
    #[arg(long)]
    no_dedup_same_day: bool,

    /// Check processed status against local output manifest instead of remote Fastly Object Storage
    #[arg(long)]
    local: bool,
}

#[derive(Debug, Args)]
struct RebuildFeedArgs {
    /// Write feed.xml locally instead of uploading to Fastly Object Storage and purging
    #[arg(long)]
    dry_run: bool,

    /// Skip Fastly Instant Purge after uploading feed.xml
    #[arg(long)]
    skip_purge: bool,
}

#[derive(Debug, Args)]
struct ValidateFeedArgs {
    /// Path to a local feed.xml file to validate (defaults to <output_dir>/feed.xml)
    #[arg(long)]
    path: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let cfg = PipelineConfig::from_env(cli.transcripts_dir, cli.agendas_dir, cli.output_dir)?;

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    match cli.command {
        Commands::Run(args) => cmd_run(&cfg, args).await,
        Commands::List(args) => cmd_list(&cfg, args).await,
        Commands::RebuildFeed(args) => cmd_rebuild_feed(&cfg, args).await,
        Commands::ValidateFeed(args) => cmd_validate_feed(&cfg, args),
    }
}

async fn cmd_run(cfg: &PipelineConfig, args: RunArgs) -> Result<()> {
    let options = DiscoveryOptions {
        since: args.since,
        meeting_filter: args.meeting.clone(),
        dedup_same_day: !args.no_dedup_same_day,
    };

    let meetings = discover_transcripts(
        &cfg.transcripts_dir,
        cfg.agendas_dir.as_deref(),
        &options,
    )?;

    if meetings.is_empty() {
        info!(
            "No matching transcripts found in {}",
            cfg.transcripts_dir.display()
        );
        return Ok(());
    }

    let storage = if args.dry_run {
        None
    } else {
        Some(FastlyObjectStorage::new(cfg.require_storage()?.clone())?)
    };

    let mut manifest = match &storage {
        Some(s) => ProcessedManifest::load_remote(s).await?,
        None => ProcessedManifest::load_local(&cfg.local_output_dir)?,
    };

    let mut pending = Vec::new();
    for meeting in meetings {
        if !args.force && manifest.is_processed(&meeting.meeting_id, &meeting.source_filename) {
            info!(
                "Skipping already-published meeting '{}' ({})",
                meeting.meeting_id, meeting.source_filename
            );
            continue;
        }
        if args.require_minutes && meeting.matched_minutes_paths.is_empty() {
            info!(
                "Skipping meeting '{}' ({}): --require-minutes is set and no official minutes were found",
                meeting.meeting_id, meeting.source_filename
            );
            continue;
        }
        pending.push(meeting);
    }

    if let Some(limit) = args.limit {
        pending.truncate(limit);
    }

    if pending.is_empty() {
        info!("All discovered meetings are already processed. Pass --force to regenerate.");
        return Ok(());
    }

    info!(
        "Processing {} meeting(s) (dry_run={}, force={})",
        pending.len(),
        args.dry_run,
        args.force
    );

    let gemini_key = cfg.require_gemini_key()?.to_string();
    let gemini = GeminiClient::new(gemini_key, cfg.gemini.clone())?;
    let mut any_published = false;

    for meeting in &pending {
        info!(
            "=== Generating episode for {} ({}) ===",
            meeting.meeting_id, meeting.source_filename
        );

        let (transcript_text, transcript_sha256) = meeting.read_content_and_hash()?;
        let minutes_context = meeting.read_minutes_context(24_000)?;
        if minutes_context.is_some() {
            info!(
                "Attached {} matched official minutes document(s) for {}",
                meeting.matched_minutes_paths.len(),
                meeting.meeting_id
            );
        } else {
            warn!(
                "No official minutes found for {}; generating from transcript/agenda only",
                meeting.meeting_id
            );
        }
        let agenda_context = meeting.read_agenda_context(16_000)?;
        if agenda_context.is_some() {
            info!(
                "Attached {} matched agenda/packet document(s) for {}",
                meeting.matched_agenda_paths.len(),
                meeting.meeting_id
            );
        }

        // 1. Structured two-host script & metadata via Gemini
        let script = gemini
            .generate_podcast_script(
                meeting,
                &transcript_text,
                minutes_context.as_deref(),
                agenda_context.as_deref(),
            )
            .await
            .with_context(|| format!("Script generation failed for {}", meeting.meeting_id))?;

        // 2. Multi-speaker TTS synthesis via Gemini TTS (chunked cleanly)
        let synthesized_chunks = gemini
            .synthesize_podcast_audio(&script)
            .await
            .with_context(|| format!("TTS synthesis failed for {}", meeting.meeting_id))?;

        // 3. Stitch PCM + master to -16 LUFS / -1 dBTP MP3 via ffmpeg
        let work_dir = if args.dry_run {
            let ep_dir = cfg.local_output_dir.join("episodes");
            fs::create_dir_all(&ep_dir)?;
            ep_dir
        } else {
            let tmp = cfg.local_output_dir.join("staging");
            fs::create_dir_all(&tmp)?;
            tmp
        };

        let mp3_filename = format!("{}.mp3", meeting.meeting_id);
        let vtt_filename = format!("{}.vtt", meeting.meeting_id);
        let chapters_filename = format!("{}.chapters.json", meeting.meeting_id);

        let local_mp3_path = work_dir.join(&mp3_filename);
        let date_str = meeting.meeting_date.format("%Y-%m-%d").to_string();
        let mastered = stitch_and_master_episode(
            &synthesized_chunks,
            cfg.gemini.chunk_gap_ms,
            &cfg.audio,
            &AudioMetadata {
                title: &script.episode_title,
                artist: &cfg.channel.author,
                album: &cfg.channel.title,
                date: &date_str,
            },
            &local_mp3_path,
        )
        .await
        .with_context(|| format!("Audio mastering failed for {}", meeting.meeting_id))?;

        // 4. Generate supporting WebVTT captions & Podcasting 2.0 JSON chapters
        let turn_timings = compute_turn_timings(
            &script,
            &mastered.chunk_timings,
            mastered.duration_exact_secs,
        );
        let vtt_content = render_webvtt(&turn_timings);
        let chapters_obj = build_chapters_json(&script, &turn_timings, &cfg.channel.author);
        let chapters_json = serde_json::to_string_pretty(&chapters_obj)?;

        if args.dry_run || args.save_scripts {
            let script_dir = cfg.local_output_dir.join("scripts");
            fs::create_dir_all(&script_dir)?;
            fs::write(
                script_dir.join(format!("{}.script.json", meeting.meeting_id)),
                serde_json::to_vec_pretty(&script)?,
            )?;
        }

        let audio_rel_key = format!("episodes/{mp3_filename}");
        let vtt_rel_key = format!("transcripts/{vtt_filename}");
        let chapters_rel_key = format!("chapters/{chapters_filename}");

        if args.dry_run {
            let vtt_dir = cfg.local_output_dir.join("transcripts");
            let chap_dir = cfg.local_output_dir.join("chapters");
            fs::create_dir_all(&vtt_dir)?;
            fs::create_dir_all(&chap_dir)?;
            fs::write(vtt_dir.join(&vtt_filename), &vtt_content)?;
            fs::write(chap_dir.join(&chapters_filename), &chapters_json)?;
            info!(
                "[dry-run] Wrote local assets: {}, {}, {}",
                local_mp3_path.display(),
                vtt_dir.join(&vtt_filename).display(),
                chap_dir.join(&chapters_filename).display()
            );
        } else if let Some(ref s3) = storage {
            // Upload immutable episode audio + supporting assets before updating feed.xml
            let mp3_bytes = fs::read(&local_mp3_path)?;
            s3.put_object(
                &audio_rel_key,
                mp3_bytes,
                "audio/mpeg",
                "public, max-age=31536000, immutable",
            )
            .await?;
            s3.put_object(
                &vtt_rel_key,
                vtt_content.into_bytes(),
                "text/vtt; charset=utf-8",
                "public, max-age=86400",
            )
            .await?;
            s3.put_object(
                &chapters_rel_key,
                chapters_json.into_bytes(),
                "application/json+chapters; charset=utf-8",
                "public, max-age=86400",
            )
            .await?;
            // Clean up staged MP3 once uploaded
            let _ = fs::remove_file(&local_mp3_path);
        }

        // Preserve original GUID if regenerating with --force so Apple Podcasts does not duplicate
        let guid = manifest
            .existing_guid(&meeting.meeting_id)
            .unwrap_or_else(|| make_episode_guid(&meeting.meeting_id));

        let episode = PublishedEpisode {
            meeting_id: meeting.meeting_id.clone(),
            guid,
            source_filename: meeting.source_filename.clone(),
            transcript_sha256,
            meeting_date: meeting.meeting_date,
            meeting_title: meeting.meeting_title.clone(),
            episode_title: script.episode_title.clone(),
            episode_summary: script.episode_summary.clone(),
            show_notes_html: script.show_notes.clone(),
            pub_date: meeting.meeting_datetime_utc,
            audio_object_key: audio_rel_key.clone(),
            audio_url: cfg.cdn.public_url(&audio_rel_key),
            audio_bytes: mastered.byte_length,
            duration_seconds: mastered.duration_seconds,
            vtt_object_key: Some(vtt_rel_key.clone()),
            vtt_url: Some(cfg.cdn.public_url(&vtt_rel_key)),
            chapters_object_key: Some(chapters_rel_key.clone()),
            chapters_url: Some(cfg.cdn.public_url(&chapters_rel_key)),
            script_model: cfg.gemini.script_model.clone(),
            tts_model: cfg.gemini.tts_model.clone(),
            included_minutes: minutes_context.is_some(),
            generated_at: Utc::now(),
        };

        manifest.upsert(episode);
        any_published = true;

        // Atomically rebuild and persist feed.xml + manifest after each episode
        // so partial progress is never lost if a later meeting fails.
        publish_feed_and_manifest(cfg, storage.as_ref(), &manifest, args.dry_run).await?;
    }

    if any_published && !args.dry_run && !args.skip_purge {
        let purge = FastlyPurgeClient::new(cfg.cdn.clone())?;
        purge.purge_feed().await?;
    }

    info!("Pipeline run complete.");
    Ok(())
}

async fn cmd_list(cfg: &PipelineConfig, args: ListArgs) -> Result<()> {
    let options = DiscoveryOptions {
        since: args.since,
        meeting_filter: None,
        dedup_same_day: !args.no_dedup_same_day,
    };
    let meetings = discover_transcripts(
        &cfg.transcripts_dir,
        cfg.agendas_dir.as_deref(),
        &options,
    )?;

    let manifest = if args.local || cfg.storage.is_none() {
        ProcessedManifest::load_local(&cfg.local_output_dir)?
    } else {
        let s3 = FastlyObjectStorage::new(cfg.require_storage()?.clone())?;
        ProcessedManifest::load_remote(&s3).await?
    };

    println!(
        "{:<12} {:<10} {:<7} {:<7} {:<44} {}",
        "DATE", "STATUS", "MINUTES", "AGENDAS", "MEETING ID", "SOURCE FILE"
    );
    println!("{}", "-".repeat(123));

    for m in &meetings {
        let status = if manifest.is_processed(&m.meeting_id, &m.source_filename) {
            "published"
        } else {
            "pending"
        };
        println!(
            "{:<12} {:<10} {:<7} {:<7} {:<44} {}",
            m.meeting_date,
            status,
            m.matched_minutes_paths.len(),
            m.matched_agenda_paths.len(),
            m.meeting_id,
            m.source_filename
        );
    }

    println!("\nTotal discovered: {}", meetings.len());
    Ok(())
}

async fn cmd_rebuild_feed(cfg: &PipelineConfig, args: RebuildFeedArgs) -> Result<()> {
    let storage = if args.dry_run {
        None
    } else {
        Some(FastlyObjectStorage::new(cfg.require_storage()?.clone())?)
    };

    let manifest = match &storage {
        Some(s) => ProcessedManifest::load_remote(s).await?,
        None => ProcessedManifest::load_local(&cfg.local_output_dir)?,
    };

    publish_feed_and_manifest(cfg, storage.as_ref(), &manifest, args.dry_run).await?;

    if !args.dry_run && !args.skip_purge {
        let purge = FastlyPurgeClient::new(cfg.cdn.clone())?;
        purge.purge_feed().await?;
    }

    Ok(())
}

fn cmd_validate_feed(cfg: &PipelineConfig, args: ValidateFeedArgs) -> Result<()> {
    let path = args
        .path
        .unwrap_or_else(|| cfg.local_output_dir.join(FEED_KEY));
    let xml = fs::read_to_string(&path)
        .with_context(|| format!("Failed to read feed file {}", path.display()))?;
    let report = validate_feed_xml(&xml);

    println!("Feed: {}", path.display());
    println!("Episodes: {}", report.item_count);
    for w in &report.warnings {
        println!("WARNING: {w}");
    }
    for e in &report.errors {
        println!("ERROR: {e}");
    }

    if report.is_valid() {
        println!("RESULT: VALID (passes Apple Podcasts RSS 2.0 checks)");
        Ok(())
    } else {
        bail!(
            "Feed validation failed with {} error(s)",
            report.errors.len()
        );
    }
}

async fn publish_feed_and_manifest(
    cfg: &PipelineConfig,
    storage: Option<&FastlyObjectStorage>,
    manifest: &ProcessedManifest,
    dry_run: bool,
) -> Result<()> {
    let feed_xml = build_rss_feed(&cfg.channel, &cfg.cdn, manifest)?;
    let report = validate_feed_xml(&feed_xml);
    if !report.is_valid() {
        bail!(
            "Refusing to publish invalid RSS feed: {:?}",
            report.errors
        );
    }
    for warning in &report.warnings {
        warn!("RSS validation warning: {warning}");
    }

    if dry_run {
        fs::create_dir_all(&cfg.local_output_dir)?;
        let feed_path = cfg.local_output_dir.join(FEED_KEY);
        fs::write(&feed_path, &feed_xml)?;
        manifest.save_local(&cfg.local_output_dir)?;
        info!(
            "[dry-run] Wrote {} ({} episodes) and local manifest",
            feed_path.display(),
            manifest.meetings.len()
        );
    } else if let Some(s3) = storage {
        s3.put_object(
            FEED_KEY,
            feed_xml.into_bytes(),
            "application/rss+xml; charset=utf-8",
            "public, max-age=300, stale-while-revalidate=60",
        )
        .await?;
        manifest.save_remote(s3).await?;
    }

    Ok(())
}
