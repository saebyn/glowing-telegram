use serde::{Deserialize, Serialize};
use std::{path::Path, process::Stdio};
use tokio::{io::AsyncReadExt, process::Command};

type Result<T> =
    std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

// Recording metadata is consumed as a JavaScript number as well as a Rust
// integer. Counts must remain exact in both representations.
pub(crate) const MAX_VIDEO_FRAME_COUNT: u64 = 9_007_199_254_740_991;

// Uploaded assets must be self-contained local files. In particular, never
// interpret an uploaded playlist as instructions to open other resources.
pub(crate) const ASSET_INPUT_OPTIONS: &[&str] = &[
    "-protocol_whitelist",
    "file",
    "-format_whitelist",
    "matroska,webm,mov,mp4,m4a,3gp,3g2,mj2",
];

/*
Sample ffprobe output
{
    "streams": [
        {
            "index": 0,
            "codec_name": "h264",
            "codec_long_name": "H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10",
            "profile": "High",
            "codec_type": "video",
            "codec_tag_string": "[0][0][0][0]",
            "codec_tag": "0x0000",
            "width": 2560,
            "height": 1440,
            "coded_width": 2560,
            "coded_height": 1440,
            "closed_captions": 0,
            "film_grain": 0,
            "has_b_frames": 1,
            "sample_aspect_ratio": "1:1",
            "display_aspect_ratio": "16:9",
            "pix_fmt": "yuv420p",
            "level": 51,
            "color_range": "tv",
            "color_space": "bt709",
            "color_transfer": "bt709",
            "color_primaries": "bt709",
            "chroma_location": "left",
            "field_order": "progressive",
            "refs": 1,
            "is_avc": "true",
            "nal_length_size": "4",
            "r_frame_rate": "60/1",
            "avg_frame_rate": "60/1",
            "time_base": "1/1000",
            "start_pts": 0,
            "start_time": "0.000000",
            "bits_per_raw_sample": "8",
            "extradata_size": 60,
            "disposition": {
                "default": 0,
                "dub": 0,
                "original": 0,
                "comment": 0,
                "lyrics": 0,
                "karaoke": 0,
                "forced": 0,
                "hearing_impaired": 0,
                "visual_impaired": 0,
                "clean_effects": 0,
                "attached_pic": 0,
                "timed_thumbnails": 0,
                "captions": 0,
                "descriptions": 0,
                "metadata": 0,
                "dependent": 0,
                "still_image": 0
            },
            "tags": {
                "DURATION": "00:20:04.167000000"
            }
        },
        {
            "index": 1,
            "codec_name": "aac",
            "codec_long_name": "AAC (Advanced Audio Coding)",
            "profile": "LC",
            "codec_type": "audio",
            "codec_tag_string": "[0][0][0][0]",
            "codec_tag": "0x0000",
            "sample_fmt": "fltp",
            "sample_rate": "48000",
            "channels": 2,
            "channel_layout": "stereo",
            "bits_per_sample": 0,
            "initial_padding": 0,
            "r_frame_rate": "0/0",
            "avg_frame_rate": "0/0",
            "time_base": "1/1000",
            "start_pts": 0,
            "start_time": "0.000000",
            "extradata_size": 5,
            "disposition": {
                "default": 0,
                "dub": 0,
                "original": 0,
                "comment": 0,
                "lyrics": 0,
                "karaoke": 0,
                "forced": 0,
                "hearing_impaired": 0,
                "visual_impaired": 0,
                "clean_effects": 0,
                "attached_pic": 0,
                "timed_thumbnails": 0,
                "captions": 0,
                "descriptions": 0,
                "metadata": 0,
                "dependent": 0,
                "still_image": 0
            },
            "tags": {
                "title": "track 1",
                "DURATION": "00:20:04.181000000"
            }
        },
        {
            "index": 2,
            "codec_name": "aac",
            "codec_long_name": "AAC (Advanced Audio Coding)",
            "profile": "LC",
            "codec_type": "audio",
            "codec_tag_string": "[0][0][0][0]",
            "codec_tag": "0x0000",
            "sample_fmt": "fltp",
            "sample_rate": "48000",
            "channels": 2,
            "channel_layout": "stereo",
            "bits_per_sample": 0,
            "initial_padding": 0,
            "r_frame_rate": "0/0",
            "avg_frame_rate": "0/0",
            "time_base": "1/1000",
            "start_pts": 0,
            "start_time": "0.000000",
            "extradata_size": 5,
            "disposition": {
                "default": 0,
                "dub": 0,
                "original": 0,
                "comment": 0,
                "lyrics": 0,
                "karaoke": 0,
                "forced": 0,
                "hearing_impaired": 0,
                "visual_impaired": 0,
                "clean_effects": 0,
                "attached_pic": 0,
                "timed_thumbnails": 0,
                "captions": 0,
                "descriptions": 0,
                "metadata": 0,
                "dependent": 0,
                "still_image": 0
            },
            "tags": {
                "title": "track 2",
                "DURATION": "00:20:04.181000000"
            }
        },
        {
            "index": 3,
            "codec_name": "aac",
            "codec_long_name": "AAC (Advanced Audio Coding)",
            "profile": "LC",
            "codec_type": "audio",
            "codec_tag_string": "[0][0][0][0]",
            "codec_tag": "0x0000",
            "sample_fmt": "fltp",
            "sample_rate": "48000",
            "channels": 2,
            "channel_layout": "stereo",
            "bits_per_sample": 0,
            "initial_padding": 0,
            "r_frame_rate": "0/0",
            "avg_frame_rate": "0/0",
            "time_base": "1/1000",
            "start_pts": 0,
            "start_time": "0.000000",
            "extradata_size": 5,
            "disposition": {
                "default": 0,
                "dub": 0,
                "original": 0,
                "comment": 0,
                "lyrics": 0,
                "karaoke": 0,
                "forced": 0,
                "hearing_impaired": 0,
                "visual_impaired": 0,
                "clean_effects": 0,
                "attached_pic": 0,
                "timed_thumbnails": 0,
                "captions": 0,
                "descriptions": 0,
                "metadata": 0,
                "dependent": 0,
                "still_image": 0
            },
            "tags": {
                "title": "track 3",
                "DURATION": "00:20:04.181000000"
            }
        },
        {
            "index": 4,
            "codec_name": "aac",
            "codec_long_name": "AAC (Advanced Audio Coding)",
            "profile": "LC",
            "codec_type": "audio",
            "codec_tag_string": "[0][0][0][0]",
            "codec_tag": "0x0000",
            "sample_fmt": "fltp",
            "sample_rate": "48000",
            "channels": 2,
            "channel_layout": "stereo",
            "bits_per_sample": 0,
            "initial_padding": 0,
            "r_frame_rate": "0/0",
            "avg_frame_rate": "0/0",
            "time_base": "1/1000",
            "start_pts": 0,
            "start_time": "0.000000",
            "extradata_size": 5,
            "disposition": {
                "default": 0,
                "dub": 0,
                "original": 0,
                "comment": 0,
                "lyrics": 0,
                "karaoke": 0,
                "forced": 0,
                "hearing_impaired": 0,
                "visual_impaired": 0,
                "clean_effects": 0,
                "attached_pic": 0,
                "timed_thumbnails": 0,
                "captions": 0,
                "descriptions": 0,
                "metadata": 0,
                "dependent": 0,
                "still_image": 0
            },
            "tags": {
                "title": "track 4",
                "DURATION": "00:20:04.181000000"
            }
        }
    ],
    "format": {
        "filename": ".\\2023-11-28 07-52-00.mkv",
        "nb_streams": 5,
        "nb_programs": 0,
        "format_name": "matroska,webm",
        "format_long_name": "Matroska / WebM",
        "start_time": "0.000000",
        "duration": "1204.181000",
        "size": "6090918208",
        "bit_rate": "40465134",
        "probe_score": 100,
        "tags": {
            "ENCODER": "Lavf60.3.100"
        }
    }
}
*/

fn str_to_u32<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s: String = serde::Deserialize::deserialize(deserializer)?;
    match s.parse::<u32>() {
        Ok(u) => Ok(Some(u)),
        Err(_) => Ok(None),
    }
}

fn str_to_u64<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s: String = serde::Deserialize::deserialize(deserializer)?;
    match s.parse::<u64>() {
        Ok(u) => Ok(Some(u)),
        Err(_) => Ok(None),
    }
}

fn str_to_f32<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<f32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s: String = serde::Deserialize::deserialize(deserializer)?;
    match s.parse::<f32>() {
        Ok(u) => Ok(Some(u)),
        Err(_) => Ok(None),
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[allow(dead_code)]
pub struct FFProbeStream {
    pub index: u32,
    pub codec_name: Option<String>,
    pub codec_long_name: Option<String>,
    pub profile: Option<String>,
    pub codec_type: String,
    pub codec_tag_string: Option<String>,
    pub codec_tag: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub coded_width: Option<u32>,
    pub coded_height: Option<u32>,
    pub closed_captions: Option<u32>,
    pub film_grain: Option<u32>,
    pub has_b_frames: Option<u32>,
    pub sample_aspect_ratio: Option<String>,
    pub display_aspect_ratio: Option<String>,
    pub pix_fmt: Option<String>,
    // ProRes and VP9 can report FF_LEVEL_UNKNOWN (-99).
    pub level: Option<i32>,
    pub color_range: Option<String>,
    pub color_space: Option<String>,
    pub color_transfer: Option<String>,
    pub color_primaries: Option<String>,
    pub chroma_location: Option<String>,
    pub field_order: Option<String>,
    pub refs: Option<u32>,
    pub is_avc: Option<String>,
    pub nal_length_size: Option<String>,
    pub r_frame_rate: Option<String>,
    pub avg_frame_rate: Option<String>,
    pub time_base: Option<String>,
    // Opus pre-roll commonly starts at a negative timestamp.
    pub start_pts: Option<i64>,
    pub start_time: Option<String>,
    pub bits_per_raw_sample: Option<String>,

    /// Frames actually decoded by `ffprobe -count_frames`, when requested.
    #[serde(default, deserialize_with = "str_to_u64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nb_read_frames: Option<u64>,

    #[serde(default)]
    #[serde(deserialize_with = "str_to_u32")]
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    pub channel_layout: Option<String>,
    pub extradata_size: Option<u32>,
    pub disposition: Option<FFProbeDisposition>,
    pub tags: Option<FFProbeTags>,
}

#[derive(Debug, Deserialize, Serialize)]
#[allow(dead_code)]
pub struct FFProbeDisposition {
    pub default: u32,
    pub dub: u32,
    pub original: u32,
    pub comment: u32,
    pub lyrics: u32,
    pub karaoke: u32,
    pub forced: u32,
    pub hearing_impaired: u32,
    pub visual_impaired: u32,
    pub clean_effects: u32,
    pub attached_pic: u32,
    pub timed_thumbnails: u32,
    pub captions: u32,
    pub descriptions: u32,
    pub metadata: u32,
    pub dependent: u32,
    pub still_image: u32,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[allow(dead_code)]
pub struct FFProbeTags {
    #[serde(rename = "DURATION")]
    pub duration: Option<String>,
    #[serde(alias = "ALPHA_MODE", skip_serializing_if = "Option::is_none")]
    pub alpha_mode: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[allow(dead_code)]
pub struct FFProbeFormat {
    pub filename: String,
    pub nb_streams: u32,
    pub nb_programs: u32,
    pub format_name: String,
    pub format_long_name: String,
    pub start_time: String,
    #[serde(default)]
    #[serde(deserialize_with = "str_to_f32")]
    pub duration: Option<f32>,
    #[serde(default)]
    #[serde(deserialize_with = "str_to_u64")]
    pub size: Option<u64>,
    #[serde(default)]
    #[serde(deserialize_with = "str_to_u32")]
    pub bit_rate: Option<u32>,
    pub probe_score: u32,
    #[serde(default)]
    pub tags: FFProbeTags,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct FFProbeOutput {
    pub streams: Vec<FFProbeStream>,
    pub format: FFProbeFormat,
}

impl FFProbeOutput {
    /// Exact source frame count for the same video track selected by `0:v:0`.
    /// Requires a successful full probe with frame counting enabled.
    ///
    /// # Errors
    /// Rejects a missing, zero, or unsafe decoded video frame count.
    pub fn video_frame_count(&self) -> Result<u64> {
        let count = self
            .streams
            .iter()
            .find(|stream| stream.codec_type == "video")
            .and_then(|stream| stream.nb_read_frames)
            .ok_or("missing decoded source video frame count")?;
        if count == 0 || count > MAX_VIDEO_FRAME_COUNT {
            return Err("source video frame count must be a positive safe JSON integer".into());
        }
        Ok(count)
    }
}

/// Probe a media file using ffprobe
///
/// # Arguments
/// path - Path to the media file
///
/// # Returns
/// `FFProbeOutput` - Parsed ffprobe output
///
/// # Errors
/// `Box<dyn std::error::Error + Send + Sync>` - If ffprobe fails to execute or the output is not parsable
pub async fn probe(path: &str) -> Result<FFProbeOutput> {
    run_probe(Path::new(path), false, &[]).await
}

/// Read source metadata and count decoded frames through the complete input.
/// Retains every stream's metadata, including audio; the source recording's
/// video count is available through `FFProbeOutput::video_frame_count`.
///
/// # Errors
/// Rejects process or decoding errors and missing or invalid video counts.
pub async fn probe_with_frame_count(path: &str) -> Result<FFProbeOutput> {
    run_probe(Path::new(path), true, &[]).await
}

/// Probe a local MOV/MP4 or Matroska/WebM asset and count decoded frames.
///
/// # Errors
/// Rejects unsupported inputs, decoding errors and invalid video frame counts.
pub async fn probe_asset(path: &Path) -> Result<FFProbeOutput> {
    run_probe(path, true, ASSET_INPUT_OPTIONS).await
}

async fn run_probe(
    path: &Path,
    count_frames: bool,
    input_options: &[&str],
) -> Result<FFProbeOutput> {
    tracing::info!(path = %path.display(), count_frames, "Probing media");

    let mut command = Command::new("ffprobe");
    command
        .arg("-hide_banner")
        .arg("-v")
        .arg("error")
        .arg("-print_format")
        .arg("json")
        .arg("-show_format")
        .arg("-show_streams");
    if count_frames {
        // Read the whole input, retaining all stream metadata. `nb_frames`
        // may be absent or merely a container declaration; `nb_read_frames`
        // counts the frames actually decoded from the recording.
        command
            .arg("-err_detect")
            .arg("+explode")
            .arg("-count_frames");
    }
    let mut child = command
        .args(input_options)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let stdout = child.stdout.take().ok_or("missing ffprobe output pipe")?;
    let stderr = child.stderr.take().ok_or("missing ffprobe error pipe")?;

    // FFprobe can exit successfully after a read/decode error and report a
    // partial count. Reject error-level stderr immediately, draining stdout
    // concurrently so neither pipe blocks a long recording. The first error
    // is bounded, and dropping the child stops the failed probe.
    let (output, ()) = tokio::try_join!(
        read_probe_output(stdout),
        reject_probe_errors(stderr),
    )?;
    let status = child.wait().await?;
    if !status.success() {
        return Err(format!("Source probe failed with status {status}").into());
    }

    let metadata: FFProbeOutput = serde_json::from_slice(&output)?;
    if count_frames {
        metadata.video_frame_count()?;
    }
    Ok(metadata)
}

async fn read_probe_output(
    mut stdout: tokio::process::ChildStdout,
) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    stdout.read_to_end(&mut output).await?;
    Ok(output)
}

async fn reject_probe_errors(
    mut stderr: tokio::process::ChildStderr,
) -> Result<()> {
    let mut buffer = [0; 4096];
    let length = stderr.read(&mut buffer).await?;
    if length != 0 {
        return Err(format!(
            "Source probe reported an error: {}",
            String::from_utf8_lossy(&buffer[..length]).trim(),
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{FFProbeOutput, MAX_VIDEO_FRAME_COUNT};
    use serde_json::{Value, json};

    fn metadata_with_streams(streams: Value) -> FFProbeOutput {
        serde_json::from_value(json!({
            "streams": streams,
            "format": {
                "filename": "recording.mkv",
                "nb_streams": 3,
                "nb_programs": 0,
                "format_name": "matroska,webm",
                "format_long_name": "Matroska / WebM",
                "start_time": "0.000000",
                "duration": "100.000000",
                "probe_score": 100,
                "tags": {},
            },
        }))
        .expect("parse source metadata")
    }

    #[test]
    fn reads_webm_alpha_and_signed_codec_metadata() {
        let metadata = metadata_with_streams(json!([
            {"index": 0, "codec_type": "video", "level": -99, "tags": {"ALPHA_MODE": "1"}},
            {"index": 1, "codec_type": "audio", "start_pts": -7},
        ]));
        assert_eq!(metadata.streams[0].level, Some(-99));
        assert_eq!(metadata.streams[1].start_pts, Some(-7));
        assert_eq!(
            metadata.streams[0]
                .tags
                .as_ref()
                .unwrap()
                .alpha_mode
                .as_deref(),
            Some("1")
        );
    }

    #[test]
    fn counts_first_video_track_and_preserves_other_stream_metadata() {
        let metadata = metadata_with_streams(json!([
            {"index": 0, "codec_type": "audio", "channels": 2, "nb_read_frames": "9999"},
            {"index": 1, "codec_type": "video", "nb_frames": "6000", "nb_read_frames": "270"},
            {"index": 2, "codec_type": "audio", "channels": 2, "nb_read_frames": "9999"},
            {"index": 3, "codec_type": "video", "nb_read_frames": "300"},
        ]));

        assert_eq!(metadata.video_frame_count().unwrap(), 270);
        assert_eq!(metadata.streams.len(), 4);
        assert_eq!(metadata.streams[0].channels, Some(2));
        assert_eq!(metadata.streams[2].channels, Some(2));
        assert_eq!(metadata.format.duration, Some(100.0));
        assert_eq!(
            serde_json::to_value(metadata).unwrap()["streams"][1]["nb_read_frames"],
            json!(270),
        );
    }

    #[test]
    fn accepts_one_frame_and_the_largest_exact_json_integer() {
        for count in [1, MAX_VIDEO_FRAME_COUNT] {
            let metadata = metadata_with_streams(json!([
                {"index": 0, "codec_type": "video", "nb_read_frames": count.to_string()},
            ]));
            assert_eq!(metadata.video_frame_count().unwrap(), count);
        }
    }

    #[test]
    fn rejects_missing_decoded_source_video_count() {
        for streams in [
            json!([]),
            json!([{"index": 0, "codec_type": "audio", "nb_read_frames": "270"}]),
            json!([{"index": 0, "codec_type": "video", "nb_frames": "270"}]),
            json!([
                {"index": 0, "codec_type": "video"},
                {"index": 1, "codec_type": "video", "nb_read_frames": "270"},
            ]),
        ] {
            assert!(
                metadata_with_streams(streams).video_frame_count().is_err()
            );
        }
    }

    #[test]
    fn rejects_invalid_or_unsafe_decoded_source_counts() {
        for count in [
            "",
            "N/A",
            "0",
            "-1",
            "1.5",
            "NaN",
            "9007199254740992",
            "18446744073709551616",
        ] {
            let metadata = metadata_with_streams(json!([
                {"index": 0, "codec_type": "video", "nb_read_frames": count},
            ]));
            assert!(
                metadata.video_frame_count().is_err(),
                "accepted {count:?}"
            );
        }
    }
}
