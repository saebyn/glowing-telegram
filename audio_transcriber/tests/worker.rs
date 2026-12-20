//! Run the actual Batch entry point with local S3, Lambda and Whisper stand-ins.
#![cfg(unix)]

use axum::{
    Json, Router,
    body::Bytes,
    routing::{get, post},
};
use gt_ingestion_state::Request;
use serde_json::json;
use std::{fs, os::unix::fs::PermissionsExt, time::Duration};
use tokio::{net::TcpListener, process::Command, sync::mpsc, time::timeout};

#[tokio::test]
async fn metadata_is_optional_but_persistence_is_required() {
    let dir = tempfile::tempdir().unwrap();
    let whisper = dir.path().join("whisper");
    // Echo the computed clip timestamps in the transcript for verification.
    fs::write(&whisper, r#"#!/bin/sh
set -eu
cat >/dev/null
while [ "$#" -gt 0 ]; do
    case "$1" in
        --output_dir) output=$2 ;;
        --clip_timestamps) clips=$2 ;;
    esac
    shift
done
echo "{\"text\":\"$clips\",\"language\":\"en\",\"segments\":[]}" > "$output/-.json"
"#).unwrap();
    fs::set_permissions(&whisper, fs::Permissions::from_mode(0o755)).unwrap();

    for (read_error, save_error, clips) in
        [(true, false, "0"), (false, true, "0,2,4,8")]
    {
        let (tx, mut rx) = mpsc::channel(2);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let routes = Router::new()
            .route("/audio/clip.wav", get(|| async { vec![1_u8;2048] }))
            .route("/2015-03-31/functions/state/invocations",post(move |body: Bytes| {
                let tx = tx.clone();
                async move {
                    let request: Request = serde_json::from_slice(&body).unwrap();
                    let (failed, reply) = match &request {
                        Request::GetTranscriptionMetadata { .. } => (read_error, json!({
                            "operation":"get_transcription_metadata",
                            "metadata":{"silence":[{"start":2,"end":4}],"duration":8}
                        })),
                        Request::SaveTranscription { .. } => (save_error, json!({"operation":"save_transcription"})),
                        _ => panic!("unexpected operation"),
                    };
                    tx.send(request).await.unwrap();
                    let mut headers = axum::http::HeaderMap::new();
                    if failed { headers.insert("x-amz-function-error","Unhandled".parse().unwrap()); }
                    (headers, Json(reply))
                }
            }));
        let server = tokio::spawn(async move {
            axum::serve(listener, routes).await.unwrap()
        });
        let result = timeout(
            Duration::from_secs(15),
            Command::new(env!("CARGO_BIN_EXE_audio_transcriber"))
                .env_clear()
                .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
                .env("AWS_REGION", "us-east-1")
                .env("AWS_ACCESS_KEY_ID", "test")
                .env("AWS_SECRET_ACCESS_KEY", "test")
                .env("AWS_ENDPOINT_URL_LAMBDA", &endpoint)
                .env("AWS_ENDPOINT_URL_S3", &endpoint)
                .env("INPUT_BUCKET", "audio")
                .env("INGESTION_STATE_FUNCTION_ARN", "state")
                .args(["recording", "clip.wav", "context", "en"])
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        server.abort();
        assert_eq!(
            result.status.success(),
            !save_error,
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            Request::GetTranscriptionMetadata {
                recording_id: "recording".into()
            }
        );
        let Request::SaveTranscription {
            recording_id,
            transcription,
        } = rx.try_recv().unwrap()
        else {
            panic!("missing transcription")
        };
        assert_eq!(recording_id, "recording");
        assert_eq!(transcription.text, clips);
    }
}
