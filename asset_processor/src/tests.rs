use super::*;
use serde_json::json;

fn job() -> Job {
    Job {
        input_key: "uploads/123/source.mov".into(),
        preview_key: "assets/456/preview.webm".into(),
        metadata_key: "assets/456/metadata.json".into(),
    }
}

#[test]
fn requires_resolved_parameters_and_distinct_objects() {
    let mut config = Config {
        input_bucket: "originals".into(),
        output_bucket: "media".into(),
    };
    let mut input = job();
    assert!(input.validate(&config).is_ok());
    input.metadata_key.clone_from(&input.preview_key);
    assert!(input.validate(&config).is_err());
    input.metadata_key = "Ref::metadataKey".into();
    assert!(input.validate(&config).is_err());
    input.metadata_key.clone_from(&input.input_key);
    assert!(input.validate(&config).is_ok()); // Separate buckets
    config.output_bucket.clone_from(&config.input_bucket);
    assert!(input.validate(&config).is_err());
    input.metadata_key = "metadata.json".into();
    input.preview_key.clone_from(&input.input_key);
    assert!(input.validate(&config).is_err());
}

fn probe(count: u64, audio: bool) -> FFProbeOutput {
    let mut streams = vec![json!({
        "index": 0, "codec_type": "video", "nb_read_frames": count.to_string(),
        "r_frame_rate": "60/1", "avg_frame_rate": "30000/1001"
    })];
    if audio {
        streams
            .push(json!({"index": 1, "codec_type": "audio", "channels": 2}));
    }
    serde_json::from_value(json!({
        "streams": streams,
        "format": {
            "filename": "/tmp/source", "nb_streams": streams.len(),
            "nb_programs": 0, "format_name": "mov", "format_long_name": "MOV",
            "start_time": "0.0", "probe_score": 100
        }
    }))
    .unwrap()
}

#[test]
fn reports_source_clock_count_and_audio_with_stable_object_keys() {
    let input = job();
    let result = metadata(&input, probe(30, true), &probe(30, true)).unwrap();
    let result = serde_json::to_value(result).unwrap();
    assert_eq!(result["schemaVersion"], 1);
    assert_eq!(result["inputKey"], input.input_key);
    assert_eq!(result["previewKey"], input.preview_key);
    assert_eq!(result["frameCount"], 30);
    assert_eq!(
        result["frameRate"],
        json!({"numerator": 30000, "denominator": 1001})
    );
    assert_eq!(result["hasAudio"], true);
    assert_eq!(result["ffprobeMetadata"]["streams"][1]["channels"], 2);
    assert_eq!(
        result["ffprobeMetadata"]["format"]["filename"],
        input.input_key
    );
}

#[test]
fn falls_back_to_nominal_rate_only_if_valid() {
    let input = job();
    let mut source = probe(30, false);
    source.streams[0].avg_frame_rate = Some("0/0".into());
    let result = metadata(&input, source, &probe(30, false)).unwrap();
    assert_eq!(
        result.frame_rate,
        FrameRate {
            numerator: 60,
            denominator: 1
        }
    );
    assert!(!result.has_audio);
    let mut source = result.ffprobe_metadata;
    source.streams[0].r_frame_rate = Some("0/1".into());
    assert!(metadata(&input, source, &probe(30, false)).is_err());
}

#[test]
fn rejects_mismatched_previews() {
    assert!(metadata(&job(), probe(30, false), &probe(29, false)).is_err());
    assert!(metadata(&job(), probe(30, true), &probe(30, false)).is_err());
    let mut source = probe(30, false);
    source.streams[0].pix_fmt = Some("yuva444p12le".into());
    assert!(metadata(&job(), source, &probe(30, false)).is_err());
}

// This smoke test runs the real local processing path without AWS credentials.
#[tokio::test]
#[ignore = "requires ffmpeg, ffprobe and libvpx"]
async fn transparent_half_second_mov_survives_webm_preview() -> Result<()> {
    use tokio::process::Command;
    let temp = tempfile::tempdir()?;
    let input = temp.path().join("source");
    let output = temp.path().join("preview.webm");
    let status = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=red@0.5:s=64x64:r=60:d=0.5,format=argb",
            "-c:v",
            "qtrle",
            "-f",
            "mov",
        ])
        .arg(&input)
        .status()
        .await?;
    assert!(status.success());
    let input_job = job();
    let result = process(&input_job, &input, &output).await?;
    assert_eq!(result.frame_count, 30);
    assert!(!result.has_audio);
    assert_eq!(
        result.frame_rate,
        FrameRate {
            numerator: 60,
            denominator: 1
        }
    );
    let alpha = Command::new("ffmpeg")
        .args(["-v", "error", "-c:v", "libvpx-vp9", "-i"])
        .arg(&output)
        .args([
            "-vf",
            "alphaextract",
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-",
        ])
        .output()
        .await?;
    assert!(alpha.status.success());
    assert_eq!(alpha.stdout.len(), 64 * 64);
    assert!(alpha.stdout.iter().all(|v| (120..=136).contains(v)));
    Ok(())
}

#[tokio::test]
#[ignore = "requires ffmpeg, ffprobe, libvpx and libopus"]
async fn preview_includes_opus_at_the_source_video_cadence() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let input = temp.path().join("source");
    let output = temp.path().join("preview.webm");
    let status = tokio::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=blue:s=64x64:r=30000/1001:d=0.5",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=0.5",
            "-c:v",
            "mpeg4",
            "-c:a",
            "aac",
            "-f",
            "mp4",
        ])
        .arg(&input)
        .status()
        .await?;
    assert!(status.success());
    let input_job = job();
    let result = process(&input_job, &input, &output).await?;
    assert!(result.has_audio);
    assert_eq!(result.frame_count, 15);
    assert_eq!(
        result.frame_rate,
        FrameRate {
            numerator: 30000,
            denominator: 1001
        }
    );
    let preview = probe_asset(&output).await?;
    assert_eq!(preview.streams[0].codec_name.as_deref(), Some("vp9"));
    assert_eq!(
        preview.streams[0].avg_frame_rate.as_deref(),
        Some("30000/1001")
    );
    assert_eq!(preview.streams[1].codec_name.as_deref(), Some("opus"));
    Ok(())
}
