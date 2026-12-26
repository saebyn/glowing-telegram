use std::collections::BTreeMap;
use std::env;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use aws_config::BehaviorVersion;
use aws_sdk_lambda::{primitives::Blob, types::InvocationType};
use aws_sdk_s3::primitives::ByteStream;
use figment::{Figment, providers::Env};
use gt_ffmpeg::edit::build_ffmpeg_command;
use serde::Deserialize;
use tempfile::{NamedTempFile, TempDir};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::JoinSet;
use types::{
    AudioChannelKeyframe, AudioChannelMixing, CutList, CutListVersion,
    InputMedia, MediaSection, OutputTrack, OverlayTrack, OverlayTrackType,
    TransitionInClass, TransitionInType, TransitionOutClass,
};
use uuid::Uuid;

const FRAME_RATE: f32 = 60.0;
const FRAMES_PER_SECOND: i64 = 60;
const RESOLUTION: (u32, u32) = (2560, 1440);

#[derive(Deserialize)]
struct Config {
    input_bucket: String,
    output_bucket: String,
    staging_bucket: String,
    reporter_function: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RenderManifest {
    version: u32,
    render_id: String,
    cut_list: RenderCutList,
    output_key: String,
}

struct ProgressReporter<'a> {
    lambda: aws_sdk_lambda::Client,
    function: &'a str,
    render_id: &'a str,
    batch_job_id: &'a str,
}

impl ProgressReporter<'_> {
    async fn publish(&self, percent: i32) -> Result<()> {
        let payload = serde_json::json!({
            "renderId": self.render_id,
            "batchJobId": self.batch_job_id,
            "percent": percent,
        });
        self.lambda
            .invoke()
            .function_name(self.function)
            .invocation_type(InvocationType::Event)
            .payload(Blob::new(serde_json::to_vec(&payload)?))
            .send()
            .await?;
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RenderCutList {
    version: String,
    input_media: Vec<RenderInputMedia>,
    output_track: Vec<RenderOutputTrack>,
    #[serde(default)]
    audio_mixing: Option<Vec<RenderAudioMixing>>,
    #[serde(default)]
    overlay_tracks: Option<Vec<RenderOverlayTrack>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RenderInputMedia {
    s3_location: String,
    #[serde(default = "default_bucket_alias")]
    bucket_alias: String,
    sections: Vec<RenderMediaSection>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RenderMediaSection {
    start_frame: i64,
    end_frame: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RenderOutputTrack {
    media_index: i64,
    section_index: i64,
    #[serde(default)]
    transition_in: Option<RenderTransition>,
    #[serde(default)]
    transition_out: Option<RenderTransition>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum RenderTransitionType {
    Cut,
    Fade,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RenderTransition {
    #[serde(rename = "type")]
    transition_type: RenderTransitionType,
    duration_frames: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RenderAudioMixing {
    source_channel: i64,
    output_channel: i64,
    #[serde(default)]
    keyframes: Option<Vec<RenderAudioKeyframe>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenderAudioKeyframe {
    frame: i64,
    volume: f64,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RenderOverlayType {
    Alpha,
    Colorkey,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RenderOverlayTrack {
    media_index: i64,
    section_index: i64,
    start_frame: i64,
    #[serde(rename = "type")]
    overlay_type: RenderOverlayType,
    #[serde(default)]
    x: Option<f64>,
    #[serde(default)]
    y: Option<f64>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let attempt_id = exactly_one_argument()?;
    ensure!(
        Uuid::parse_str(&attempt_id)?.to_string() == attempt_id,
        "invalid render attempt ID"
    );
    let batch_job_id =
        env::var("AWS_BATCH_JOB_ID").context("AWS_BATCH_JOB_ID is not set")?;
    let config: Config = Figment::new()
        .merge(Env::raw())
        .extract()
        .context("load configuration from environment")?;
    ensure!(!config.input_bucket.is_empty(), "INPUT_BUCKET is empty");
    ensure!(!config.output_bucket.is_empty(), "OUTPUT_BUCKET is empty");

    let aws_config =
        aws_config::defaults(BehaviorVersion::latest()).load().await;
    let s3 = aws_sdk_s3::Client::new(&aws_config);
    let manifest = s3
        .get_object()
        .bucket(&config.staging_bucket)
        .key(format!("inputs/{attempt_id}.json"))
        .send()
        .await
        .context("load render input manifest")?;
    let manifest: RenderManifest =
        serde_json::from_slice(&manifest.body.collect().await?.into_bytes())
            .context("decode render input manifest")?;
    ensure!(
        manifest.version == 1,
        "unsupported render input manifest version"
    );
    validate_s3_key(&manifest.output_key)?;
    let reporter = ProgressReporter {
        lambda: aws_sdk_lambda::Client::new(&aws_config),
        function: &config.reporter_function,
        render_id: &manifest.render_id,
        batch_job_id: &batch_job_id,
    };
    let render_seconds = process(
        &config,
        &s3,
        &reporter,
        manifest.cut_list,
        &manifest.output_key,
    )
    .await?;
    let result =
        serde_json::json!({ "version": 1, "renderSeconds": render_seconds });
    s3.put_object()
        .bucket(&config.staging_bucket)
        .key(format!("results/{attempt_id}/{batch_job_id}.json"))
        .body(ByteStream::from(serde_json::to_vec(&result)?))
        .content_type("application/json")
        .send()
        .await
        .context("store render result manifest")?;
    Ok(())
}

fn exactly_one_argument() -> Result<String> {
    let mut args = env::args();
    let program = args.next().unwrap_or_else(|| "render_job_new".to_owned());
    let Some(attempt_id) = args.next() else {
        bail!("usage: {program} <attemptId>");
    };
    ensure!(args.next().is_none(), "usage: {program} <attemptId>");
    Ok(attempt_id)
}

fn default_bucket_alias() -> String {
    "default".to_owned()
}

type InputBuckets = BTreeMap<String, String>;

fn input_buckets(
    default: &str,
    additional: Option<&str>,
) -> Result<InputBuckets> {
    let mut buckets: InputBuckets =
        serde_json::from_str(additional.unwrap_or("{}"))
            .context("decode ADDITIONAL_INPUT_BUCKETS")?;
    ensure!(
        buckets
            .iter()
            .all(|(alias, name)| !alias.is_empty() && !name.is_empty()),
        "empty input bucket alias or name"
    );
    ensure!(
        buckets
            .insert(default_bucket_alias(), default.to_owned())
            .is_none(),
        "default bucket alias is reserved"
    );
    Ok(buckets)
}

// Keep S3 keys out of local paths. A repeated object shares one download,
// even if the cut list references it through different aliases.
type Downloads = BTreeMap<(String, String), String>;

struct RenderPlan {
    cut_list: CutList,
    duration_frames: i64,
    downloads: Downloads,
}

async fn process(
    config: &Config,
    s3: &aws_sdk_s3::Client,
    reporter: &ProgressReporter<'_>,
    source: RenderCutList,
    output_key: &str,
) -> Result<i32> {
    let additional = env::var("ADDITIONAL_INPUT_BUCKETS").ok();
    let buckets = input_buckets(&config.input_bucket, additional.as_deref())?;
    let RenderPlan {
        cut_list,
        duration_frames,
        downloads,
    } = normalize_cut_list(source, &buckets)?;

    let input_dir = tempfile::tempdir().context("create input directory")?;
    download_inputs(s3, downloads, &input_dir).await?;

    let output = NamedTempFile::new().context("create output file")?;
    run_ffmpeg(
        &cut_list,
        input_dir.path(),
        output.path(),
        duration_frames,
        reporter,
    )
    .await?;
    upload_output(s3, &config.output_bucket, output_key, output.path())
        .await?;

    duration_seconds(duration_frames)
}

async fn download_inputs(
    s3: &aws_sdk_s3::Client,
    inputs: Downloads,
    input_dir: &TempDir,
) -> Result<()> {
    let mut downloads = JoinSet::new();

    for ((bucket, key), filename) in inputs {
        let s3 = s3.clone();
        let destination = input_dir.path().join(filename);
        downloads.spawn(async move {
            let object = s3
                .get_object()
                .bucket(&bucket)
                .key(&key)
                .send()
                .await
                .with_context(|| {
                    format!("download s3 input s3://{bucket}/{key}")
                })?;
            let mut source = object.body.into_async_read();
            let mut file = tokio::fs::File::create(&destination)
                .await
                .with_context(|| format!("create local input {key}"))?;
            tokio::io::copy(&mut source, &mut file)
                .await
                .with_context(|| format!("write local input {key}"))?;
            Result::<()>::Ok(())
        });
    }

    while let Some(download) = downloads.join_next().await {
        download.context("input download task panicked")??;
    }
    Ok(())
}

// FFmpeg progress measures encoding only: downloads precede it and upload follows it.
// Reserve 100 for the completion transaction, after the upload has succeeded.
fn frame_percentage(frame: u64, duration_frames: i64) -> Option<i32> {
    let duration = u128::try_from(duration_frames).ok().filter(|d| *d > 0)?;
    let percent = (u128::from(frame) * 100 / duration).min(99);
    Some(i32::try_from(percent).expect("percentage is at most 99"))
}

fn parse_frame(line: &[u8]) -> Option<u64> {
    let value = line.strip_prefix(b"frame=")?;
    std::str::from_utf8(value).ok()?.trim().parse().ok()
}

struct ProgressThrottle {
    last_percent: i32,
    last_write: Option<Instant>,
}

impl ProgressThrottle {
    fn should_write(&self, percent: i32, now: Instant) -> bool {
        percent > self.last_percent
            && self.last_write.is_none_or(|last| {
                now.duration_since(last) >= Duration::from_secs(5)
            })
    }

    fn recorded(&mut self, percent: i32, now: Instant) {
        self.last_percent = percent;
        self.last_write = Some(now);
    }
}

// Consume fixed-size chunks and discard oversized lines. A watch channel retains
// only the latest frame, so slow database writes cannot block FFmpeg's stdout.
async fn read_progress<R: AsyncRead + Unpin>(
    mut input: R,
    sender: watch::Sender<u64>,
) -> std::io::Result<()> {
    let mut chunk = [0_u8; 4096];
    let mut line = Vec::new();
    let mut oversized = false;
    loop {
        let count = input.read(&mut chunk).await?;
        if count == 0 {
            break;
        }
        for &byte in &chunk[..count] {
            if byte == b'\n' {
                if !oversized {
                    if let Some(frame) = parse_frame(&line) {
                        sender.send_if_modified(|current| {
                            if frame > *current {
                                *current = frame;
                                true
                            } else {
                                false
                            }
                        });
                    }
                }
                line.clear();
                oversized = false;
            } else if line.len() < 1024 && !oversized {
                line.push(byte);
            } else {
                oversized = true;
            }
        }
    }
    Ok(())
}

// Keep the end of stderr, where FFmpeg normally prints its fatal error.
async fn read_stderr<R: AsyncRead + Unpin>(
    mut input: R,
) -> std::io::Result<Vec<u8>> {
    const LIMIT: usize = 16_000;
    let mut tail = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let count = input.read(&mut chunk).await?;
        if count == 0 {
            break;
        }
        tail.extend_from_slice(&chunk[..count]);
        if tail.len() > LIMIT {
            tail.drain(..tail.len() - LIMIT);
        }
    }
    Ok(tail)
}

async fn run_ffmpeg(
    cut_list: &CutList,
    input_dir: &Path,
    output: &Path,
    duration_frames: i64,
    reporter: &ProgressReporter<'_>,
) -> Result<()> {
    let output = output
        .to_str()
        .ok_or_else(|| anyhow!("output path is not valid UTF-8"))?;
    let mut command =
        build_ffmpeg_command(cut_list, FRAME_RATE, output, RESOLUTION);
    command
        .current_dir(input_dir)
        .arg("-progress")
        .arg("pipe:1");
    run_render_command(&mut command, duration_frames, Some(reporter)).await
}

async fn run_render_command(
    command: &mut Command,
    duration_frames: i64,
    reporter: Option<&ProgressReporter<'_>>,
) -> Result<()> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ffmpeg render command")?;
    let stdout = child.stdout.take().context("capture ffmpeg stdout")?;
    let stderr = child.stderr.take().context("capture ffmpeg stderr")?;
    let (sender, mut receiver) = watch::channel(0_u64);
    let progress_task = tokio::spawn(read_progress(stdout, sender));
    let stderr_task = tokio::spawn(read_stderr(stderr));
    let mut throttle = ProgressThrottle {
        last_percent: 0,
        last_write: None,
    };
    let mut updates_enabled = reporter.is_some();
    let status = loop {
        tokio::select! {
            result = child.wait() => break result.context("wait for ffmpeg")?,
            changed = receiver.changed(), if updates_enabled => {
                if changed.is_err() { updates_enabled = false; continue; }
                let frame = *receiver.borrow_and_update();
                let Some(percent) = frame_percentage(frame, duration_frames) else { continue; };
                let now = Instant::now();
                if !throttle.should_write(percent, now) { continue; }
                let update = reporter.expect("updates require a reporter").publish(percent);
                match tokio::time::timeout(Duration::from_secs(5), update).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::warn!(%error, "could not report render progress"),
                    Err(_) => tracing::warn!("render progress report timed out"),
                }
                throttle.recorded(percent, now);
            }
        }
    };
    let progress_result =
        progress_task.await.context("progress reader task failed")?;
    let stderr = stderr_task
        .await
        .context("stderr reader task failed")?
        .context("read ffmpeg stderr")?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        let diagnostic: String = stderr
            .trim()
            .chars()
            .rev()
            .take(4_000)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        bail!("ffmpeg exited with {status}: {diagnostic}");
    }
    progress_result.context("read ffmpeg progress")?;
    Ok(())
}

async fn upload_output(
    s3: &aws_sdk_s3::Client,
    bucket: &str,
    key: &str,
    output: &Path,
) -> Result<()> {
    s3.put_object()
        .bucket(bucket)
        .key(key)
        .content_type("video/mp4")
        .body(
            ByteStream::from_path(output)
                .await
                .context("open rendered output for upload")?,
        )
        .send()
        .await
        .with_context(|| {
            format!("upload rendered output to s3://{bucket}/{key}")
        })?;
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn normalize_cut_list(
    mut source: RenderCutList,
    buckets: &InputBuckets,
) -> Result<RenderPlan> {
    ensure!(source.version == "1.0.0", "unsupported cut list version");
    ensure!(
        !source.input_media.is_empty(),
        "inputMedia must not be empty"
    );
    ensure!(
        source.input_media.len() <= 255,
        "too many input media items"
    );
    ensure!(
        !source.output_track.is_empty(),
        "outputTrack must not be empty"
    );
    ensure!(
        source.output_track.len() <= 255,
        "too many output track items"
    );
    ensure!(
        source.overlay_tracks.as_ref().map_or(0, Vec::len) <= 255,
        "too many overlay track items"
    );

    let mut downloads = Downloads::new();
    for (media_index, media) in source.input_media.iter_mut().enumerate() {
        validate_s3_key(&media.s3_location).with_context(|| {
            format!("invalid inputMedia[{media_index}].s3Location")
        })?;
        let bucket = buckets.get(&media.bucket_alias).with_context(|| {
            format!("unknown inputMedia[{media_index}].bucketAlias")
        })?;
        let object = (bucket.clone(), std::mem::take(&mut media.s3_location));
        let filename = downloads
            .entry(object)
            .or_insert_with(|| format!("input-{media_index}"));
        media.s3_location.clone_from(filename);
        ensure!(
            !media.sections.is_empty(),
            "inputMedia[{media_index}].sections must not be empty"
        );
        for (section_index, section) in media.sections.iter().enumerate() {
            ensure!(
                section.start_frame >= 0
                    && section.end_frame > section.start_frame,
                "invalid inputMedia[{media_index}].sections[{section_index}] frame range"
            );
        }
    }

    let mut duration_frames = 0_i64;
    for (index, track) in source.output_track.iter().enumerate() {
        let section = referenced_section(
            &source,
            track.media_index,
            track.section_index,
        )
        .with_context(|| format!("invalid outputTrack[{index}] reference"))?;
        let section_frames = section.end_frame - section.start_frame;
        duration_frames = duration_frames
            .checked_add(section_frames)
            .ok_or_else(|| anyhow!("timeline duration overflow"))?;
        validate_transition(
            track.transition_in.as_ref(),
            section_frames,
            index,
            "transitionIn",
        )?;
        validate_transition(
            track.transition_out.as_ref(),
            section_frames,
            index,
            "transitionOut",
        )?;

        if index > 0 {
            if let Some(transition) = &track.transition_in {
                if transition.transition_type == RenderTransitionType::Fade {
                    let previous = &source.output_track[index - 1];
                    let previous_section = referenced_section(
                        &source,
                        previous.media_index,
                        previous.section_index,
                    )?;
                    ensure!(
                        transition.duration_frames
                            <= previous_section.end_frame
                                - previous_section.start_frame,
                        "outputTrack[{index}].transitionIn exceeds previous section"
                    );
                    duration_frames -= transition.duration_frames;
                }
            }
        }
    }
    ensure!(duration_frames > 0, "timeline duration must be positive");

    if let Some(overlays) = &source.overlay_tracks {
        for (index, overlay) in overlays.iter().enumerate() {
            referenced_section(
                &source,
                overlay.media_index,
                overlay.section_index,
            )
            .with_context(|| {
                format!("invalid overlayTracks[{index}] reference")
            })?;
            ensure!(
                overlay.start_frame >= 0,
                "overlayTracks[{index}].startFrame is negative"
            );
            ensure!(
                overlay.x.is_none_or(f64::is_finite),
                "overlayTracks[{index}].x is not finite"
            );
            ensure!(
                overlay.y.is_none_or(f64::is_finite),
                "overlayTracks[{index}].y is not finite"
            );
        }
    }

    if let Some(mixing) = &source.audio_mixing {
        for (index, channel) in mixing.iter().enumerate() {
            ensure!(
                channel.source_channel >= 0 && channel.output_channel >= 0,
                "audioMixing[{index}] has a negative channel"
            );
            for keyframe in channel.keyframes.iter().flatten() {
                ensure!(
                    keyframe.frame >= 0
                        && keyframe.volume.is_finite()
                        && keyframe.volume >= 0.0,
                    "audioMixing[{index}] has an invalid keyframe"
                );
            }
        }
    }

    let cut_list = CutList {
        version: CutListVersion::The100,
        input_media: source
            .input_media
            .into_iter()
            .map(|media| InputMedia {
                s3_location: media.s3_location,
                sections: media
                    .sections
                    .into_iter()
                    .map(|section| MediaSection {
                        start_frame: section.start_frame,
                        end_frame: section.end_frame,
                    })
                    .collect(),
            })
            .collect(),
        output_track: source
            .output_track
            .into_iter()
            .map(|track| OutputTrack {
                media_index: track.media_index,
                section_index: track.section_index,
                transition_in: track.transition_in.map(|transition| {
                    TransitionInClass {
                        transition_type: transition.transition_type.into(),
                        duration: transition.duration_frames,
                    }
                }),
                transition_out: track.transition_out.map(|transition| {
                    TransitionOutClass {
                        transition_type: transition.transition_type.into(),
                        duration: transition.duration_frames,
                    }
                }),
            })
            .collect(),
        audio_mixing: source.audio_mixing.map(|mixing| {
            mixing
                .into_iter()
                .map(|channel| AudioChannelMixing {
                    source_channel: channel.source_channel,
                    output_channel: channel.output_channel,
                    keyframes: channel.keyframes.map(|keyframes| {
                        keyframes
                            .into_iter()
                            .map(|keyframe| AudioChannelKeyframe {
                                frame: keyframe.frame,
                                volume: keyframe.volume,
                            })
                            .collect()
                    }),
                })
                .collect()
        }),
        overlay_tracks: source.overlay_tracks.map(|overlays| {
            overlays
                .into_iter()
                .map(|overlay| OverlayTrack {
                    media_index: overlay.media_index,
                    section_index: overlay.section_index,
                    start_frame: overlay.start_frame,
                    overlay_track_type: overlay.overlay_type.into(),
                    x: overlay.x,
                    y: overlay.y,
                })
                .collect()
        }),
    };

    Ok(RenderPlan {
        cut_list,
        duration_frames,
        downloads,
    })
}

fn referenced_section(
    source: &RenderCutList,
    media_index: i64,
    section_index: i64,
) -> Result<&RenderMediaSection> {
    let media_index =
        usize::try_from(media_index).context("negative mediaIndex")?;
    let section_index =
        usize::try_from(section_index).context("negative sectionIndex")?;
    source
        .input_media
        .get(media_index)
        .and_then(|media| media.sections.get(section_index))
        .ok_or_else(|| anyhow!("media or section index is out of range"))
}

fn validate_transition(
    transition: Option<&RenderTransition>,
    section_frames: i64,
    track_index: usize,
    field: &str,
) -> Result<()> {
    if let Some(transition) = transition {
        ensure!(
            transition.duration_frames >= 0
                && transition.duration_frames <= section_frames,
            "outputTrack[{track_index}].{field}.durationFrames is invalid"
        );
        if transition.transition_type == RenderTransitionType::Fade {
            ensure!(
                transition.duration_frames > 0,
                "outputTrack[{track_index}].{field} fade duration must be positive"
            );
        }
    }
    Ok(())
}

fn validate_s3_key(key: &str) -> Result<()> {
    ensure!(!key.is_empty(), "key is empty");
    ensure!(
        !key.contains('\\') && !key.contains('\0'),
        "key contains an unsafe character"
    );
    ensure!(
        key.split('/')
            .all(|part| !part.is_empty() && part != "." && part != ".."),
        "key must be a safe relative path"
    );
    Ok(())
}

fn duration_seconds(duration_frames: i64) -> Result<i32> {
    ensure!(duration_frames > 0, "timeline duration must be positive");
    let seconds = duration_frames
        .checked_add(FRAMES_PER_SECOND - 1)
        .ok_or_else(|| anyhow!("timeline duration overflow"))?
        / FRAMES_PER_SECOND;
    i32::try_from(seconds).context("timeline duration exceeds database range")
}

impl From<RenderTransitionType> for TransitionInType {
    fn from(value: RenderTransitionType) -> Self {
        match value {
            RenderTransitionType::Cut => Self::Cut,
            RenderTransitionType::Fade => Self::Fade,
        }
    }
}

impl From<RenderOverlayType> for OverlayTrackType {
    fn from(value: RenderOverlayType) -> Self {
        match value {
            RenderOverlayType::Alpha => Self::Alpha,
            RenderOverlayType::Colorkey => Self::Colorkey,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_progress_frames_and_ignores_invalid_lines() {
        assert_eq!(parse_frame(b"frame=   123"), Some(123));
        assert_eq!(parse_frame(b"frame=N/A"), None);
        assert_eq!(parse_frame(b"frame=-1"), None);
        assert_eq!(parse_frame(b"out_time_us=123"), None);
        assert_eq!(parse_frame(b"frame=18446744073709551616"), None);
    }

    #[test]
    fn percentage_uses_timeline_frames_and_reserves_completion() {
        assert_eq!(frame_percentage(0, 270), Some(0));
        assert_eq!(frame_percentage(1, 270), Some(0));
        assert_eq!(frame_percentage(135, 270), Some(50));
        assert_eq!(frame_percentage(269, 270), Some(99));
        assert_eq!(frame_percentage(270, 270), Some(99));
        assert_eq!(frame_percentage(u64::MAX, 270), Some(99));
        assert_eq!(frame_percentage(1, 0), None);
        assert_eq!(frame_percentage(1, -1), None);
    }

    #[test]
    fn throttle_requires_increasing_progress_and_elapsed_time() {
        let now = Instant::now();
        let mut throttle = ProgressThrottle {
            last_percent: 0,
            last_write: None,
        };
        assert!(!throttle.should_write(0, now));
        assert!(throttle.should_write(1, now));
        throttle.recorded(1, now);
        assert!(!throttle.should_write(2, now + Duration::from_secs(4)));
        assert!(!throttle.should_write(1, now + Duration::from_secs(5)));
        assert!(!throttle.should_write(0, now + Duration::from_secs(5)));
        assert!(throttle.should_write(2, now + Duration::from_secs(5)));
    }

    #[tokio::test]
    async fn progress_reader_handles_missing_invalid_and_regressing_values() {
        let (sender, receiver) = watch::channel(0);
        let input = &b"frame=N/A\nframe=12\nframe=5\nframe=20\n"[..];
        read_progress(input, sender).await.unwrap();
        assert_eq!(*receiver.borrow(), 20);
        let (sender, receiver) = watch::channel(0);
        read_progress(&b"progress=end\n"[..], sender).await.unwrap();
        assert_eq!(*receiver.borrow(), 0);
    }

    #[tokio::test]
    async fn process_failure_retains_stderr_even_without_progress() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf 'useful failure' >&2; exit 7"]);
        let error = run_render_command(&mut command, 60, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("useful failure"));
        assert!(error.contains('7'));
    }

    #[tokio::test]
    async fn process_succeeds_without_progress() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf 'no progress' >&2"]);
        run_render_command(&mut command, 60, None).await.unwrap();
    }

    fn cut_list_json() -> serde_json::Value {
        json!({
            "version": "1.0.0",
            "inputMedia": [{
                "s3Location": "new/tenant/stream/clip.mp4",
                "sections": [
                    { "startFrame": 60, "endFrame": 180 },
                    { "startFrame": 240, "endFrame": 420 }
                ]
            }],
            "outputTrack": [
                { "mediaIndex": 0, "sectionIndex": 0 },
                {
                    "mediaIndex": 0,
                    "sectionIndex": 1,
                    "transitionIn": { "type": "fade", "durationFrames": 30 },
                    "transitionOut": { "type": "cut", "durationFrames": 0 }
                }
            ]
        })
    }

    #[test]
    fn normalizes_duration_frames_and_computes_timeline() {
        let source: RenderCutList =
            serde_json::from_value(cut_list_json()).unwrap();
        let buckets = input_buckets("originals", None).unwrap();
        let RenderPlan {
            cut_list: normalized,
            duration_frames: frames,
            downloads,
        } = normalize_cut_list(source, &buckets).unwrap();
        assert_eq!(
            downloads
                [&("originals".into(), "new/tenant/stream/clip.mp4".into())],
            normalized.input_media[0].s3_location
        );

        assert_eq!(frames, 270);
        assert_eq!(
            normalized.output_track[1]
                .transition_in
                .as_ref()
                .unwrap()
                .duration,
            30
        );
        assert_eq!(
            normalized.output_track[1]
                .transition_out
                .as_ref()
                .unwrap()
                .duration,
            0
        );
    }

    #[test]
    fn mixed_sources_preserve_indexes_and_deduplicate_by_bucket_and_key() {
        let buckets =
            input_buckets("originals", Some(r#"{"archive":"old-videos"}"#))
                .unwrap();
        let mut value = cut_list_json();
        let first = value["inputMedia"][0].clone();
        let mut other = first.clone();
        other["bucketAlias"] = json!("archive");
        value["inputMedia"] = json!([first, other, first]);
        value["outputTrack"][1]["mediaIndex"] = json!(1);
        let plan = normalize_cut_list(
            serde_json::from_value(value).unwrap(),
            &buckets,
        )
        .unwrap();
        let key = "new/tenant/stream/clip.mp4".to_owned();
        let media = plan.cut_list.input_media;
        assert_eq!(plan.downloads.len(), 2);
        assert_eq!(
            plan.downloads[&("originals".into(), key.clone())],
            media[0].s3_location
        );
        assert_eq!(
            plan.downloads[&("old-videos".into(), key)],
            media[1].s3_location
        );
        assert_ne!(media[0].s3_location, media[1].s3_location);
        assert_eq!(media[0].s3_location, media[2].s3_location);
        assert_eq!(plan.cut_list.output_track[1].media_index, 1);
    }

    #[test]
    fn rejects_unconfigured_sources_and_invalid_configuration() {
        let buckets = input_buckets("originals", None).unwrap();
        for alias in ["", "other", "originals"] {
            let mut value = cut_list_json();
            value["inputMedia"][0]["bucketAlias"] = json!(alias);
            let source = serde_json::from_value(value).unwrap();
            assert!(normalize_cut_list(source, &buckets).is_err());
        }
        for invalid in
            ["bad", r#"{"default":"override"}"#, r#"{"archive":""}"#]
        {
            assert!(input_buckets("originals", Some(invalid)).is_err());
        }
    }

    #[test]
    fn rejects_unsafe_keys_and_invalid_references() {
        let buckets = input_buckets("originals", None).unwrap();
        let mut value = cut_list_json();
        value["inputMedia"][0]["s3Location"] = json!("../secret.mp4");
        let source: RenderCutList = serde_json::from_value(value).unwrap();
        assert!(normalize_cut_list(source, &buckets).is_err());

        let mut value = cut_list_json();
        value["outputTrack"][0]["sectionIndex"] = json!(9);
        let source: RenderCutList = serde_json::from_value(value).unwrap();
        assert!(normalize_cut_list(source, &buckets).is_err());
    }

    #[test]
    fn rounds_partial_timeline_seconds_up_at_sixty_fps() {
        assert_eq!(duration_seconds(60).unwrap(), 1);
        assert_eq!(duration_seconds(61).unwrap(), 2);
        assert_eq!(duration_seconds(3_600).unwrap(), 60);
        assert!(duration_seconds(0).is_err());
    }
}
