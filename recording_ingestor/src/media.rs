use std::{
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context, Result, anyhow, ensure};
use gt_ffmpeg::{ffprobe, transcode};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
};
use types::ingestion::{IngestionMetadata, IngestionSilenceInterval};

const SAMPLE_RATE: u64 = 16_000;
// -60 dBFS, rounded down to a signed 16-bit sample, for at least 0.5 seconds.
const SILENCE_THRESHOLD: u16 = 32;
const MIN_SILENCE_SAMPLES: u64 = SAMPLE_RATE / 2;

pub(super) struct PreparedMedia {
    pub metadata: IngestionMetadata,
    pub hls: transcode::HLSOutput,
    pub audio: Option<PreparedAudio>,
    pub keyframes: Vec<PreparedKeyframe>,
}

pub(super) struct PreparedKeyframe {
    pub frame: u64,
    pub path: PathBuf,
}

pub(super) struct PreparedAudio {
    pub wav: PathBuf,
    pub waveform: PathBuf,
    pub silence: Vec<IngestionSilenceInterval>,
}

/// Prepare one verified local source, with all files confined to `scratch`.
pub(super) async fn prepare(
    source: &Path,
    scratch: &Path,
) -> Result<PreparedMedia> {
    let source_str = source.to_str().context("source path is not UTF-8")?;
    // Decode the source; never infer an exact count from duration or FPS.
    let mut probe = ffprobe::probe_with_frame_count(source_str)
        .await
        .map_err(|error| anyhow!("{error}"))
        .context("source frame-count probe failed")?;
    let frame_count = probe
        .video_frame_count()
        .map_err(|error| anyhow!("{error}"))?;
    let has_audio = probe
        .streams
        .iter()
        .any(|stream| stream.codec_type == "audio");
    // Do not expose the random local scratch path as part of source metadata.
    probe.format.filename = source
        .file_name()
        .context("missing source filename")?
        .to_string_lossy()
        .into_owned();
    let metadata = IngestionMetadata {
        frame_count,
        duration_seconds: probe.format.duration.map(f64::from),
        ffprobe_metadata: serde_json::to_value(probe)?,
    };

    let hls_dir = scratch.join("hls");
    tokio::fs::create_dir(&hls_dir).await?;
    let hls = transcode::hls(
        hls_dir.to_str().context("HLS path is not UTF-8")?,
        source_str,
        None,
    )
    .await
    .map_err(|error| anyhow!("{error}"))
    .context("HLS transcode failed")?;
    hls.validate_video_frame_count(frame_count)
        .map_err(|error| anyhow!("{error}"))?;

    let audio = if has_audio {
        Some(prepare_audio(source, scratch).await?)
    } else {
        None
    };
    let keyframes = prepare_keyframes(source, scratch, frame_count).await?;
    Ok(PreparedMedia {
        metadata,
        hls,
        audio,
        keyframes,
    })
}

fn ffmpeg(input: &Path) -> Command {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-nostdin", "-v", "error", "-xerror", "-i"])
        .arg(input)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

async fn prepare_keyframes(
    source: &Path,
    scratch: &Path,
    frame_count: u64,
) -> Result<Vec<PreparedKeyframe>> {
    // FFprobe emits decoded frames in presentation order. Timestamp-derived
    // filenames don't identify native frame ordinals for variable-rate inputs.
    let mut probe = Command::new("ffprobe");
    let mut child = probe
        .args([
            "-v",
            "error",
            "-err_detect",
            "+explode",
            "-select_streams",
            "v:0",
            "-show_entries",
            "frame=key_frame",
            "-of",
            "compact=p=1:nk=0",
        ])
        .arg(source)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting keyframe probe")?;
    let mut lines = BufReader::new(
        child
            .stdout
            .take()
            .context("missing keyframe probe output")?,
    )
    .lines();
    let mut stderr = child
        .stderr
        .take()
        .context("missing keyframe probe error pipe")?;
    let (positions, ()) = tokio::try_join!(
        async {
            let mut frame = 0;
            let mut positions = Vec::new();
            while let Some(line) = lines.next_line().await? {
                if line.is_empty() {
                    continue;
                }
                match line.trim_end_matches('|') {
                    "frame|key_frame=1" => positions.push(frame),
                    "frame|key_frame=0" => (),
                    _ => anyhow::bail!(
                        "unexpected keyframe probe record: {line}"
                    ),
                }
                frame += 1;
            }
            ensure!(
                frame == frame_count,
                "keyframe probe counted {frame} frames, expected {frame_count}"
            );
            Ok(positions)
        },
        async {
            let mut buffer = [0; 4096];
            let length = stderr.read(&mut buffer).await?;
            ensure!(
                length == 0,
                "keyframe probe failed: {}",
                String::from_utf8_lossy(&buffer[..length])
            );
            Ok(())
        }
    )?;
    ensure!(child.wait().await?.success(), "keyframe probe failed");
    if positions.is_empty() {
        return Ok(Vec::new());
    }

    let dir = scratch.join("keyframes");
    tokio::fs::create_dir(&dir).await?;
    // Sequential filenames pair the selected images with the probed ordinals
    // without relying on container time bases or an assumed FPS.
    let output = ffmpeg(source)
        .args([
            "-map",
            "0:v:0",
            "-vf",
            "select=eq(key\\,1),scale=200:-2",
            "-fps_mode",
            "passthrough",
            "-start_number",
            "0",
            "-threads:v",
            "1",
        ])
        .arg(dir.join("frame-%06d.png"))
        .output()
        .await
        .context("starting keyframe extraction")?;
    ensure!(
        output.status.success(),
        "keyframe extraction failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut files = tokio::fs::read_dir(&dir).await?;
    let mut count = 0;
    while files.next_entry().await?.is_some() {
        count += 1;
    }
    ensure!(
        count == positions.len(),
        "extracted {count} keyframe images, expected {}",
        positions.len()
    );
    let mut images = Vec::with_capacity(count);
    for (index, frame) in positions.into_iter().enumerate() {
        let path = dir.join(format!("frame-{index:06}.png"));
        ensure!(
            tokio::fs::metadata(&path).await?.len() > 0,
            "empty keyframe image"
        );
        images.push(PreparedKeyframe { frame, path });
    }
    Ok(images)
}

async fn prepare_audio(
    source: &Path,
    scratch: &Path,
) -> Result<PreparedAudio> {
    let wav = scratch.join("audio.wav");
    // Preserve recording-local elapsed time if this track starts late or has
    // timestamp gaps. A seekable output lets FFmpeg finalize the WAV header.
    let output = ffmpeg(source)
        .args([
            "-map",
            "0:a:0",
            "-ac",
            "1",
            "-af",
            "aresample=16000:async=1:first_pts=0",
            "-c:a",
            "pcm_s16le",
            "-rf64",
            "auto",
        ])
        .arg(&wav)
        .output()
        .await
        .context("starting audio extraction")?;
    ensure!(
        output.status.success(),
        "audio extraction failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let waveform = scratch.join("peaks.json");
    let silence = analyze_audio(&wav, &waveform).await?;
    Ok(PreparedAudio {
        wav,
        waveform,
        silence,
    })
}

fn seconds_at(sample: u64) -> f64 {
    sample as f64 / SAMPLE_RATE as f64
}

async fn analyze_audio(
    wav: &Path,
    waveform: &Path,
) -> Result<Vec<IngestionSilenceInterval>> {
    // Ask FFmpeg to demux the WAV, including its variable header, but scan
    // raw samples as a stream. No second audio file or duration-sized buffer.
    let mut child = ffmpeg(wav)
        .args(["-map", "0:a:0", "-c:a", "copy", "-f", "s16le", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("starting audio analysis")?;
    let mut stream = child.stdout.take().context("missing PCM output pipe")?;
    let mut buffer = [0; 32 * 1024];
    let mut remainder = 0;
    let mut samples = 0;
    let mut peak = 0;
    let mut peaks = Vec::new();
    let mut quiet_since = None;
    let mut silence = Vec::new();

    let mut finish_silence = |start, end| {
        if end - start >= MIN_SILENCE_SAMPLES {
            silence.push(IngestionSilenceInterval {
                start_seconds: seconds_at(start),
                end_seconds: seconds_at(end),
            });
        }
    };

    loop {
        let read = stream.read(&mut buffer[remainder..]).await?;
        if read == 0 {
            break;
        }
        let mut pairs = buffer[..read + remainder].chunks_exact(2);
        for pair in &mut pairs {
            let amplitude =
                i16::from_le_bytes([pair[0], pair[1]]).unsigned_abs();
            peak = peak.max(amplitude);
            if amplitude <= SILENCE_THRESHOLD {
                quiet_since.get_or_insert(samples);
            } else if let Some(start) = quiet_since.take() {
                finish_silence(start, samples);
            }
            samples += 1;
            if samples % SAMPLE_RATE == 0 {
                peaks.push(f64::from(peak) / 32768.0);
                peak = 0;
            }
        }
        remainder = pairs.remainder().len();
        if let Some(&byte) = pairs.remainder().first() {
            buffer[0] = byte;
        }
    }
    ensure!(child.wait().await?.success(), "audio analysis failed");
    ensure!(
        remainder == 0 && samples > 0,
        "missing or incomplete PCM samples"
    );
    if samples % SAMPLE_RATE != 0 {
        peaks.push(f64::from(peak) / 32768.0);
    }
    if let Some(start) = quiet_since {
        finish_silence(start, samples);
    }
    tokio::fs::write(
        waveform,
        serde_json::to_vec(&serde_json::json!({
            "peaks": peaks,
            "duration": seconds_at(samples),
        }))?,
    )
    .await?;
    Ok(silence)
}
