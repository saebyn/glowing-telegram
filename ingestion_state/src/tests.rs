use super::*;
use aws_sdk_dynamodb::config::{
    BehaviorVersion, Credentials, Region, retry::RetryConfig,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};

const RECORDING_ID: &str = "recordings/session-1/part-2.mp4";

struct CapturedRequest {
    headers: String,
    body: Value,
}

/// Exercise the real AWS serializer against a local fake `DynamoDB` endpoint.
/// No AWS configuration, credentials, or running `DynamoDB` service is needed.
async fn mock_dynamodb(
    status: &'static str,
    response: Value,
) -> (AppContext, JoinHandle<CapturedRequest>) {
    let (ctx, server) = mock_responses(vec![(status, response)]).await;
    (
        ctx,
        tokio::spawn(async move { server.await.unwrap().pop().unwrap() }),
    )
}

async fn mock_responses(
    responses: Vec<(&'static str, Value)>,
) -> (AppContext, JoinHandle<Vec<CapturedRequest>>) {
    async fn serve(
        listener: &TcpListener,
        status: &str,
        response: String,
    ) -> CapturedRequest {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4096];
        let (headers, body_start, content_length) = loop {
            let count = socket.read(&mut buffer).await.unwrap();
            assert_ne!(count, 0, "request ended before its headers");
            request.extend_from_slice(&buffer[..count]);
            if let Some(end) =
                request.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let headers =
                    String::from_utf8(request[..end].to_vec()).unwrap();
                let content_length = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| {
                        name.eq_ignore_ascii_case("content-length")
                    })
                    .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                    .expect("AWS request has a content length");
                break (headers, end + 4, content_length);
            }
        };
        while request.len() < body_start + content_length {
            let count = socket.read(&mut buffer).await.unwrap();
            assert_ne!(count, 0, "request ended before its body");
            request.extend_from_slice(&buffer[..count]);
        }
        let body = serde_json::from_slice(
            &request[body_start..body_start + content_length],
        )
        .unwrap();
        socket
            .write_all(
                format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/x-amz-json-1.0\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}",
                    response.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        CapturedRequest { headers, body }
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for (status, response) in responses {
            requests
                .push(serve(&listener, status, response.to_string()).await);
        }
        requests
    });
    let config = aws_sdk_dynamodb::config::Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new("us-east-1"))
        .credentials_provider(Credentials::new(
            "test", "test", None, None, "test",
        ))
        .endpoint_url(format!("http://{address}"))
        .retry_config(RetryConfig::disabled())
        .build();
    (
        AppContext {
            dynamodb: aws_sdk_dynamodb::Client::from_conf(config),
            aws_config: aws_config::SdkConfig::builder().build(),
            schema: tokio::sync::OnceCell::new(),
            config: Config {
                database: gt_postgres::PostgresConfig {
                    database_endpoint: "localhost".into(),
                    database_port: 5432,
                    database_name: "vectors".into(),
                    database_secret_arn: "secret".into(),
                },
                streams_table_name: "streams".into(),
                metadata_table_name: "recording-metadata".into(),
            },
        },
        server,
    )
}

fn event(request: Request) -> LambdaEvent<Request> {
    LambdaEvent::new(request, lambda_runtime::Context::default())
}

fn get_transcription() -> Request {
    Request::GetTranscription {
        recording_id: RECORDING_ID.into(),
    }
}

fn summary() -> SummarizationOutput {
    serde_json::from_value(json!({
        "summary_context": "The conversation continues.",
        "summary_main_discussion": "A complete discussion summary.",
        "title": "Recording title",
        "keywords": ["Rust", "ingestion", "Rust"],
        "highlights": [{
            "timestamp_start": 1.25,
            "timestamp_end": 4.5,
            "description": "A highlight",
            "reasoning": "Worth revisiting"
        }],
        "attentions": [{
            "timestamp_start": 6.0,
            "timestamp_end": 7.125,
            "description": "Check this moment",
            "reasoning": "A follow-up is needed"
        }],
        "transcription_errors": [{
            "timestamp_start": 8.75,
            "description": "A misheard word",
            "reasoning": "Context suggests a different word"
        }]
    }))
    .unwrap()
}

#[tokio::test]
async fn complete_transcription_round_trips_through_existing_dynamodb_shape() {
    let stored = json!({"M": {
        "language":{"S":"en"}, "text":{"S":"Hello, 世界"},
        "segments":{"L":[{"M":{
            "start":{"N":"2.25"}, "end":{"N":"3.5"}, "text":{"S":"Hello, 世界"},
            "tokens":{"L":[{"N":"42"},{"N":"7"},{"N":"42"}]},
            "temperature":{"N":"0"}, "avg_logprob":{"N":"-0.25"},
            "compression_ratio":{"N":"1.5"}, "no_speech_prob":{"N":"0.01"}
        }}]}
    }});
    let (app, server) = mock_dynamodb(
        "200 OK",
        json!({"Item":{
            "key":{"S":RECORDING_ID}, "transcription":stored
        }}),
    )
    .await;
    let Response::GetTranscription { transcription } =
        handler(&app, event(get_transcription())).await.unwrap()
    else {
        panic!("wrong response")
    };
    assert_eq!(transcription.segments[0].tokens, [42.0, 7.0, 42.0]);
    let read = server.await.unwrap();
    assert!(read.headers.contains("DynamoDB_20120810.GetItem"));
    assert_eq!(read.body["Key"], json!({"key":{"S":RECORDING_ID}}));
    let (app, server) = mock_dynamodb("200 OK", json!({})).await;
    let write = Request::SaveTranscription {
        recording_id: RECORDING_ID.into(),
        transcription,
    };
    assert_eq!(
        handler(&app, event(write.clone())).await.unwrap(),
        Response::SaveTranscription {}
    );
    let request = server.await.unwrap();
    assert!(request.headers.contains("DynamoDB_20120810.UpdateItem"));
    assert_eq!(
        request.body,
        json!({
            "TableName":"recording-metadata", "Key":{"key":{"S":RECORDING_ID}},
            "UpdateExpression":"SET transcription = :t",
            "ExpressionAttributeValues":{":t":stored}
        })
    );
    let (app, server) = mock_dynamodb(
        "400 Bad Request",
        json!({"__type":"ResourceNotFoundException"}),
    )
    .await;
    assert!(handler(&app, event(write)).await.is_err());
    server.await.unwrap();
}

#[tokio::test]
async fn timing_fields_degrade_independently() {
    let silence =
        json!({"L":[{"M":{"start":{"N":"1.25"},"end":{"N":"3"}}},{"M":{}}]});
    let metadata = json!({"M":{"format":{"M":{"duration":{"N":"12.25"}}}}});
    let interval = Silence {
        start: Some(1.25),
        end: Some(3.0),
    };
    for (item, expected, duration) in [
        (
            json!({"silence":silence, "metadata":metadata}),
            vec![interval.clone()],
            Some(12.25),
        ),
        (
            json!({"silence":silence, "metadata":{"S":"bad"}}),
            vec![interval],
            None,
        ),
        (json!({"metadata":metadata}), vec![], Some(12.25)),
        (
            json!({"silence":{"L":[{"M":{"start":{"N":"bad"},"end":{"N":"1"}}}]}, "metadata":metadata}),
            vec![],
            Some(12.25),
        ),
        (json!({"key":{"S":RECORDING_ID}}), vec![], None),
    ] {
        let (app, server) =
            mock_dynamodb("200 OK", json!({"Item":item})).await;
        let request = Request::GetTranscriptionMetadata {
            recording_id: RECORDING_ID.into(),
        };
        assert_eq!(
            handler(&app, event(request)).await.unwrap(),
            Response::GetTranscriptionMetadata {
                metadata: TranscriptionMetadata {
                    silence: expected,
                    duration
                }
            }
        );
        assert_eq!(
            server.await.unwrap().body["Key"],
            json!({"key":{"S":RECORDING_ID}})
        );
    }
}

#[tokio::test]
async fn preserves_missing_and_malformed_transcription_errors() {
    let cases = [
        (
            json!({}),
            ErrorResponse("ItemNotFound", "Video clip not found"),
        ),
        (
            json!({"Item": {"key": {"S": RECORDING_ID}}}),
            ErrorResponse("ItemNotFound", "Transcription not found"),
        ),
        (
            json!({"Item": {"transcription": {"S": "not a map"}}}),
            ErrorResponse("InvalidInput", "Invalid transcription format"),
        ),
        (
            json!({"Item": {"transcription": {"M": {}}}}),
            ErrorResponse("InvalidInput", "Invalid transcription format"),
        ),
        (
            json!({"Item": {"transcription": {"M": {"segments": {"S": "not a list"}}}}}),
            ErrorResponse("InvalidInput", "Invalid transcription"),
        ),
        (
            json!({"Item": {"transcription": {"M": {"segments": {"L": [{"M": {"start": {"N": "0"}, "text": {"S": "missing end"}}}]}}}}}),
            ErrorResponse("InvalidInput", "Invalid transcription"),
        ),
    ];
    for (response, expected) in cases {
        let (app, server) = mock_dynamodb("200 OK", response).await;
        assert_eq!(
            handler(&app, event(get_transcription())).await.unwrap_err(),
            expected
        );
        server.await.unwrap();
    }
}

#[tokio::test]
async fn empty_transcription_remains_valid() {
    let (app, server) = mock_dynamodb(
        "200 OK",
        json!({
            "Item": {"transcription": {"M": {"language":{"S":"en"},"text":{"S":""},"segments": {"L": []}}}}
        }),
    )
    .await;
    assert_eq!(
        handler(&app, event(get_transcription())).await.unwrap(),
        Response::GetTranscription {
            transcription: Transcription {
                language: "en".into(),
                text: String::new(),
                segments: vec![]
            }
        }
    );
    server.await.unwrap();
}

#[tokio::test]
async fn dynamodb_read_failure_preserves_existing_diagnostic() {
    let (app, server) = mock_dynamodb(
        "400 Bad Request",
        json!({
            "__type": "ResourceNotFoundException", "message": "missing table"
        }),
    )
    .await;
    let diagnostic: Diagnostic = handler(&app, event(get_transcription()))
        .await
        .unwrap_err()
        .into();
    assert_eq!(diagnostic.error_type, "ItemNotFound");
    assert_eq!(diagnostic.error_message, "Video clip not found");
    server.await.unwrap();
}

#[tokio::test]
async fn dispatches_save_summary_and_preserves_complete_dynamodb_representation()
 {
    let (app, server) = mock_dynamodb("200 OK", json!({})).await;
    let result = handler(
        &app,
        event(Request::SaveSummary {
            recording_id: RECORDING_ID.into(),
            summary: summary(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        serde_json::to_value(result).unwrap(),
        json!({"operation": "save_summary"})
    );
    let request = server.await.unwrap();
    assert!(request.headers.contains("DynamoDB_20120810.UpdateItem"));
    assert_eq!(
        request.body,
        json!({
            "TableName": "recording-metadata",
            "Key": {"key": {"S": RECORDING_ID}},
            "UpdateExpression": "SET #summary = :summary",
            "ExpressionAttributeNames": {"#summary": "summary"},
            "ExpressionAttributeValues": {":summary": {"M": {
                "summary_context": {"S": "The conversation continues."},
                "summary_main_discussion": {"S": "A complete discussion summary."},
                "title": {"S": "Recording title"},
                "keywords": {"L": [{"S": "Rust"}, {"S": "ingestion"}, {"S": "Rust"}]},
                "highlights": {"L": [{"M": {
                    "timestamp_start": {"N": "1.25"},
                    "timestamp_end": {"N": "4.5"},
                    "description": {"S": "A highlight"},
                    "reasoning": {"S": "Worth revisiting"}
                }}]},
                "attentions": {"L": [{"M": {
                    "timestamp_start": {"N": "6.0"},
                    "timestamp_end": {"N": "7.125"},
                    "description": {"S": "Check this moment"},
                    "reasoning": {"S": "A follow-up is needed"}
                }}]},
                "transcription_errors": {"L": [{"M": {
                    "timestamp_start": {"N": "8.75"},
                    "description": {"S": "A misheard word"},
                    "reasoning": {"S": "Context suggests a different word"}
                }}]}
            }}}
        })
    );
}

#[tokio::test]
async fn save_failure_returns_runtime_error_instead_of_acknowledgement() {
    let (app, server) = mock_dynamodb(
        "400 Bad Request",
        json!({
            "__type": "ResourceNotFoundException", "message": "missing table"
        }),
    )
    .await;
    let diagnostic: Diagnostic = handler(
        &app,
        event(Request::SaveSummary {
            recording_id: RECORDING_ID.into(),
            summary: summary(),
        }),
    )
    .await
    .unwrap_err()
    .into();
    assert_eq!(diagnostic.error_type, "ServerError");
    assert_eq!(
        diagnostic.error_message,
        "Failed to update the summary in DynamoDB"
    );
    server.await.unwrap();
}

#[test]
fn rejects_unknown_operations_and_incomplete_summaries() {
    assert!(
        serde_json::from_value::<Request>(json!({
            "operation": "delete_recording", "recording_id": RECORDING_ID
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<Request>(json!({
            "operation": "save_summary", "recording_id": RECORDING_ID,
            "summary": {"summary_context": "Missing all the other fields"}
        }))
        .is_err()
    );
}

#[tokio::test]
async fn reads_only_versions_and_falls_back_to_legacy_for_empty_maps() {
    for (item, expected) in [
        (json!({}), json!({})),
        (
            json!({"Item":{"ingestion_version":{"S":"v1.1.0"},"ingestion_versions":{"M":{}}}}),
            json!({"audio_upload":"v1.0.0","keyframes":"v1.0.0","metadata":"v1.0.0","silence":"v1.0.0","transcode_hls":"v1.0.0","peaks":"v1.0.0"}),
        ),
        (
            json!({"Item":{"ingestion_version":{"S":"v1.1.0"},"ingestion_versions":{"M":{"peaks":{"S":"v2"},"invalid":{"N":"1"}}}}}),
            json!({"peaks":"v2"}),
        ),
    ] {
        let (ctx, server) = mock_dynamodb("200 OK", item).await;
        let response = handler(
            &ctx,
            event(Request::GetIngestionVersions {
                recording_id: RECORDING_ID.into(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::to_value(response).unwrap()["versions"],
            expected
        );
        let body = server.await.unwrap().body;
        assert_eq!(
            body["ProjectionExpression"],
            "ingestion_versions, ingestion_version"
        );
        assert_eq!(body["Key"]["key"]["S"], RECORDING_ID);
    }
}

fn video_request(results: &Value) -> LambdaEvent<Request> {
    event(serde_json::from_value(json!({
        "operation":"save_video_ingestion_results","recording_id": RECORDING_ID,"results": results
    })).unwrap())
}

#[tokio::test]
async fn peaks_only_preserves_unselected_results_and_versions() {
    let (ctx, server) = mock_responses(vec![("200 OK", json!({})); 2]).await;
    let result = handler(
        &ctx,
        video_request(&json!({"peaks":{"version":"v2","value":"peaks/out"}})),
    )
    .await;
    assert_eq!(result, Ok(Response::SaveVideoIngestionResults {}));
    let requests = server.await.unwrap();
    assert_eq!(
        requests[0].body["UpdateExpression"],
        "SET ingestion_versions = if_not_exists(ingestion_versions, :empty_ingestion_versions)"
    );
    assert_eq!(
        requests[1].body,
        json!({
            "TableName":"recording-metadata","Key":{"key":{"S":RECORDING_ID}},
            "UpdateExpression":"SET peaks = :peaks, ingestion_versions.#step_peaks = :version_peaks",
            "ExpressionAttributeNames":{"#step_peaks":"peaks"},
            "ExpressionAttributeValues":{":peaks":{"S":"peaks/out"},":version_peaks":{"S":"v2"}}
        })
    );
}

#[tokio::test]
async fn video_save_preserves_recording_field_types_and_step_names() {
    let (ctx, server) = mock_responses(vec![("200 OK", json!({})); 2]).await;
    let req = video_request(&json!({
        "metadata":{"version":"m","value":{"probe":{"streams":[{"nb_read_frames":9_007_199_254_740_991_u64}],"format":{"duration":7.5}},"video_frame_count":9_007_199_254_740_991_u64}},
        "transcode":{"version":"t","value":{"playlist_key":"index.m3u8","segments":[{"path":"000.ts","duration":4.0},{"path":"001.ts","duration":0.25}]}},
        "audio":{"version":"a","value":"audio/out"},
        "keyframes":{"version":"k","value":["frame.jpg"]},
        "silence":{"version":"s","value":[{"start":{"secs":1,"nanos":900_000_000},"end":{"secs":5,"nanos":0}}]}
    }));
    handler(&ctx, req).await.unwrap();
    let body = &server.await.unwrap()[1].body;
    let values = &body["ExpressionAttributeValues"];
    assert_eq!(values[":video_frame_count"]["N"], "9007199254740991");
    assert_eq!(
        values[":metadata"]["M"]["streams"]["L"][0]["M"]["nb_read_frames"]["N"],
        "9007199254740991"
    );
    assert_eq!(
        values[":metadata"]["M"]["format"]["M"]["duration"]["N"],
        "7.5"
    );
    assert_eq!(values[":audio"], json!({"S":"audio/out"}));
    assert_eq!(values[":keyframes"], json!({"SS":["frame.jpg"]}));
    assert_eq!(
        values[":silence"],
        json!({"L":[{"M":{"start":{"N":"1"},"end":{"N":"5"}}}]})
    );
    assert_eq!(values[":hls_playlist"], json!({"S":"index.m3u8"}));
    assert_eq!(
        values[":transcode"],
        json!({"L":[
            {"M":{"path":{"S":"000.ts"},"duration":{"N":"4"}}},
            {"M":{"path":{"S":"001.ts"},"duration":{"N":"0.25"}}}
        ]})
    );
    for (step, version) in [
        ("metadata", "m"),
        ("transcode_hls", "t"),
        ("audio_upload", "a"),
        ("keyframes", "k"),
        ("silence", "s"),
    ] {
        assert_eq!(
            body["ExpressionAttributeNames"][format!("#step_{step}")],
            step
        );
        assert_eq!(values[format!(":version_{step}")]["S"], version);
    }
}

#[tokio::test]
async fn failed_final_write_does_not_acknowledge_empty_silence_result() {
    let (ctx, server) = mock_responses(vec![
        ("200 OK", json!({})),
        ("400 Bad Request", json!({"__type":"ValidationException"})),
    ])
    .await;
    let result = handler(
        &ctx,
        video_request(&json!({"silence":{"version":"s","value":[]}})),
    )
    .await;
    assert!(result.is_err());
    let body = &server.await.unwrap()[1].body;
    assert_eq!(
        body["ExpressionAttributeValues"][":silence"],
        json!({"L":[]})
    );
}

#[tokio::test]
async fn embedding_lookup_projects_text_without_segments_and_rejects_missing_text()
 {
    let (ctx, server) =
        mock_dynamodb("200 OK", json!({"Item":{"stream_id":{"S":"s"}}})).await;
    let result = handler(
        &ctx,
        event(Request::GetEmbeddingInput {
            recording_id: RECORDING_ID.into(),
        }),
    )
    .await;
    assert_eq!(
        result,
        Err(ErrorResponse("InvalidInput", "Missing transcription text"))
    );
    let body = server.await.unwrap().body;
    assert_eq!(body["ConsistentRead"], true);
    assert_eq!(
        body["ProjectionExpression"],
        "stream_id, transcription.#text, #summary"
    );
    assert!(!ctx.schema.initialized());
}

#[tokio::test]
async fn workflow_reads_only_the_required_fields() {
    let (ctx, server) =
        mock_dynamodb("200 OK", json!({"Item":{"prefix":{"S":"archive/s/"}}}))
            .await;
    let response = handler(
        &ctx,
        event(Request::GetStreamIngestionSource {
            stream_id: "s".into(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        serde_json::to_value(response).unwrap(),
        json!({"operation":"get_stream_ingestion_source","source":{"prefix":"archive/s/"}})
    );
    let body = server.await.unwrap().body;
    assert_eq!(body["TableName"], "streams");
    assert_eq!(body["Key"], json!({"id":{"S":"s"}}));
    assert_eq!(body["ProjectionExpression"], "#prefix");

    let (ctx, server) = mock_dynamodb(
        "200 OK",
        json!({"Item":{
            "audio":{"S":"audio/r"},
            "metadata":{"M":{"format":{"M":{"duration":{"N":"100.4"}}}}}
        }}),
    )
    .await;
    let response = handler(
        &ctx,
        event(Request::GetRecordingIngestionInfo {
            recording_id: "r".into(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        serde_json::to_value(response).unwrap(),
        json!({"operation":"get_recording_ingestion_info","info":{"audio_key":"audio/r","duration":100.4}})
    );
    let body = server.await.unwrap().body;
    assert_eq!(body["TableName"], "recording-metadata");
    assert_eq!(body["Key"], json!({"key":{"S":"r"}}));
    assert_eq!(
        body["ProjectionExpression"],
        "#audio, #metadata.#format.#duration"
    );
    assert_eq!(body["ConsistentRead"], true);
}

#[tokio::test]
async fn workflow_updates_only_the_requested_field() {
    for (payload, table, key, field, value) in [
        (
            json!({"operation":"set_recording_count","stream_id":"s","count":2}),
            "streams",
            json!({"id":{"S":"s"}}),
            "video_clip_count",
            json!({"N":"2"}),
        ),
        (
            json!({"operation":"associate_recording","stream_id":"s","recording_id":"r"}),
            "recording-metadata",
            json!({"key":{"S":"r"}}),
            "stream_id",
            json!({"S":"s"}),
        ),
        (
            json!({"operation":"set_recording_start_time","recording_id":"r","start_time":0}),
            "recording-metadata",
            json!({"key":{"S":"r"}}),
            "start_time",
            json!({"N":"0"}),
        ),
    ] {
        let (ctx, server) = mock_dynamodb("200 OK", json!({})).await;
        let response = handler(
            &ctx,
            event(serde_json::from_value(payload.clone()).unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            json!({"operation":payload["operation"]})
        );
        assert_eq!(
            server.await.unwrap().body,
            json!({
                "TableName":table,"Key":key,"UpdateExpression":"SET #field = :value",
                "ExpressionAttributeNames":{"#field":field},"ExpressionAttributeValues":{":value":value}
            })
        );
    }
}

#[tokio::test]
async fn workflow_fails_on_incomplete_inputs_or_failed_write() {
    for response in [
        json!({}),
        json!({"Item":{}}),
        json!({"Item":{"audio":{"S":"audio/r"}}}),
    ] {
        let (ctx, server) = mock_dynamodb("200 OK", response).await;
        assert!(
            handler(
                &ctx,
                event(Request::GetRecordingIngestionInfo {
                    recording_id: "r".into()
                })
            )
            .await
            .is_err()
        );
        server.await.unwrap();
    }
    let (ctx, server) = mock_dynamodb(
        "400 Bad Request",
        json!({"__type":"ValidationException"}),
    )
    .await;
    assert!(
        handler(
            &ctx,
            event(Request::SetRecordingCount {
                stream_id: "s".into(),
                count: 2
            })
        )
        .await
        .is_err()
    );
    server.await.unwrap();
}

#[tokio::test]
async fn playlist_batch_retries_unprocessed_keys_and_projects_only_locations()
{
    let (ctx, server) = mock_responses(vec![
        ("200 OK", json!({
            "Responses":{"recording-metadata":[{"key":{"S":"b"},"hls_playlist":{"S":"b/index.m3u8"}}]},
            "UnprocessedKeys":{"recording-metadata":{"Keys":[{"key":{"S":"a"}}],"ConsistentRead":true}}
        })),
        ("200 OK", json!({"Responses":{"recording-metadata":[{"key":{"S":"a"},"hls_playlist":{"S":"a/index.m3u8"}}]}}))
    ]).await;
    let result = handler(
        &ctx,
        event(Request::GetRecordingPlaylists {
            recording_ids: vec!["a".into(), "b".into()],
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        json!(result)["playlists"],
        json!([
            {"recording_id":"b","playlist_key":"b/index.m3u8"},
            {"recording_id":"a","playlist_key":"a/index.m3u8"}
        ])
    );
    let requests = server.await.unwrap();
    let first = &requests[0].body["RequestItems"]["recording-metadata"];
    assert_eq!(first["ProjectionExpression"], "#key, hls_playlist");
    assert_eq!(first["ConsistentRead"], true);
    assert_eq!(
        requests[1].body["RequestItems"]["recording-metadata"]["Keys"],
        json!([{"key":{"S":"a"}}])
    );
}

#[tokio::test]
async fn playlist_batch_fails_if_any_location_is_missing() {
    for items in [json!([]), json!([{"key":{"S":"a"}}])] {
        let (ctx, server) = mock_dynamodb(
            "200 OK",
            json!({"Responses":{"recording-metadata":items}}),
        )
        .await;
        assert!(
            handler(
                &ctx,
                event(Request::GetRecordingPlaylists {
                    recording_ids: vec!["a".into()]
                })
            )
            .await
            .is_err()
        );
        server.await.unwrap();
    }
}
