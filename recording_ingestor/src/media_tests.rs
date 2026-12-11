use std::{path::Path, process::Command};

fn ffmpeg(args: &[&str], output: &Path) {
    let result = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-threads", "1"])
        .args(args)
        .arg(output)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "fixture FFmpeg: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

pub(super) fn audio_fixture(path: &Path) {
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=64x48:r=8:d=2.25",
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=if(lt(t\\,1)\\,0.5*sin(2*PI*440*t)\\,0):s=16000:d=2.25",
            "-c:v",
            "libx264",
            "-g",
            "5",
            "-sc_threshold",
            "0",
            "-bf",
            "2",
            "-c:a",
            "pcm_s16le",
        ],
        path,
    );
}

#[tokio::test]
async fn mkv_preparation_extracts_a_playable_first_audio_track() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("recording.mkv");
    audio_fixture(&source);
    let prepared = super::media::prepare(&source, temp.path()).await.unwrap();

    assert_eq!(prepared.metadata.frame_count, 18);
    let result = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name,channels,sample_rate,duration",
            "-of",
            "json",
        ])
        .arg(prepared.audio.unwrap().wav)
        .output()
        .unwrap();
    assert!(result.status.success());
    let info: serde_json::Value =
        serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(
        info["streams"],
        serde_json::json!([{
            "codec_name": "pcm_s16le",
            "channels": 1,
            "sample_rate": "16000",
            "duration": "2.250000"
        }]),
    );
}

#[tokio::test]
async fn waveform_and_trailing_silence_keep_fractional_recording_seconds() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("recording.mkv");
    audio_fixture(&source);
    let audio = super::media::prepare(&source, temp.path())
        .await
        .unwrap()
        .audio
        .unwrap();
    let waveform: serde_json::Value =
        serde_json::from_slice(&std::fs::read(audio.waveform).unwrap())
            .unwrap();
    assert_eq!(
        waveform,
        serde_json::json!({"peaks":[0.5, 0.0, 0.0], "duration": 2.25})
    );
    assert_eq!(
        audio.silence,
        vec![types::ingestion::IngestionSilenceInterval {
            start_seconds: 1.0,
            end_seconds: 2.25,
        }]
    );
}

#[tokio::test]
async fn variable_rate_mp4_has_native_keyframe_ordinals_and_exact_hls_count() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("irregular.mp4");
    // Starting with 16 frames, remove frames 2 and 7 without closing the
    // timestamp gaps. x264 inserts a keyframe every five retained frames.
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=64x48:r=8:d=2",
            "-vf",
            "select=not(eq(n\\,2)+eq(n\\,7))",
            "-fps_mode",
            "passthrough",
            "-c:v",
            "libx264",
            "-g",
            "5",
            "-sc_threshold",
            "0",
            "-bf",
            "2",
            "-output_ts_offset",
            "3",
        ],
        &source,
    );
    let prepared = super::media::prepare(&source, temp.path()).await.unwrap();

    assert_eq!(prepared.metadata.frame_count, 14);
    assert!(prepared.audio.is_none());
    assert_eq!(
        prepared
            .keyframes
            .iter()
            .map(|image| image.frame)
            .collect::<Vec<_>>(),
        [0, 5, 10],
    );
    for image in prepared.keyframes {
        let bytes = std::fs::read(image.path).unwrap();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), 200);
    }
    let result = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-count_frames",
            "-show_entries",
            "stream=nb_read_frames",
            "-of",
            "json",
        ])
        .arg(prepared.hls.playlist_path)
        .output()
        .unwrap();
    assert!(result.status.success());
    let preview: serde_json::Value =
        serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(preview["streams"][0]["nb_read_frames"], "14");
}
