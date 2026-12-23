use std::time::Duration;

use aws_sdk_lambda::config::{
    BehaviorVersion, Credentials, Region, retry::RetryConfig,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
    time::timeout,
};

use super::*;

const FUNCTION_ARN: &str =
    "arn:aws:lambda:us-east-1:123456789012:function:host-ingestion-state";

fn summary() -> SummarizationOutput {
    SummarizationOutput {
        summary_context: "Context for the next recording".to_owned(),
        summary_main_discussion: "Building the first defense".to_owned(),
        title: "First defense".to_owned(),
        keywords: vec!["game development".to_owned(), "defense".to_owned()],
        highlights: vec![SummaryHighlight {
            timestamp_start: 1.25,
            timestamp_end: 12.5,
            description: "A working defense".to_owned(),
            reasoning: "The goal of this recording".to_owned(),
        }],
        attentions: vec![SummaryHighlight {
            timestamp_start: 15.0,
            timestamp_end: 17.5,
            description: "Check the audio".to_owned(),
            reasoning: "A possible interruption".to_owned(),
        }],
        transcription_errors: vec![SummaryTranscriptionError {
            timestamp_start: 18.75,
            description: "Possible incorrect name".to_owned(),
            reasoning: "Context suggests a different spelling".to_owned(),
        }],
    }
}

struct CapturedRequest {
    headers: String,
    body: Value,
}

fn client_for_endpoint(endpoint: String) -> Client {
    let config = aws_sdk_lambda::Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new("us-east-1"))
        .credentials_provider(Credentials::new(
            "test-access-key",
            "test-secret-key",
            None,
            None,
            "test",
        ))
        .retry_config(RetryConfig::disabled())
        .endpoint_url(endpoint)
        .build();
    Client::new(aws_sdk_lambda::Client::from_conf(config), FUNCTION_ARN)
}

/// Exercise SDK serialization and response parsing without contacting AWS.
async fn mock_lambda(
    status: u16,
    extra_headers: &str,
    body: &str,
) -> (Client, JoinHandle<CapturedRequest>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let response = format!(
        "HTTP/1.1 {status} Test\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n{extra_headers}\r\n{body}",
        body.len()
    );
    let server = tokio::spawn(async move {
        timeout(Duration::from_secs(10), async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            let (header_end, content_length) = loop {
                let mut buffer = [0_u8; 4096];
                let read = stream.read(&mut buffer).await.unwrap();
                assert!(read > 0, "SDK closed before sending request headers");
                received.extend_from_slice(&buffer[..read]);
                if let Some(header_end) = received
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                {
                    let headers =
                        String::from_utf8_lossy(&received[..header_end]);
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length").then(
                                || value.trim().parse::<usize>().unwrap(),
                            )
                        })
                        .expect("SDK request should have content-length");
                    break (header_end + 4, content_length);
                }
            };
            while received.len() < header_end + content_length {
                let mut buffer = [0_u8; 4096];
                let read = stream.read(&mut buffer).await.unwrap();
                assert!(read > 0, "SDK closed before sending request payload");
                received.extend_from_slice(&buffer[..read]);
            }
            stream.write_all(response.as_bytes()).await.unwrap();
            CapturedRequest {
                headers: String::from_utf8(received[..header_end].to_vec())
                    .unwrap(),
                body: serde_json::from_slice(
                    &received[header_end..header_end + content_length],
                )
                .unwrap(),
            }
        })
        .await
        .expect("local Lambda stub timed out")
    });
    (client_for_endpoint(endpoint), server)
}

fn output(body: &str) -> InvokeOutput {
    InvokeOutput::builder()
        .status_code(200)
        .payload(Blob::new(body))
        .build()
}

#[test]
fn request_and_response_wire_contracts_round_trip() {
    let read = json!({
        "operation": "get_transcription",
        "recording_id": "folder/recording.mp4",
    });
    let request: Request = serde_json::from_value(read.clone()).unwrap();
    assert_eq!(
        request,
        Request::GetTranscription {
            recording_id: "folder/recording.mp4".to_owned(),
        }
    );
    assert_eq!(serde_json::to_value(request).unwrap(), read);

    let write = json!({
        "operation": "save_summary",
        "recording_id": "folder/recording.mp4",
        "summary": summary(),
    });
    let request: Request = serde_json::from_value(write.clone()).unwrap();
    assert_eq!(
        request,
        Request::SaveSummary {
            recording_id: "folder/recording.mp4".to_owned(),
            summary: summary(),
        }
    );
    assert_eq!(serde_json::to_value(request).unwrap(), write);
    assert_eq!(
        serde_json::to_value(Response::SaveSummary {}).unwrap(),
        json!({"operation": "save_summary"})
    );
}

#[test]
fn unknown_operations_and_incomplete_requests_are_rejected() {
    for request in [
        json!({"operation": "delete_recording", "recording_id": "r1"}),
        json!({"operation": "get_transcription"}),
        json!({"operation": "save_summary", "recording_id": "r1"}),
        json!({"operation": "save_summary", "recording_id": "r1", "summary": {"title": "partial"}}),
    ] {
        assert!(serde_json::from_value::<Request>(request).is_err());
    }
}

#[tokio::test]
async fn retrieves_segments_through_synchronous_lambda_invocation() {
    let transcript = transcription();
    let response =
        json!({"operation":"get_transcription", "transcription": transcript});
    let (client, server) = mock_lambda(200, "", &response.to_string()).await;

    assert_eq!(
        client
            .get_transcription("folder/recording.mp4")
            .await
            .unwrap(),
        transcript
    );
    let request = server.await.unwrap();
    assert!(request.headers.starts_with("POST /2015-03-31/functions/"));
    assert!(request.headers.contains("host-ingestion-state/invocations"));
    assert!(
        request
            .headers
            .to_ascii_lowercase()
            .contains("x-amz-invocation-type: requestresponse\r\n")
    );
    assert_eq!(
        request.body,
        json!({"operation":"get_transcription", "recording_id":"folder/recording.mp4"})
    );
}

#[tokio::test]
async fn saves_every_summary_field_and_requires_persistence_acknowledgement() {
    let (client, server) =
        mock_lambda(200, "", r#"{"operation":"save_summary"}"#).await;

    client
        .save_summary("recording-1", &summary())
        .await
        .unwrap();

    let request = server.await.unwrap();
    assert!(
        request
            .headers
            .to_ascii_lowercase()
            .contains("x-amz-invocation-type: requestresponse\r\n")
    );
    assert_eq!(
        request.body,
        json!({"operation":"save_summary", "recording_id":"recording-1", "summary":summary()})
    );
}

#[tokio::test]
async fn rejects_function_error_even_when_http_status_and_body_look_successful()
 {
    let (client, server) = mock_lambda(
        200,
        "x-amz-function-error: Unhandled\r\n",
        r#"{"operation":"save_summary"}"#,
    )
    .await;

    assert!(matches!(
        client.save_summary("recording-1", &summary()).await,
        Err(Error::Function {
            diagnostic: None,
            ..
        })
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn retains_host_diagnostic_from_a_failed_handler() {
    let (client, server) = mock_lambda(
        200,
        "x-amz-function-error: Unhandled\r\n",
        r#"{"errorType":"ItemNotFound","errorMessage":"Transcription not found"}"#,
    )
    .await;

    match client.get_transcription("recording-1").await {
        Err(Error::Function { kind, diagnostic }) => {
            assert_eq!(kind, "Unhandled");
            assert_eq!(
                diagnostic.unwrap(),
                FunctionDiagnostic {
                    error_type: "ItemNotFound".to_owned(),
                    error_message: "Transcription not found".to_owned(),
                }
            );
        }
        other => panic!("expected handler failure, got {other:?}"),
    }
    server.await.unwrap();
}

#[tokio::test]
async fn rejects_responses_for_the_wrong_operation() {
    let (client, server) =
        mock_lambda(200, "", r#"{"operation":"save_summary"}"#).await;
    assert!(matches!(
        client.get_transcription("recording-1").await,
        Err(Error::UnexpectedResponse {
            expected: "get_transcription",
            actual: "save_summary",
        })
    ));
    server.await.unwrap();

    let (client, server) = mock_lambda(
        200,
        "",
        r#"{"operation":"get_transcription","transcription":{"text":"","language":"en","segments":[]}}"#,
    )
    .await;
    assert!(matches!(
        client.save_summary("recording-1", &summary()).await,
        Err(Error::UnexpectedResponse {
            expected: "save_summary",
            actual: "get_transcription",
        })
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn reports_lambda_service_failure() {
    let (client, server) = mock_lambda(
        403,
        "x-amzn-errortype: AccessDeniedException\r\n",
        r#"{"message":"not authorized to invoke this function"}"#,
    )
    .await;
    assert!(matches!(
        client.get_transcription("recording-1").await,
        Err(Error::Invocation(_))
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn reports_transport_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let client = client_for_endpoint(endpoint);
    let result = timeout(
        Duration::from_secs(10),
        client.get_transcription("recording-1"),
    )
    .await
    .expect("connection failure should return promptly");
    assert!(matches!(result, Err(Error::Invocation(_))));
}

#[test]
fn rejects_missing_and_empty_payloads() {
    for response in
        [InvokeOutput::builder().status_code(200).build(), output("")]
    {
        assert!(matches!(
            decode_response(&response),
            Err(Error::MissingPayload)
        ));
    }
}

#[test]
fn rejects_malformed_or_incomplete_response_payloads() {
    for body in [
        "not json",
        "null",
        r#"{"operation":"unknown"}"#,
        r#"{"operation":"get_transcription"}"#,
        r#"{"operation":"get_transcription","segments":[{"start":0.0,"end":1.0}]}"#,
    ] {
        assert!(matches!(
            decode_response(&output(body)),
            Err(Error::Deserialization(_))
        ));
    }
}

#[test]
fn rejects_asynchronous_acceptance_and_preserves_function_errors_without_payloads()
 {
    let response = InvokeOutput::builder()
        .status_code(202)
        .payload(Blob::new(r#"{"operation":"save_summary"}"#))
        .build();
    assert!(matches!(
        decode_response(&response),
        Err(Error::UnexpectedStatus(202))
    ));
    let response = InvokeOutput::builder()
        .status_code(200)
        .function_error("Unhandled")
        .build();
    assert!(matches!(
        decode_response(&response),
        Err(Error::Function {
            diagnostic: None,
            ..
        })
    ));
}

#[test]
fn accepts_an_empty_transcription() {
    assert_eq!(
        decode_response(&output(
            r#"{"operation":"get_transcription","transcription":{"text":"","language":"en","segments":[]}}"#,
        ))
        .unwrap(),
        Response::GetTranscription { transcription: Transcription { text: String::new(), language: "en".into(), segments: vec![] } }
    );
}

fn transcription() -> Transcription {
    serde_json::from_value(json!({
        "text":"Hello", "language":"en",
        "segments":[{"start":0.25,"end":1.5,"text":"Hello","tokens":[2,7],
        "temperature":0,"avg_logprob":-0.2,"compression_ratio":1.4,"no_speech_prob":0.03}]
    })).unwrap()
}

#[tokio::test]
async fn retrieves_timing_and_requires_matching_write_receipt() {
    let (client, server) = mock_lambda(200, "", r#"{"operation":"get_transcription_metadata","metadata":{"silence":[],"duration":7.5}}"#).await;
    assert_eq!(
        client
            .get_transcription_metadata("r")
            .await
            .unwrap()
            .duration,
        Some(7.5)
    );
    assert_eq!(
        server.await.unwrap().body,
        json!({"operation":"get_transcription_metadata","recording_id":"r"})
    );
    for op in ["save_transcription", "save_summary"] {
        let (client, server) =
            mock_lambda(200, "", &json!({"operation":op}).to_string()).await;
        let result = client.save_transcription("r", transcription()).await;
        if op == "save_transcription" {
            result.unwrap();
        } else {
            assert!(matches!(result, Err(Error::UnexpectedResponse { .. })));
        }
        assert_eq!(
            server.await.unwrap().body,
            json!({"operation":"save_transcription","recording_id":"r","transcription":transcription()})
        );
    }
}

#[tokio::test]
async fn video_versions_and_selective_result_wire_contract() {
    let (client, server) = mock_lambda(
        200,
        "",
        r#"{"operation":"get_ingestion_versions","versions":{"peaks":"v1"}}"#,
    )
    .await;
    assert_eq!(
        client.get_ingestion_versions("r").await.unwrap()[STEP_PEAKS],
        "v1"
    );
    assert_eq!(
        server.await.unwrap().body,
        json!({"operation":"get_ingestion_versions","recording_id":"r"})
    );
    let results = VideoIngestionResults {
        peaks: Some(Versioned {
            version: "v2".into(),
            value: "peaks/r".into(),
        }),
        ..Default::default()
    };
    for op in ["save_video_ingestion_results", "save_summary"] {
        let (client, server) =
            mock_lambda(200, "", &json!({"operation":op}).to_string()).await;
        let result = client
            .save_video_ingestion_results("r", results.clone())
            .await;
        if op == "save_video_ingestion_results" {
            result.unwrap();
        } else {
            assert!(matches!(result, Err(Error::UnexpectedResponse { .. })));
        }
        assert_eq!(
            server.await.unwrap().body,
            json!({
                "operation":"save_video_ingestion_results","recording_id":"r",
                "results":{"peaks":{"version":"v2","value":"peaks/r"}}
            })
        );
    }
}

#[test]
fn rejects_unpaired_video_outputs_and_versions() {
    for peaks in [json!({"value":"peaks/r"}), json!({"version":"v2"})] {
        assert!(serde_json::from_value::<Request>(json!({
            "operation":"save_video_ingestion_results","recording_id":"r","results":{"peaks":peaks}
        })).is_err());
    }
}

#[tokio::test]
async fn workflow_client_matches_the_step_functions_protocol() {
    let (client,server)=mock_lambda(200,"",r#"{"operation":"get_stream_ingestion_source","source":{"prefix":"archive/"}}"#).await;
    assert_eq!(
        client
            .get_stream_ingestion_source("s")
            .await
            .unwrap()
            .prefix,
        "archive/"
    );
    assert_eq!(
        server.await.unwrap().body,
        json!({"operation":"get_stream_ingestion_source","stream_id":"s"})
    );

    let (client,server)=mock_lambda(200,"",r#"{"operation":"get_recording_ingestion_info","info":{"audio_key":"audio/r","duration":7.25}}"#).await;
    assert_eq!(
        client.get_recording_ingestion_info("r").await.unwrap(),
        RecordingIngestionInfo {
            audio_key: "audio/r".into(),
            duration: 7.25
        }
    );
    assert_eq!(
        server.await.unwrap().body,
        json!({"operation":"get_recording_ingestion_info","recording_id":"r"})
    );

    let (client, server) =
        mock_lambda(200, "", r#"{"operation":"set_recording_count"}"#).await;
    client.set_recording_count("s", 2).await.unwrap();
    assert_eq!(
        server.await.unwrap().body,
        json!({"operation":"set_recording_count","stream_id":"s","count":2})
    );

    let (client, server) =
        mock_lambda(200, "", r#"{"operation":"associate_recording"}"#).await;
    client.associate_recording("s", "r").await.unwrap();
    assert_eq!(
        server.await.unwrap().body,
        json!({"operation":"associate_recording","stream_id":"s","recording_id":"r"})
    );

    let (client, server) =
        mock_lambda(200, "", r#"{"operation":"set_recording_count"}"#).await;
    assert!(matches!(
        client.set_recording_start_time("r", 7.25).await,
        Err(Error::UnexpectedResponse { .. })
    ));
    assert_eq!(
        server.await.unwrap().body,
        json!({"operation":"set_recording_start_time","recording_id":"r","start_time":7.25})
    );
}

#[test]
fn typescript_wire_shapes_match_serde() {
    let results = VideoIngestionResults {
        metadata: Some(Versioned {
            version: "v1".into(),
            value: SourceMetadata {
                probe: json!({"streams": [{"width": 1920}]}),
                video_frame_count: 60,
            },
        }),
        silence: Some(Versioned {
            version: "v2".into(),
            value: vec![DetectedSilence {
                start: Duration::from_nanos(1),
                end: Duration::from_secs(1),
            }],
        }),
        ..Default::default()
    };
    assert_eq!(
        json!(results),
        json!({
            "metadata": {"version":"v1", "value":{
                "probe":{"streams":[{"width":1920}]}, "video_frame_count":60
            }},
            "silence": {"version":"v2", "value":[{
                "start":{"secs":0,"nanos":1}, "end":{"secs":1,"nanos":0}
            }]}
        })
    );
    assert_eq!(json!(EmbeddingResults::default()), json!({}));
    assert_eq!(
        json!(TranscriptionMetadata::default()),
        json!({"silence": [], "duration": null})
    );
}

#[tokio::test]
async fn playlist_lookup_uses_one_tagged_request() {
    let (client, server) = mock_lambda(200, "", r#"{"operation":"get_recording_playlists","playlists":[{"recording_id":"b","playlist_key":"b/index.m3u8"},{"recording_id":"a","playlist_key":"a/index.m3u8"}]}"#).await;
    let results = client
        .get_recording_playlists(&["a".into(), "b".into()])
        .await
        .unwrap();
    assert_eq!(results[0].playlist_key, "b/index.m3u8");
    assert_eq!(
        server.await.unwrap().body,
        json!({"operation":"get_recording_playlists","recording_ids":["a","b"]})
    );
}
