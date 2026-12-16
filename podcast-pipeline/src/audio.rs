use crate::config::AudioConfig;
use crate::gemini::{SynthesizedChunk, DEFAULT_TTS_SAMPLE_RATE};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};
use tokio::process::Command;
use tracing::{debug, info, warn};

/// Measured timing span for a stitched TTS chunk in the assembled raw audio timeline.
#[derive(Debug, Clone)]
pub struct ChunkTiming {
    pub chunk_index: usize,
    pub turn_indices: Vec<usize>,
    pub start_secs: f64,
    pub end_secs: f64,
}

/// Result of stitching TTS chunks and mastering the final podcast MP3 via `ffmpeg`.
#[derive(Debug, Clone)]
pub struct MasteredAudio {
    pub mp3_path: PathBuf,
    pub byte_length: u64,
    pub duration_seconds: u64,
    pub duration_exact_secs: f64,
    pub chunk_timings: Vec<ChunkTiming>,
}

/// Optional ID3 metadata written into the mastered MP3 file.
#[derive(Debug, Clone)]
pub struct AudioMetadata<'a> {
    pub title: &'a str,
    pub artist: &'a str,
    pub album: &'a str,
    pub date: &'a str,
}

/// Stitches synthesized TTS chunks into a unified 24 kHz mono 16-bit WAV file, runs two-pass
/// `ffmpeg` loudness normalization (`-16 LUFS`, `-1 dBTP`), encodes a broadcast-ready CBR MP3,
/// and measures exact file size in bytes and duration in seconds.
pub async fn stitch_and_master_episode(
    chunks: &[SynthesizedChunk],
    chunk_gap_ms: u32,
    audio_cfg: &AudioConfig,
    metadata: &AudioMetadata<'_>,
    output_mp3: &Path,
) -> Result<MasteredAudio> {
    if chunks.is_empty() {
        bail!("Cannot master audio: zero synthesized TTS chunks provided");
    }

    let tmp_dir = tempfile::tempdir().context("Failed to create temp directory for audio work")?;
    let mut stitched_pcm: Vec<u8> = Vec::new();
    let mut chunk_timings = Vec::with_capacity(chunks.len());

    let bytes_per_sec = (DEFAULT_TTS_SAMPLE_RATE as usize) * 2; // mono, 16-bit LE
    let gap_samples = ((DEFAULT_TTS_SAMPLE_RATE as u64) * (chunk_gap_ms as u64) / 1000) as usize;
    let gap_bytes = vec![0u8; gap_samples * 2];

    for (idx, chunk) in chunks.iter().enumerate() {
        let pcm = normalize_chunk_to_pcm24k_mono(chunk, audio_cfg, tmp_dir.path()).await?;
        let start_secs = stitched_pcm.len() as f64 / bytes_per_sec as f64;
        stitched_pcm.extend_from_slice(&pcm);
        let end_secs = stitched_pcm.len() as f64 / bytes_per_sec as f64;

        chunk_timings.push(ChunkTiming {
            chunk_index: chunk.chunk_index,
            turn_indices: chunk.turn_indices.clone(),
            start_secs,
            end_secs,
        });

        if idx + 1 < chunks.len() && !gap_bytes.is_empty() {
            stitched_pcm.extend_from_slice(&gap_bytes);
        }
    }

    let stitched_wav = tmp_dir.path().join("stitched.wav");
    write_pcm16_wav(&stitched_wav, &stitched_pcm, DEFAULT_TTS_SAMPLE_RATE, 1)?;

    master_wav_to_mp3(&stitched_wav, output_mp3, audio_cfg, metadata).await?;

    let byte_length = fs::metadata(output_mp3)
        .with_context(|| format!("Failed to stat mastered MP3 {}", output_mp3.display()))?
        .len();
    let duration_exact_secs = probe_duration_seconds(&audio_cfg.ffprobe_bin, output_mp3)
        .await
        .unwrap_or_else(|err| {
            warn!("ffprobe duration check failed ({err}); falling back to PCM timeline duration");
            stitched_pcm.len() as f64 / bytes_per_sec as f64
        });
    let duration_seconds = duration_exact_secs.round().max(1.0) as u64;

    info!(
        "Mastered episode MP3: {} ({} bytes, {}s, target {} LUFS / {} dBTP)",
        output_mp3.display(),
        byte_length,
        duration_seconds,
        audio_cfg.target_lufs,
        audio_cfg.target_tp
    );

    Ok(MasteredAudio {
        mp3_path: output_mp3.to_path_buf(),
        byte_length,
        duration_seconds,
        duration_exact_secs,
        chunk_timings,
    })
}

/// Runs two-pass EBU R128 loudness normalization (`-16 LUFS`, `-1 dBTP`) and CBR MP3 encoding
/// via `ffmpeg`, falling back to single-pass `loudnorm` if analysis returns non-finite values.
pub async fn master_wav_to_mp3(
    input_wav: &Path,
    output_mp3: &Path,
    audio_cfg: &AudioConfig,
    metadata: &AudioMetadata<'_>,
) -> Result<()> {
    if let Some(parent) = output_mp3.parent() {
        fs::create_dir_all(parent)?;
    }

    let pass1_filter = format!(
        "highpass=f=80,loudnorm=I={}:TP={}:LRA={}:print_format=json",
        audio_cfg.target_lufs, audio_cfg.target_tp, audio_cfg.target_lra
    );

    debug!("Running ffmpeg loudnorm analysis pass (pass 1)...");
    let pass1_out = Command::new(&audio_cfg.ffmpeg_bin)
        .args([
            "-hide_banner",
            "-nostdin",
            "-y",
            "-i",
        ])
        .arg(input_wav)
        .args(["-af", &pass1_filter, "-f", "null", "-"])
        .output()
        .await
        .with_context(|| format!("Failed to execute '{}'", audio_cfg.ffmpeg_bin))?;

    if !pass1_out.status.success() {
        let stderr = String::from_utf8_lossy(&pass1_out.stderr);
        bail!("ffmpeg loudnorm pass 1 failed: {stderr}");
    }

    let pass1_stderr = String::from_utf8_lossy(&pass1_out.stderr);
    let pass2_filter = match parse_loudnorm_stats(&pass1_stderr) {
        Some(stats) if stats.is_usable() => {
            debug!(
                "Loudnorm pass 1 stats: measured_I={}, measured_TP={}, measured_LRA={}, offset={}",
                stats.input_i, stats.input_tp, stats.input_lra, stats.target_offset
            );
            format!(
                "highpass=f=80,loudnorm=I={}:TP={}:LRA={}:measured_I={}:measured_TP={}:measured_LRA={}:measured_thresh={}:offset={}:linear=true:print_format=summary",
                audio_cfg.target_lufs,
                audio_cfg.target_tp,
                audio_cfg.target_lra,
                stats.input_i,
                stats.input_tp,
                stats.input_lra,
                stats.input_thresh,
                stats.target_offset
            )
        }
        _ => {
            warn!(
                "Could not extract finite loudnorm pass 1 measurements; falling back to single-pass loudnorm"
            );
            format!(
                "highpass=f=80,loudnorm=I={}:TP={}:LRA={}",
                audio_cfg.target_lufs, audio_cfg.target_tp, audio_cfg.target_lra
            )
        }
    };

    let bitrate_arg = format!("{}k", audio_cfg.bitrate_kbps);
    let sr_arg = audio_cfg.sample_rate.to_string();
    let ch_arg = audio_cfg.channels.to_string();

    debug!("Running ffmpeg loudnorm mastering & MP3 encode pass (pass 2)...");
    let pass2_out = Command::new(&audio_cfg.ffmpeg_bin)
        .args(["-hide_banner", "-nostdin", "-y", "-i"])
        .arg(input_wav)
        .args([
            "-af",
            &pass2_filter,
            "-ar",
            &sr_arg,
            "-ac",
            &ch_arg,
            "-c:a",
            "libmp3lame",
            "-b:a",
            &bitrate_arg,
            "-id3v2_version",
            "3",
            "-metadata",
            &format!("title={}", sanitize_id3_value(metadata.title)),
            "-metadata",
            &format!("artist={}", sanitize_id3_value(metadata.artist)),
            "-metadata",
            &format!("album={}", sanitize_id3_value(metadata.album)),
            "-metadata",
            &format!("date={}", sanitize_id3_value(metadata.date)),
        ])
        .arg(output_mp3)
        .output()
        .await
        .with_context(|| format!("Failed to execute '{}'", audio_cfg.ffmpeg_bin))?;

    if !pass2_out.status.success() {
        let stderr = String::from_utf8_lossy(&pass2_out.stderr);
        bail!("ffmpeg mastering pass 2 failed: {stderr}");
    }

    Ok(())
}

/// Measures exact audio duration in seconds via `ffprobe`.
pub async fn probe_duration_seconds(ffprobe_bin: &str, media_path: &Path) -> Result<f64> {
    let out = Command::new(ffprobe_bin)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(media_path)
        .output()
        .await
        .with_context(|| format!("Failed to execute '{ffprobe_bin}'"))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("ffprobe failed: {stderr}");
    }

    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    raw.parse::<f64>()
        .with_context(|| format!("Could not parse ffprobe duration '{raw}'"))
}

/// Converts a synthesized TTS chunk (raw PCM, WAV, or encoded audio) into normalized
/// 24 kHz, 16-bit signed little-endian mono PCM bytes.
async fn normalize_chunk_to_pcm24k_mono(
    chunk: &SynthesizedChunk,
    audio_cfg: &AudioConfig,
    tmp_dir: &Path,
) -> Result<Vec<u8>> {
    let mime_lower = chunk.mime_type.to_ascii_lowercase();
    let looks_like_wav = chunk.audio_bytes.starts_with(b"RIFF");
    let is_raw_pcm = !looks_like_wav
        && (mime_lower.contains("l16") || mime_lower.contains("pcm"));

    if is_raw_pcm && chunk.sample_rate == DEFAULT_TTS_SAMPLE_RATE && chunk.channels == 1 {
        let mut pcm = chunk.audio_bytes.clone();
        if pcm.len() % 2 != 0 {
            pcm.pop();
        }
        return Ok(pcm);
    }

    // Fallback: let ffmpeg decode/resample arbitrary MIME types or WAV containers into 24 kHz mono s16le
    let in_path = tmp_dir.join(format!("chunk_{}.bin", chunk.chunk_index));
    let out_path = tmp_dir.join(format!("chunk_{}.pcm", chunk.chunk_index));
    fs::write(&in_path, &chunk.audio_bytes)?;

    let mut cmd = Command::new(&audio_cfg.ffmpeg_bin);
    cmd.args(["-hide_banner", "-nostdin", "-y"]);
    if is_raw_pcm {
        cmd.args([
            "-f",
            "s16le",
            "-ar",
            &chunk.sample_rate.to_string(),
            "-ac",
            &chunk.channels.to_string(),
        ]);
    }
    cmd.arg("-i")
        .arg(&in_path)
        .args([
            "-f",
            "s16le",
            "-acodec",
            "pcm_s16le",
            "-ar",
            &DEFAULT_TTS_SAMPLE_RATE.to_string(),
            "-ac",
            "1",
        ])
        .arg(&out_path);

    let out = cmd
        .output()
        .await
        .with_context(|| format!("Failed to resample TTS chunk {} with ffmpeg", chunk.chunk_index))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "ffmpeg failed converting TTS chunk {} (mime '{}'): {stderr}",
            chunk.chunk_index,
            chunk.mime_type
        );
    }

    let pcm = fs::read(&out_path)?;
    Ok(pcm)
}

/// Writes a standards-compliant RIFF/WAVE header + raw 16-bit little-endian PCM payload.
pub fn write_pcm16_wav(
    path: &Path,
    pcm_bytes: &[u8],
    sample_rate: u32,
    channels: u16,
) -> Result<()> {
    let bits_per_sample: u16 = 16;
    let byte_rate: u32 = sample_rate * (channels as u32) * (bits_per_sample as u32) / 8;
    let block_align: u16 = channels * (bits_per_sample / 8);
    let data_len: u32 = pcm_bytes
        .len()
        .try_into()
        .context("Stitched PCM audio exceeds 4 GiB WAV limit")?;
    let riff_size: u32 = 36u32
        .checked_add(data_len)
        .context("WAV header size overflow")?;

    let mut wav = Vec::with_capacity(44 + pcm_bytes.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_size.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // AudioFormat = 1 (PCM)
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&bits_per_sample.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(pcm_bytes);

    fs::write(path, wav).with_context(|| format!("Failed to write WAV file {}", path.display()))
}

#[derive(Debug, Deserialize)]
struct LoudnormStats {
    input_i: String,
    input_tp: String,
    input_lra: String,
    input_thresh: String,
    target_offset: String,
}

impl LoudnormStats {
    fn is_usable(&self) -> bool {
        [
            &self.input_i,
            &self.input_tp,
            &self.input_lra,
            &self.input_thresh,
            &self.target_offset,
        ]
        .iter()
        .all(|s| s.parse::<f64>().map(|v| v.is_finite()).unwrap_or(false))
    }
}

fn parse_loudnorm_stats(stderr: &str) -> Option<LoudnormStats> {
    let start = stderr.rfind('{')?;
    let end = stderr[start..].find('}')? + start + 1;
    serde_json::from_str::<LoudnormStats>(&stderr[start..end]).ok()
}

fn sanitize_id3_value(raw: &str) -> String {
    raw.chars()
        .map(|c| match c {
            '\r' | '\n' | '\0' => ' ',
            other => other,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_loudnorm_json_from_ffmpeg_stderr() {
        let sample = r#"
[Parsed_loudnorm_1 @ 000001]
{
	"input_i" : "-21.45",
	"input_tp" : "-3.12",
	"input_lra" : "6.80",
	"input_thresh" : "-31.80",
	"output_i" : "-16.01",
	"output_tp" : "-1.00",
	"output_lra" : "6.40",
	"output_thresh" : "-26.35",
	"normalization_type" : "dynamic",
	"target_offset" : "0.01"
}
"#;
        let stats = parse_loudnorm_stats(sample).expect("should parse");
        assert!(stats.is_usable());
        assert_eq!(stats.input_i, "-21.45");
        assert_eq!(stats.target_offset, "0.01");
    }
}
