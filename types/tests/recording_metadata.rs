use serde_json::{Value, json};
use types::VideoClip;

#[test]
fn historical_metadata_omits_optional_recording_fields() {
    let original = json!({ "key": "recording.mkv" });
    let clip: VideoClip =
        serde_json::from_value(original.clone()).expect("historical metadata");

    assert_eq!(clip.hls_playlist, None);
    assert_eq!(clip.video_frame_count, None);
    assert_eq!(
        serde_json::to_value(clip).expect("serialize historical metadata"),
        original,
    );
}

#[test]
fn source_frame_count_round_trips_without_an_hls_playlist() {
    let original = json!({
        "key": "recording.mkv",
        "video_frame_count": 270,
    });
    let clip: VideoClip = serde_json::from_value(original.clone())
        .expect("source recording metadata");

    assert_eq!(clip.video_frame_count, Some(270));
    assert_eq!(clip.hls_playlist, None);
    assert_eq!(
        serde_json::to_value(clip)
            .expect("serialize source recording metadata"),
        original,
    );
}

#[test]
fn recording_metadata_round_trips_exact_frame_counts() {
    let playlist = "transcode/recording #1?.mkv/v1.3.0/index.m3u8";

    for count in [1_i64, 270, 9_007_199_254_740_991] {
        let original = json!({
            "key": "recording #1?.mkv",
            "hls_playlist": playlist,
            "video_frame_count": count,
        });
        let clip: VideoClip = serde_json::from_value(original.clone())
            .expect("completed recording metadata");

        assert_eq!(clip.hls_playlist.as_deref(), Some(playlist));
        assert_eq!(clip.video_frame_count, Some(count));

        let encoded = serde_json::to_string(&clip)
            .expect("serialize recording metadata");
        assert_eq!(
            serde_json::from_str::<Value>(&encoded)
                .expect("parse serialized metadata"),
            original,
        );
        assert_eq!(
            serde_json::from_str::<VideoClip>(&encoded)
                .expect("deserialize recording metadata"),
            clip,
        );
    }
}
