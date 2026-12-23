use aws_config::{
    BehaviorVersion, SdkConfig, meta::region::RegionProviderChain,
};
use aws_sdk_s3::{
    operation::get_object::GetObjectOutput, primitives::ByteStream,
};
use figment::{Figment, providers::Env};
use gt_ffmpeg::{audio_extraction, ffprobe, keyframes_extraction};
use gt_ingestion_state::{
    Client, DetectedSilence, HlsSegment, HlsUpload, STEP_AUDIO_UPLOAD,
    STEP_KEYFRAMES, STEP_METADATA, STEP_PEAKS, STEP_SILENCE,
    STEP_TRANSCODE_HLS, SourceMetadata, Versioned, VideoIngestionResults,
};
use serde::Deserialize;
use std::{collections::HashMap, env};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const STEP_VERSION_AUDIO_UPLOAD: &str = "v1.0.0";
const STEP_VERSION_KEYFRAMES: &str = "v1.0.0";
const STEP_VERSION_METADATA: &str = "v1.1.0";
const STEP_VERSION_SILENCE: &str = "v1.0.0";
const STEP_VERSION_TRANSCODE_HLS: &str = "v1.3.0";
const STEP_VERSION_PEAKS: &str = "v1.0.0";

#[derive(Deserialize, Debug, Clone)]
struct Config {
    input_bucket: String,

    output_bucket: String,
    #[serde(default)]
    output_layout: OutputLayout,
    keyframes_prefix: String,
    audio_prefix: String,
    peaks_prefix: String,
    transcode_prefix: String,

    ingestion_state_function_arn: String,

    // Input audio volume is less or equal to a noise tolerance value
    noise_tolerance: f64,
    // Minimum detected noise duration
    silence_duration: f64,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum OutputLayout {
    #[default]
    MediaFirst,
    RecordingFirst,
}

struct OutputKeys {
    audio: String,
    keyframes: String,
    transcode: String,
    peaks: String,
}

impl Config {
    fn output_keys(&self, base: &str, hls_version: &str) -> OutputKeys {
        let path = |category: &str| match self.output_layout {
            OutputLayout::MediaFirst => format!("{category}/{base}"),
            OutputLayout::RecordingFirst => format!("{base}/{category}"),
        };
        OutputKeys {
            audio: path(&self.audio_prefix),
            keyframes: path(&self.keyframes_prefix),
            transcode: format!(
                "{}/{hls_version}",
                path(&self.transcode_prefix)
            ),
            peaks: format!("{}.json", path(&self.peaks_prefix)),
        }
    }
}

fn load_config() -> Result<Config, figment::Error> {
    let figment = Figment::new().merge(Env::raw());

    figment.extract()
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let region_provider =
        RegionProviderChain::default_provider().or_else("us-east-1");
    let aws_config = aws_config::defaults(BehaviorVersion::latest())
        .region(region_provider)
        .load()
        .await;

    // Read configuration from environment variables with figment
    let config = load_config().expect("failed to load config");

    let args: Vec<_> = env::args().skip(1).collect();
    let [recording_id, input_key, output_key, track] = args.as_slice() else {
        panic!(
            "Usage: video_ingestor <recording_id> <input_key> <output_key> <speech_track_number>"
        );
    };
    let speech_track_number =
        track.parse::<u32>().expect("invalid speech track number");
    let current_versions = recording_versions(
        recording_id,
        input_key,
        output_key,
        speech_track_number,
        config.output_layout,
    );
    let keys =
        config.output_keys(output_key, &current_versions[STEP_TRANSCODE_HLS]);
    let state = Client::new(
        aws_sdk_lambda::Client::new(&aws_config),
        config.ingestion_state_function_arn,
    );
    let stored_versions = state
        .get_ingestion_versions(recording_id)
        .await
        .expect("failed to retrieve ingestion versions");
    let plan =
        build_ingestion_version_plan(&stored_versions, &current_versions);

    tracing::info!(
        "Ingestion plan for {}: audio_upload={}, keyframes={}, metadata={}, silence={}, transcode_hls={}, peaks={}",
        input_key,
        plan.should_run_audio_upload,
        plan.should_run_keyframes,
        plan.should_run_metadata,
        plan.should_run_silence,
        plan.should_run_transcode_hls,
        plan.should_run_peaks,
    );

    let should_run_any_step = plan.should_run_audio_upload
        || plan.should_run_keyframes
        || plan.should_run_metadata
        || plan.should_run_silence
        || plan.should_run_transcode_hls
        || plan.should_run_peaks;

    if !should_run_any_step {
        tracing::info!(
            "All ingestion steps are already current for key: {}",
            input_key
        );
        return;
    }

    let input_video_file_path = download_s3_object_to_tempfile(
        &aws_config,
        &config.input_bucket,
        input_key,
    )
    .await;

    let needs_audio_file =
        plan.should_run_audio_upload || plan.should_run_peaks;
    let audio_temp_file_path = if needs_audio_file {
        // Extract audio to disk first so that the peaks task can read the same
        // temp file concurrently with the S3 upload.
        let audio_temp_file_path = {
            use std::time::{SystemTime, UNIX_EPOCH};

            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time before UNIX_EPOCH")
                .as_millis();

            std::env::temp_dir()
                .join(format!("audiofile-{}-{}.wav", std::process::id(), ts))
                .to_string_lossy()
                .to_string()
        };
        let audio_stdout = audio_extraction::extract(
            &input_video_file_path,
            speech_track_number,
        )
        .expect("failed to extract audio");
        save_stdio_to_file(audio_stdout, &audio_temp_file_path)
            .await
            .expect("failed to save audio to file");
        Some(audio_temp_file_path)
    } else {
        None
    };

    let audio_handle = if plan.should_run_audio_upload {
        Some(upload_audio_to_s3(
            &aws_config,
            keys.audio,
            audio_temp_file_path
                .clone()
                .expect("audio temp file path missing"),
            config.output_bucket.clone(),
        ))
    } else {
        None
    };

    let keyframes_handle = if plan.should_run_keyframes {
        Some(do_keyframes_extraction_task(
            &aws_config,
            keys.keyframes,
            input_video_file_path.clone(),
            config.output_bucket.clone(),
        ))
    } else {
        None
    };

    let metadata_handle = if plan.should_run_metadata {
        Some(do_metadata_task(input_video_file_path.clone()))
    } else {
        None
    };

    let silence_handle = if plan.should_run_silence {
        Some(do_silence_detection_task(
            input_video_file_path.clone(),
            speech_track_number,
            config.noise_tolerance,
            config.silence_duration,
        ))
    } else {
        None
    };

    // Establish source metadata independently before generating the preview.
    // An HLS rerun always refreshes this probe, even when metadata is current.
    let metadata_result = match metadata_handle {
        Some(handle) => Some(handle.await.expect("failed to get metadata")),
        None => None,
    };

    let transcode_handle = if plan.should_run_transcode_hls {
        let source_video_frame_count = metadata_result
            .as_ref()
            .expect("HLS requires counted source metadata")
            .video_frame_count;
        Some(do_transcode_task(
            &aws_config,
            keys.transcode,
            input_video_file_path.clone(),
            config.output_bucket.clone(),
            source_video_frame_count,
        ))
    } else {
        None
    };

    let peaks_handle = if plan.should_run_peaks {
        Some(do_audio_peaks_task(
            &aws_config,
            keys.peaks,
            audio_temp_file_path
                .clone()
                .expect("audio temp file path missing"),
            config.output_bucket.clone(),
        ))
    } else {
        None
    };

    let audio_result = match audio_handle {
        Some(handle) => Some(handle.await.expect("failed to upload audio")),
        None => None,
    };
    let keyframes_result = match keyframes_handle {
        Some(handle) => {
            Some(handle.await.expect("failed to extract keyframes"))
        }
        None => None,
    };
    let silence_result = match silence_handle {
        Some(handle) => Some(handle.await.expect("failed to extract silence")),
        None => None,
    };
    let transcode_result = match transcode_handle {
        Some(handle) => Some(handle.await.expect("failed to transcode")),
        None => None,
    };
    let peaks_result = match peaks_handle {
        Some(handle) => {
            Some(handle.await.expect("failed to compute audio peaks"))
        }
        None => None,
    };

    let results = VideoIngestionResults {
        metadata: metadata_result
            .map(versioned(&current_versions[STEP_METADATA])),
        audio: audio_result
            .map(versioned(&current_versions[STEP_AUDIO_UPLOAD])),
        keyframes: keyframes_result
            .map(versioned(&current_versions[STEP_KEYFRAMES])),
        silence: silence_result
            .map(versioned(&current_versions[STEP_SILENCE])),
        transcode: transcode_result
            .map(versioned(&current_versions[STEP_TRANSCODE_HLS])),
        peaks: peaks_result.map(versioned(&current_versions[STEP_PEAKS])),
    };
    state
        .save_video_ingestion_results(recording_id, results)
        .await
        .expect("failed to persist video ingestion results");
}

fn versioned<T>(version: &str) -> impl FnOnce(T) -> Versioned<T> + '_ {
    move |value| Versioned {
        version: version.to_owned(),
        value,
    }
}

#[tracing::instrument]
async fn save_s3_object_to_file(
    mut object: GetObjectOutput,
    path: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    tracing::info!("Saving object to file: {}", path);

    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .await
        .expect("failed to open temp file");

    while let Some(bytes) = object.body.try_next().await? {
        file.write_all(&bytes)
            .await
            .expect("failed to write to temp file");
    }

    file.flush().await.expect("failed to flush temp file");

    tracing::info!("Saved object to file: {}", path);

    Ok(())
}

#[tracing::instrument]
async fn save_stdio_to_file(
    mut stdio: tokio::process::ChildStdout,
    path: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .await
        .expect("failed to open temp file");

    let mut buffer = [0; 1024];
    loop {
        let n = stdio.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        file.write_all(&buffer[..n]).await?;
    }

    Ok(())
}

#[tracing::instrument]
async fn download_s3_object_to_tempfile(
    aws_config: &SdkConfig,
    input_bucket: &str,
    input_key: &str,
) -> String {
    let s3_client = aws_sdk_s3::Client::new(aws_config);

    let temp_file_path = std::env::temp_dir()
        .join("videofile")
        .to_str()
        .unwrap()
        .to_string();

    {
        // Get the object from the bucket
        let object = s3_client
            .get_object()
            .bucket(input_bucket)
            .key(input_key)
            .send()
            .await
            .expect("failed to get object");

        // Write the object to a temp file

        save_s3_object_to_file(object, &temp_file_path)
            .await
            .expect("failed to save object to file");
    }

    temp_file_path
}

#[derive(Debug, Clone)]
struct IngestionVersionPlan {
    should_run_audio_upload: bool,
    should_run_keyframes: bool,
    should_run_metadata: bool,
    should_run_silence: bool,
    should_run_transcode_hls: bool,
    should_run_peaks: bool,
}

fn current_step_versions() -> HashMap<String, String> {
    vec![
        (
            STEP_AUDIO_UPLOAD.to_string(),
            STEP_VERSION_AUDIO_UPLOAD.to_string(),
        ),
        (
            STEP_KEYFRAMES.to_string(),
            STEP_VERSION_KEYFRAMES.to_string(),
        ),
        (STEP_METADATA.to_string(), STEP_VERSION_METADATA.to_string()),
        (STEP_SILENCE.to_string(), STEP_VERSION_SILENCE.to_string()),
        (
            STEP_TRANSCODE_HLS.to_string(),
            STEP_VERSION_TRANSCODE_HLS.to_string(),
        ),
        (STEP_PEAKS.to_string(), STEP_VERSION_PEAKS.to_string()),
    ]
    .into_iter()
    .collect()
}

// Preserve existing GT versions for archive-key IDs and audio index 1.
// Changing a source or destination must not reuse stale objects. Only
// speech-derived steps depend on the chosen track.
fn recording_versions(
    id: &str,
    input: &str,
    output: &str,
    track: u32,
    layout: OutputLayout,
) -> HashMap<String, String> {
    use sha2::{Digest, Sha256};
    let mut versions = current_step_versions();
    for (step, version) in &mut versions {
        let uses_output = matches!(
            step.as_str(),
            STEP_AUDIO_UPLOAD
                | STEP_KEYFRAMES
                | STEP_TRANSCODE_HLS
                | STEP_PEAKS
        );
        // Keep the original fingerprint byte-for-byte for existing hosts.
        if uses_output && layout == OutputLayout::RecordingFirst {
            version.push_str("-recording-first");
        }
        let uses_track = matches!(
            step.as_str(),
            STEP_AUDIO_UPLOAD | STEP_SILENCE | STEP_PEAKS
        );
        let destination = if uses_output { output } else { id };
        let index = if uses_track { track } else { 1 };
        if input != id || destination != id || index != 1 {
            let settings = serde_json::to_vec(&(input, destination, index))
                .expect("serialize processing settings");
            let digest = hex::encode(Sha256::digest(settings));
            *version = format!("{version}-{digest}");
        }
    }
    versions
}

fn build_ingestion_version_plan(
    stored_versions: &HashMap<String, String>,
    current_versions: &HashMap<String, String>,
) -> IngestionVersionPlan {
    let should_run_step = |step: &str| -> bool {
        match (stored_versions.get(step), current_versions.get(step)) {
            (Some(stored), Some(current)) => stored != current,
            _ => true,
        }
    };

    let should_run_transcode_hls = should_run_step(STEP_TRANSCODE_HLS);
    IngestionVersionPlan {
        should_run_audio_upload: should_run_step(STEP_AUDIO_UPLOAD),
        should_run_keyframes: should_run_step(STEP_KEYFRAMES),
        // Compare every new preview with a freshly measured source count.
        should_run_metadata: should_run_step(STEP_METADATA)
            || should_run_transcode_hls,
        should_run_silence: should_run_step(STEP_SILENCE),
        should_run_transcode_hls,
        should_run_peaks: should_run_step(STEP_PEAKS),
    }
}

/// Upload the already-extracted WAV file to S3 and return the S3 key.
fn upload_audio_to_s3(
    aws_config: &SdkConfig,
    output_key: String,
    audio_temp_file_path: String,
    output_bucket: String,
) -> tokio::task::JoinHandle<String> {
    let s3_client = aws_sdk_s3::Client::new(aws_config);

    tokio::spawn(async move {
        s3_client
            .put_object()
            .bucket(output_bucket)
            .key(output_key.as_str())
            .body(ByteStream::from_path(audio_temp_file_path).await.unwrap())
            .send()
            .await
            .expect("failed to upload audio");

        output_key
    })
}

fn do_metadata_task(
    temp_file_path: String,
) -> tokio::task::JoinHandle<SourceMetadata> {
    tokio::spawn(async move {
        let probe = ffprobe::probe_with_frame_count(&temp_file_path)
            .await
            .expect("failed to get counted source metadata");
        source_metadata(&probe)
    })
}

fn source_metadata(probe: &ffprobe::FFProbeOutput) -> SourceMetadata {
    let video_frame_count = probe
        .video_frame_count()
        .expect("missing validated source video frame count");
    SourceMetadata {
        probe: serde_json::json!(probe),
        video_frame_count,
    }
}

fn do_keyframes_extraction_task(
    aws_config: &SdkConfig,
    keyframes_prefix: String,
    temp_file_path: String,
    output_bucket: String,
) -> tokio::task::JoinHandle<Vec<String>> {
    let s3_client = aws_sdk_s3::Client::new(aws_config);
    tokio::spawn(async move {
        // Create a temporary directory to store the keyframes.
        let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
        // Extract keyframes from the video file
        let keyframe_fns =
            keyframes_extraction::extract(&temp_dir, &temp_file_path, 200, -1)
                .await
                .expect("failed to extract keyframes");

        let mut keyframe_keys = Vec::new();

        // Upload the keyframes to an S3 bucket
        for keyframe_fn in keyframe_fns {
            let keyframe_path = std::path::Path::new(&keyframe_fn);
            let keyframe_basename = keyframe_path
                .file_name()
                .expect("failed to get keyframe filename")
                .to_str()
                .expect("failed to convert keyframe filename to string")
                .to_string();

            let keyframe_key =
                format!("{keyframes_prefix}/{keyframe_basename}");

            tracing::info!(
                "Uploading keyframe: {} to {}",
                keyframe_fn,
                keyframe_key
            );

            s3_client
                .put_object()
                .bucket(&output_bucket)
                .key(&keyframe_key)
                .body(ByteStream::from_path(keyframe_fn).await.unwrap())
                .send()
                .await
                .expect("failed to upload keyframe");

            keyframe_keys.push(keyframe_key.clone());
        }

        // Return the S3 keys of the keyframes
        keyframe_keys
    })
}

fn do_silence_detection_task(
    temp_file_path: String,
    track_number: u32,
    noise: f64,
    duration: f64,
) -> tokio::task::JoinHandle<Vec<DetectedSilence>> {
    tokio::spawn(async move {
        // Detect silence in the audio file
        let segments = gt_ffmpeg::silence_detection::extract(
            &temp_file_path,
            track_number,
            noise,
            duration,
        )
        .await
        .expect("failed to extract silence");

        for segment in &segments {
            tracing::trace!(
                "Silence detected from {:?} to {:?}",
                segment.start,
                segment.end
            );
        }

        segments
            .into_iter()
            .map(|s| DetectedSilence {
                start: s.start,
                end: s.end,
            })
            .collect()
    })
}

fn do_transcode_task(
    aws_config: &SdkConfig,
    output_prefix: String,
    input_video_file_path: String,
    output_bucket: String,
    source_video_frame_count: u64,
) -> tokio::task::JoinHandle<HlsUpload> {
    let s3_client = aws_sdk_s3::Client::new(aws_config);

    tokio::spawn(async move {
        // Create a temporary directory to store the transcode segments.
        let transcode_temp_dir =
            tempfile::tempdir().expect("failed to create temp dir");

        // No stream offset: this playlist's timeline belongs to the recording.
        let transcode = gt_ffmpeg::transcode::hls(
            transcode_temp_dir.path().to_str().unwrap(),
            &input_video_file_path,
            None,
        )
        .await
        .expect("failed to transcode");

        // The source probe is authoritative. A preview with a different count
        // must fail before any of its output is uploaded or referenced.
        transcode
            .validate_video_frame_count(source_video_frame_count)
            .expect("HLS must preserve the source video frame count");

        // A new step version publishes at new URLs so cached segments cannot
        // be mixed with the output of an earlier transcode version.
        let mut transcode_keys = Vec::new();

        // Upload every segment before publishing a playlist that references it.
        for transcode_file in transcode.segments {
            let transcode_path = std::path::Path::new(&transcode_file.path);
            let transcode_basename = transcode_path
                .file_name()
                .expect("failed to get transcode filename")
                .to_str()
                .expect("failed to convert transcode filename to string")
                .to_string();

            let transcode_key =
                format!("{output_prefix}/{transcode_basename}");

            tracing::info!(
                "Uploading transcode: {} to {}",
                transcode_file.path,
                transcode_key
            );

            s3_client
                .put_object()
                .bucket(&output_bucket)
                .key(&transcode_key)
                .body(
                    ByteStream::from_path(transcode_file.path).await.unwrap(),
                )
                .metadata("duration", transcode_file.duration.to_string())
                .content_type("video/MP2T")
                .send()
                .await
                .expect("failed to upload transcode");

            transcode_keys.push(HlsSegment {
                path: transcode_key,
                duration: transcode_file.duration,
            });
        }

        let playlist_key = format!("{output_prefix}/index.m3u8");
        s3_client
            .put_object()
            .bucket(&output_bucket)
            .key(&playlist_key)
            .body(
                ByteStream::from_path(transcode.playlist_path)
                    .await
                    .expect("failed to read HLS playlist"),
            )
            .content_type("application/vnd.apple.mpegurl")
            .send()
            .await
            .expect("failed to upload HLS playlist");

        // The caller records these preview references and the independently
        // measured source metadata after every requested step succeeds.
        HlsUpload {
            playlist_key,
            segments: transcode_keys,
        }
    })
}

/// Compute per-second peak amplitudes from the WAV file, serialize to JSON,
/// upload to S3, and return the S3 key.
fn do_audio_peaks_task(
    aws_config: &SdkConfig,
    output_key: String,
    audio_temp_file_path: String,
    output_bucket: String,
) -> tokio::task::JoinHandle<String> {
    let s3_client = aws_sdk_s3::Client::new(aws_config);

    tokio::spawn(async move {
        let audio_peaks =
            gt_ffmpeg::audio_peaks::extract(&audio_temp_file_path)
                .await
                .expect("failed to compute audio peaks");

        let json = serde_json::json!({
            "peaks": audio_peaks.peaks,
            "duration": audio_peaks.duration,
        });

        let json_bytes =
            serde_json::to_vec(&json).expect("failed to serialize peaks");

        tracing::info!("Uploading audio peaks to {}", output_key);

        s3_client
            .put_object()
            .bucket(output_bucket)
            .key(&output_key)
            .body(ByteStream::from(json_bytes))
            .content_type("application/json")
            .send()
            .await
            .expect("failed to upload audio peaks");

        output_key
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(layout: Option<&str>) -> Config {
        let mut values = serde_json::json!({
            "input_bucket": "in", "output_bucket": "out",
            "audio_prefix": "audio", "peaks_prefix": "peaks",
            "keyframes_prefix": "keyframes", "transcode_prefix": "transcode",
            "ingestion_state_function_arn": "state",
            "noise_tolerance": 0.004, "silence_duration": 30.0,
        });
        if let Some(layout) = layout {
            values["output_layout"] = layout.into();
        }
        Figment::from(figment::providers::Serialized::defaults(values))
            .extract()
            .unwrap()
    }

    #[test]
    fn default_layout_preserves_archive_keys() {
        let keys = config(None).output_keys("archive/a.mkv", "v1");
        assert_eq!(keys.audio, "audio/archive/a.mkv");
        assert_eq!(keys.peaks, "peaks/archive/a.mkv.json");
        assert_eq!(keys.keyframes, "keyframes/archive/a.mkv");
        assert_eq!(keys.transcode, "transcode/archive/a.mkv/v1");
    }

    #[test]
    fn recording_layout_groups_every_artifact_under_the_host_key() {
        let keys = config(Some("recording-first")).output_keys("a/b/r1", "v2");
        assert_eq!(keys.audio, "a/b/r1/audio");
        assert_eq!(keys.peaks, "a/b/r1/peaks.json");
        assert_eq!(keys.keyframes, "a/b/r1/keyframes");
        assert_eq!(keys.transcode, "a/b/r1/transcode/v2");
    }

    #[test]
    fn switching_layout_invalidates_only_artifact_versions() {
        for output in ["id", "nested/r"] {
            let versions =
                |layout| recording_versions("id", "id", output, 1, layout);
            let old = versions(OutputLayout::MediaFirst);
            let new = versions(OutputLayout::RecordingFirst);
            for step in [
                STEP_AUDIO_UPLOAD,
                STEP_KEYFRAMES,
                STEP_TRANSCODE_HLS,
                STEP_PEAKS,
            ] {
                assert_ne!(old[step], new[step]);
            }
            assert_eq!(old[STEP_SILENCE], new[STEP_SILENCE]);
            assert_eq!(old[STEP_METADATA], new[STEP_METADATA]);
        }
    }

    #[test]
    fn legacy_gt_versions_remain_current_and_track_changes_only_refresh_speech()
     {
        let gt =
            recording_versions("r", "r", "r", 1, OutputLayout::MediaFirst);
        assert_eq!(gt, current_step_versions());
        let changed =
            recording_versions("r", "r", "r", 0, OutputLayout::MediaFirst);
        let plan = build_ingestion_version_plan(&gt, &changed);
        assert!(
            plan.should_run_audio_upload
                && plan.should_run_silence
                && plan.should_run_peaks
        );
        assert!(
            !plan.should_run_keyframes
                && !plan.should_run_metadata
                && !plan.should_run_transcode_hls
        );
    }

    #[test]
    fn changing_output_refreshes_artifacts_and_changing_source_refreshes_everything()
     {
        let original = recording_versions(
            "id",
            "input",
            "out",
            2,
            OutputLayout::MediaFirst,
        );
        let moved = recording_versions(
            "id",
            "input",
            "elsewhere",
            2,
            OutputLayout::MediaFirst,
        );
        assert_eq!(original[STEP_METADATA], moved[STEP_METADATA]);
        assert_eq!(original[STEP_SILENCE], moved[STEP_SILENCE]);
        for step in [
            STEP_AUDIO_UPLOAD,
            STEP_KEYFRAMES,
            STEP_TRANSCODE_HLS,
            STEP_PEAKS,
        ] {
            assert_ne!(original[step], moved[step]);
        }
        let replaced = recording_versions(
            "id",
            "new",
            "out",
            2,
            OutputLayout::MediaFirst,
        );
        for (step, version) in original {
            assert_ne!(version, replaced[&step]);
        }
    }

    #[test]
    fn source_metadata_publishes_exact_count_without_hls() {
        let probe: ffprobe::FFProbeOutput =
            serde_json::from_value(serde_json::json!({
                "streams": [{
                    "index": 0,
                    "codec_type": "video",
                    "nb_read_frames": "9007199254740991",
                }],
                "format": {
                    "filename": "recording.mkv",
                    "nb_streams": 1,
                    "nb_programs": 0,
                    "format_name": "matroska,webm",
                    "format_long_name": "Matroska / WebM",
                    "start_time": "0.000000",
                    "probe_score": 100,
                    "tags": {},
                },
            }))
            .unwrap();
        let result = versioned(STEP_VERSION_METADATA)(source_metadata(&probe));
        assert_eq!(result.version, current_step_versions()[STEP_METADATA]);
        assert_eq!(result.value.video_frame_count, 9_007_199_254_740_991);
        assert_eq!(
            result.value.probe["streams"][0]["nb_read_frames"],
            9_007_199_254_740_991_u64
        );
    }

    #[test]
    fn missing_peaks_only_refreshes_peaks() {
        let current = current_step_versions();
        let mut stored = current.clone();
        stored.remove(STEP_PEAKS);
        let plan = build_ingestion_version_plan(&stored, &current);
        assert!(plan.should_run_peaks);
        assert!(!plan.should_run_audio_upload);
        assert!(!plan.should_run_metadata);
        assert!(!plan.should_run_keyframes);
        assert!(!plan.should_run_silence);
        assert!(!plan.should_run_transcode_hls);
    }

    #[test]
    fn hls_reprocessing_refreshes_source_count_and_keeps_other_steps() {
        let current = current_step_versions();
        for previous_version in ["v1.1.0", "v1.2.0"] {
            let mut stored = current.clone();
            stored.insert(
                STEP_TRANSCODE_HLS.to_string(),
                previous_version.to_string(),
            );

            let plan = build_ingestion_version_plan(&stored, &current);

            assert!(plan.should_run_transcode_hls);
            assert!(!plan.should_run_audio_upload);
            assert!(!plan.should_run_keyframes);
            assert!(plan.should_run_metadata);
            assert!(!plan.should_run_silence);
            assert!(!plan.should_run_peaks);
        }
    }

    #[test]
    fn older_metadata_can_be_recounted_without_regenerating_current_hls() {
        let current = current_step_versions();
        let mut stored = current.clone();
        stored.insert(STEP_METADATA.to_string(), "v1.0.0".to_string());

        let plan = build_ingestion_version_plan(&stored, &current);

        assert!(plan.should_run_metadata);
        assert!(!plan.should_run_transcode_hls);
        assert!(!plan.should_run_audio_upload);
        assert!(!plan.should_run_keyframes);
        assert!(!plan.should_run_silence);
        assert!(!plan.should_run_peaks);
    }

    #[test]
    fn previous_recording_metadata_and_hls_versions_both_reprocess() {
        let current = current_step_versions();
        let mut stored = current.clone();
        stored.insert(STEP_METADATA.to_string(), "v1.0.0".to_string());
        stored.insert(STEP_TRANSCODE_HLS.to_string(), "v1.2.0".to_string());

        let plan = build_ingestion_version_plan(&stored, &current);

        assert!(plan.should_run_metadata);
        assert!(plan.should_run_transcode_hls);
        assert!(!plan.should_run_audio_upload);
        assert!(!plan.should_run_keyframes);
        assert!(!plan.should_run_silence);
        assert!(!plan.should_run_peaks);
    }

    #[test]
    fn completed_hls_version_does_not_reprocess_the_recording() {
        let versions = current_step_versions();
        let plan = build_ingestion_version_plan(&versions, &versions);

        assert!(!plan.should_run_transcode_hls);
        assert!(!plan.should_run_audio_upload);
        assert!(!plan.should_run_keyframes);
        assert!(!plan.should_run_metadata);
        assert!(!plan.should_run_silence);
        assert!(!plan.should_run_peaks);
    }
}
