use std::path::Path;

use tokio::process::Command;

async fn video_timestamps(path: &Path) -> Vec<f64> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_entries",
            "frame=best_effort_timestamp_time",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .await
        .expect("run ffprobe");
    assert!(
        output.status.success(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    let result: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("parse ffprobe output");
    result["frames"]
        .as_array()
        .expect("decoded video frames")
        .iter()
        .map(|frame| {
            frame["best_effort_timestamp_time"]
                .as_str()
                .expect("frame timestamp")
                .parse()
                .expect("numeric frame timestamp")
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires installed ffmpeg and ffprobe"]
async fn recording_hls_preserves_frames_with_a_nonzero_video_start() {
    let temp = tempfile::tempdir().expect("temporary media directory");
    let source_path = temp.path().join("recording.mkv");
    let hls_directory = temp.path().join("hls");

    // PCM avoids negative AAC priming timestamps in the source. The video
    // starts slightly after the audio; implicit CFR synchronization used to
    // duplicate its first frame and shift every subsequent preview frame.
    // The audio also outlasts the video, so container duration cannot supply
    // the video's frame count.
    let source = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=60:duration=4.5",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=1000:sample_rate=48000:duration=5",
            "-vf",
            "setpts=PTS+2",
            "-af",
            "asetpts=PTS+0.012/TB",
            "-fps_mode:v",
            "passthrough",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-c:a",
            "pcm_s16le",
            "-ac",
            "2",
        ])
        .arg(&source_path)
        .output()
        .await
        .expect("generate source recording");
    assert!(
        source.status.success(),
        "source generation failed: {}",
        String::from_utf8_lossy(&source.stderr),
    );

    let source_frames = video_timestamps(&source_path).await;
    assert_eq!(source_frames.len(), 270);
    assert!(source_frames[0] > 0.02, "fixture must start after zero");
    let source_metadata = gt_ffmpeg::ffprobe::probe_with_frame_count(
        source_path.to_str().unwrap(),
    )
    .await
    .expect("probe source recording");
    let source_count = source_metadata
        .video_frame_count()
        .expect("count source video frames before generating HLS");
    assert_eq!(source_count, 270);
    assert_eq!(
        source_count,
        u64::try_from(source_frames.len())
            .expect("decoded source frame count"),
    );
    assert!(
        source_metadata
            .streams
            .iter()
            .any(|stream| stream.codec_type == "audio"),
        "source counting must retain audio stream metadata",
    );
    let container_duration = f64::from(
        source_metadata
            .format
            .duration
            .expect("source container duration"),
    );
    let video_duration = source_frames.len() as f64 / 60.0;
    assert!(
        container_duration > video_duration + 0.4,
        "the audio tail must make container duration exceed the video span",
    );

    // FFprobe can report a positive partial count and exit successfully for
    // truncated MKV input; source analysis must still reject the recording.
    let truncated_path = temp.path().join("truncated.mkv");
    let source_bytes = tokio::fs::copy(&source_path, &truncated_path)
        .await
        .expect("copy recording for truncation check");
    let truncated = tokio::fs::OpenOptions::new()
        .write(true)
        .open(&truncated_path)
        .await
        .expect("open recording copy");
    truncated
        .set_len(source_bytes / 2)
        .await
        .expect("truncate recording copy");
    drop(truncated);
    assert!(
        gt_ffmpeg::ffprobe::probe_with_frame_count(
            truncated_path.to_str().unwrap()
        )
        .await
        .is_err(),
        "a truncated recording must not supply a partial source frame count",
    );

    tokio::fs::create_dir(&hls_directory)
        .await
        .expect("HLS directory");
    let hls = gt_ffmpeg::transcode::hls(
        hls_directory.to_str().unwrap(),
        source_path.to_str().unwrap(),
        None,
    )
    .await
    .expect("transcode recording");
    let preview_frames = video_timestamps(Path::new(&hls.playlist_path)).await;

    hls.validate_video_frame_count(source_count)
        .expect("HLS must preserve the independently measured source count");
    assert!(
        hls.validate_video_frame_count(source_count + 1).is_err(),
        "HLS validation must reject a different source frame count",
    );
    assert_eq!(
        hls.video_frame_count, source_count,
        "the output count must match the independently measured source count",
    );
    assert_eq!(
        hls.video_frame_count,
        u64::try_from(preview_frames.len()).expect("preview frame count"),
        "the reported count must match the preview's decoded video frames",
    );
    assert_eq!(
        preview_frames.len(),
        source_frames.len(),
        "the preview must not duplicate or drop source video frames",
    );
    for (index, (source, preview)) in
        source_frames.iter().zip(&preview_frames).enumerate()
    {
        let source_elapsed = source - source_frames[0];
        let preview_elapsed = preview - preview_frames[0];
        // MKV stores this fixture's timestamps in milliseconds; HLS uses a
        // 90 kHz time base and may add a constant transport timestamp offset.
        assert!(
            (source_elapsed - preview_elapsed).abs() < 0.002,
            "frame {index} changed its recording-local elapsed time",
        );
    }

    let playlist = tokio::fs::read_to_string(&hls.playlist_path)
        .await
        .expect("read generated playlist");
    assert_eq!(playlist.lines().next(), Some("#EXTM3U"));
    assert!(
        playlist
            .lines()
            .any(|line| line == "#EXT-X-PLAYLIST-TYPE:VOD")
    );
    assert_eq!(playlist.lines().last(), Some("#EXT-X-ENDLIST"));
    let uris: Vec<_> = playlist
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    assert_eq!(uris.len(), hls.segments.len());
    assert!(uris.len() >= 2, "fixture must span multiple HLS segments");
    for (uri, segment) in uris.iter().zip(&hls.segments) {
        let path = Path::new(&segment.path);
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some(*uri)
        );
        assert_eq!(path.parent(), Some(hls_directory.as_path()));
        assert!(path.is_file(), "playlist segment must exist");
    }
    let duration: f64 =
        hls.segments.iter().map(|segment| segment.duration).sum();
    assert!((duration - 4.5).abs() < 0.001);
}

#[tokio::test]
#[ignore = "requires installed ffmpeg and ffprobe"]
async fn recording_hls_counts_a_single_frame_at_a_rational_rate() {
    let temp = tempfile::tempdir().expect("temporary media directory");
    // Unlike one-frame MKV, MP4 supplies format.start_time for our probe model.
    let source_path = temp.path().join("single-frame.mp4");
    let hls_directory = temp.path().join("hls");

    // A single frame distinguishes a count from a zero-based frame index.
    // Use a rational rate and no audio so neither duration nor audio output
    // can stand in for the number of decoded video frames.
    let source = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=30000/1001",
            "-frames:v",
            "1",
            "-fps_mode:v",
            "passthrough",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
        ])
        .arg(&source_path)
        .output()
        .await
        .expect("generate single-frame recording");
    assert!(
        source.status.success(),
        "source generation failed: {}",
        String::from_utf8_lossy(&source.stderr),
    );

    let source_frames = video_timestamps(&source_path).await;
    assert_eq!(source_frames.len(), 1);
    let source_metadata = gt_ffmpeg::ffprobe::probe_with_frame_count(
        source_path.to_str().unwrap(),
    )
    .await
    .expect("probe single-frame source recording");
    let source_count = source_metadata
        .video_frame_count()
        .expect("count source video frames before generating HLS");
    assert_eq!(source_count, 1);
    assert_eq!(
        source_count,
        u64::try_from(source_frames.len())
            .expect("decoded source frame count"),
    );

    tokio::fs::create_dir(&hls_directory)
        .await
        .expect("HLS directory");
    let hls = gt_ffmpeg::transcode::hls(
        hls_directory.to_str().unwrap(),
        source_path.to_str().unwrap(),
        None,
    )
    .await
    .expect("transcode single-frame recording");
    let preview_frames = video_timestamps(Path::new(&hls.playlist_path)).await;

    hls.validate_video_frame_count(source_count)
        .expect("HLS must preserve the single source frame");
    assert_eq!(hls.video_frame_count, source_count);
    assert_eq!(
        hls.video_frame_count,
        u64::try_from(preview_frames.len()).expect("preview frame count"),
        "the final encoded frame must be included in the reported count",
    );
}
