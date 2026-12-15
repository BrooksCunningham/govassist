# Youngsville City Council Podcast Pipeline

Automated Rust CLI pipeline that turns City of Youngsville City Council meeting transcripts (from `../transcriptions/` plus optional scraped agendas/packets from `../scraped_content/`) into a two-host podcast published to an Apple Podcasts–compatible RSS 2.0 feed backed by **Fastly Object Storage** and a **Fastly CDN** service.

## Architecture Overview

```
transcriptions/*.txt  (+ optional scraped_content/*_agenda.txt)
        │
        ▼
[1. Ingestion & Deduplication]  ──► checks processed_meetings.json in Fastly Object Storage
        │
        ▼
[2. Gemini Structured Outputs]  ──► gemini-3.1-pro-preview (or gemini-3-flash-preview)
        │                           Strict response_schema: title, summary, HTML show notes,
        │                           chapters, and two-host dialogue turns
        ▼
[3. Multi-Speaker TTS]          ──► gemini-3.8-flash-tts (SpeechConfig multiSpeakerVoiceConfig)
        │                           Automatic turn chunking, retries, and 24 kHz PCM stitching
        ▼
[4. Broadcast Audio Mastering]  ──► ffmpeg two-pass EBU R128 loudnorm (-16 LUFS, -1 dBTP)
        │                           CBR MP3 (128 kbps stereo or 96 kbps mono) + ffprobe stats
        ▼
[5. Supporting Assets]          ──► WebVTT captions (.vtt with <v Speaker>) + Podcasting 2.0
        │                           JSON chapters (.chapters.json v1.2.0)
        ▼
[6. Fastly Object Storage]      ──► AWS SigV4 S3-compatible upload:
        │                           episodes/*.mp3, transcripts/*.vtt, chapters/*.json,
        │                           feed.xml, and processed_meetings.json
        ▼
[7. Fastly Instant Purge]       ──► POST https://api.fastly.com/service/{service_id}/purge/feed.xml
                                    (plus optional direct URL purge)
```

## Prerequisites

- **Rust** 1.80+ (`cargo`, `rustc`)
- **FFmpeg & FFprobe** installed and on your `PATH` (with `libmp3lame` and `loudnorm` filter)
- **Gemini API key** with access to `gemini-3.1-pro-preview` (or `gemini-3-flash-preview`) and `gemini-3.8-flash-tts`
- **Fastly Object Storage** bucket + access key pair (`FASTLY_OS_*`)
- **Fastly CDN Service** fronting the bucket + API token (`FASTLY_SERVICE_ID`, `FASTLY_API_TOKEN`)

## Quick Start & Configuration

1. Copy `.env.example` to `.env` and populate your credentials (never commit `.env`):

   ```bash
   cd podcast-pipeline
   cp .env.example .env
   ```

2. Build the CLI:

   ```bash
   cargo build --release
   ```

3. Inspect discovered transcripts and matched agendas:

   ```bash
   cargo run -- list --local
   ```

### Required Environment Variables

| Variable | Required For | Description |
| --- | --- | --- |
| `GEMINI_API_KEY` | `run` | Google Gemini API key (passed via `x-goog-api-key` header) |
| `GEMINI_SCRIPT_MODEL` | Optional | Defaults to `gemini-3.1-pro-preview` (or `gemini-3-flash-preview`) |
| `GEMINI_TTS_MODEL` | Optional | Defaults to `gemini-3.8-flash-tts` |
| `HOST_A_NAME` / `HOST_A_VOICE` | Optional | Defaults to `Maya` / `Kore` |
| `HOST_B_NAME` / `HOST_B_VOICE` | Optional | Defaults to `Caleb` / `Charon` |
| `FASTLY_OS_ENDPOINT` | Publish | Fastly Object Storage S3 endpoint (e.g., `https://us-east.object.fastlystorage.app`) |
| `FASTLY_OS_REGION` | Publish | Bucket region (e.g., `us-east`) |
| `FASTLY_OS_BUCKET` | Publish | Target bucket name |
| `FASTLY_OS_ACCESS_KEY_ID` | Publish | Fastly Object Storage Access Key ID |
| `FASTLY_OS_SECRET_ACCESS_KEY` | Publish | Fastly Object Storage Secret Access Key |
| `PUBLIC_CDN_BASE_URL` | Publish | Public HTTPS CDN origin for enclosures and feed self-link (e.g., `https://podcast.example.com`) |
| `FASTLY_SERVICE_ID` | Purge | Fastly CDN Service ID |
| `FASTLY_API_TOKEN` | Purge | Fastly API token with purge scope |
| `PODCAST_ARTWORK_URL` | Publish | Public HTTPS URL to square RGB cover art (`1400x1400`–`3000x3000` px JPG/PNG) |
| `PODCAST_OWNER_EMAIL` | Publish | Contact email for `<itunes:owner>` (used by Apple Podcasts Connect verification) |

See [`.env.example`](.env.example) for all optional audio mastering, chunking, and channel metadata settings.

## CLI Usage

```bash
# 1. List discovered Youngsville meeting transcripts, matched agendas, and status
cargo run -- list --local

# 2. Local dry-run on a single meeting (generates MP3, VTT, chapters, script JSON, and feed.xml locally; no Fastly upload or purge)
cargo run -- run --dry-run --meeting 2026-11-12 --save-scripts

# 3. Validate the generated local feed.xml against Apple Podcasts RSS 2.0 rules
cargo run -- validate-feed --path ./output/feed.xml

# 4. Run full production pipeline for all unprocessed meetings (or limit to newest N)
cargo run -- run --limit 1

# 5. Reprocess an existing meeting while preserving its original immutable <guid>
cargo run -- run --meeting 2026-11-12-city-council-regular-meeting --force

# 6. Rebuild and republish feed.xml from processed_meetings.json (e.g., after updating channel metadata)
cargo run -- rebuild-feed
```

## Fastly Compute Edge Delivery (Rust)

Apple Podcasts requires HTTPS delivery, accurate `Content-Length`, and reliable HTTP byte-range (`Range` / `206 Partial Content`) support for MP3 enclosures—while keeping your Fastly Object Storage bucket private.

Edge delivery is implemented in Rust using Fastly Compute (`fastly 0.13.3` / `wasm32-wasip1`) in [`../podcast-edge/`](../podcast-edge/README.md), serving **`https://govassist.brookscunningham.com`**:

- Signs cache-miss requests to private Fastly Object Storage (`us-east`) in `Request::set_before_send` using credentials from Fastly Secret Store (`fos_secrets`) and bucket/region settings from Config Store (`fos_config`).
- Signs incoming `Range` headers for reliable `206 Partial Content` streaming on `.mp3` episodes.
- Applies per-asset edge TTLs and `Surrogate-Key` tags (`feed.xml`, `episodes`, `episode-assets`, `artwork`) via `Request::set_after_send`, and blocks `/processed_meetings.json` (`403 Forbidden`).
- Serves a minimal HTML landing page at `/` with RSS autodiscovery pointing to `/feed.xml`.

### Verify Byte-Range (`206 Partial Content`) & Feed Headers

After publishing an episode, verify edge responses with `curl`:

```bash
# Check feed.xml content-type and cache headers
curl -sI https://govassist.brookscunningham.com/feed.xml

# Verify HTTP 206 Partial Content and Content-Range on an episode MP3
curl -sI -H "Range: bytes=0-1023" \
  https://govassist.brookscunningham.com/episodes/2026-11-12-city-council-regular-meeting.mp3
```

You should see `HTTP/2 206` (or `HTTP/1.1 206`), `accept-ranges: bytes`, `content-range: bytes 0-1023/<exact_bytes>`, and `content-type: audio/mpeg`.

## Apple Podcasts Readiness & Submission Checklist

1. **Cover Artwork**: Square RGB JPEG or PNG, `1400x1400` to `3000x3000` pixels (72 dpi, sRGB, no alpha transparency, ideally under 512 KB), hosted over HTTPS at `PODCAST_ARTWORK_URL`.
2. **At Least One Published Episode**: Run `youngsville-podcast-pipeline run --limit 1` so `feed.xml` contains at least one complete `<item>` with an exact `<enclosure length="...">` byte count.
3. **Validate `feed.xml`**:
   - Built-in validator: `cargo run -- validate-feed --path ./output/feed.xml`
   - External validators: test your public HTTPS `feed.xml` URL in [Podbase Podcast Validator](https://podba.se/validate/) and [Cast Feed Validator](https://www.castfeedvalidator.com/).
4. **Submit in Apple Podcasts Connect**:
   - Sign in at [podcastsconnect.apple.com](https://podcastsconnect.apple.com/).
   - Click **+** → **New Show** → **Add a show with an RSS feed**.
   - Paste your Fastly CDN feed URL (`https://<your-domain>/feed.xml`).
   - Confirm channel metadata, artwork, ownership email (`<itunes:owner>`), and episode audio playback, then click **Submit for Review**.

## Testing

Run the full unit and integration test suite (includes real `ffmpeg` two-pass loudness mastering, real transcript/agenda discovery against `../transcriptions`, Apple Podcasts RSS XML validation, AWS SigV4 official vector verification, and in-process mock HTTP tests for Gemini, Fastly Object Storage, and Fastly Instant Purge):

```bash
cargo test
```

## GitHub Actions Automation

See [`../.github/workflows/publish_podcast.yml`](../.github/workflows/publish_podcast.yml) for automated publishing triggered whenever new transcripts are committed to `transcriptions/*.txt` (or manually via `workflow_dispatch`). Configure all credentials as GitHub Repository Secrets (`GEMINI_API_KEY`, `FASTLY_OS_*`, `FASTLY_SERVICE_ID`, `FASTLY_API_TOKEN`) and public URLs as Repository Variables (`PUBLIC_CDN_BASE_URL`, `PODCAST_ARTWORK_URL`, `PODCAST_OWNER_EMAIL`).
