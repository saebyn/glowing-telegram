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
    tokio::fs::create_dir(&hls_directory)
        .await
        .expect("HLS directory");

    // PCM avoids negative AAC priming timestamps in the source. The video
    // starts slightly after the audio; implicit CFR synchronization used to
    // duplicate its first frame and shift every subsequent preview frame.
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
            "sine=frequency=1000:sample_rate=48000:duration=4.5",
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

    let hls = gt_ffmpeg::transcode::hls(
        hls_directory.to_str().unwrap(),
        source_path.to_str().unwrap(),
        None,
    )
    .await
    .expect("transcode recording");
    let preview_frames = video_timestamps(Path::new(&hls.playlist_path)).await;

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
