use super::*;
use gt_app::ContextProvider;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

const RECORDING: &str = "recordings/stream-123/part-1.mp4";
const STATE_FUNCTION: &str =
    "arn:aws:lambda:us-east-1:123456789012:function:ingestion-state";
const SECRET: &str = "test-openai-secret";

fn request() -> Request {
    // Keep the Step Functions input contract, including both contexts.
    serde_json::from_value(json!({
        "input_key": RECORDING,
        "transcription_context": "previous transcription context",
        "summarization_context": "previous summary context"
    }))
    .unwrap()
}

fn config() -> Config {
    // There is deliberately no database configuration in the worker.
    serde_json::from_value(json!({
        "openai_secret_arn": SECRET,
        "ingestion_state_function_arn": STATE_FUNCTION,
        "openai_model": "configured-model",
        "openai_instructions": "configured system instructions"
    }))
    .unwrap()
}

async fn context(endpoint: &str) -> AppContext {
    let aws = aws_config::SdkConfig::builder()
        .behavior_version(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new("us-east-1"))
        .credentials_provider(
            aws_sdk_lambda::config::SharedCredentialsProvider::new(
                aws_sdk_lambda::config::Credentials::new(
                    "test", "test", None, None, "test",
                ),
            ),
        )
        .endpoint_url(endpoint)
        .retry_config(aws_sdk_lambda::config::retry::RetryConfig::disabled())
        .build();
    AppContext::new(config(), aws).await
}

fn openai_client(endpoint: &str, key: String) -> Client {
    let mut client = Client::new(key);
    client.set_base_url(endpoint);
    client.http_client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    client
}

fn segments() -> Value {
    json!([
        {"start": 0.25, "end": 1.75, "text": "A transcript sentence."},
        {"start": 3.5, "end": 8.0, "text": "A second sentence."}
    ])
}

fn summary() -> Value {
    json!({
        "summary_context": "new summary context",
        "summary_main_discussion": "main discussion",
        "title": "A title",
        "keywords": ["one", "two"],
        "highlights": [{
            "timestamp_start": 0.5, "timestamp_end": 2.5,
            "description": "highlight", "reasoning": "reason"
        }],
        "attentions": [{
            "timestamp_start": 4.25, "timestamp_end": 5.75,
            "description": "attention", "reasoning": "review"
        }],
        "transcription_errors": [{
            "timestamp_start": 6.25,
            "description": "possible error", "reasoning": "context"
        }]
    })
}

fn completion(content: &str) -> Value {
    json!({
        "id": "test-completion", "object": "chat.completion",
        "created": 0, "model": "configured-model",
        "choices": [{
            "index": 0, "finish_reason": "stop",
            "message": {"role": "assistant", "content": content}
        }]
    })
}

async fn receive(server: &TcpListener) -> (TcpStream, String, Value) {
    let (socket, _) =
        tokio::time::timeout(Duration::from_secs(5), server.accept())
            .await
            .unwrap()
            .unwrap();
    let mut reader = BufReader::new(socket);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert!(reader.read_line(&mut headers).await.unwrap() > 0);
    }
    let headers = headers.to_lowercase();
    let length: usize = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .unwrap()
        .parse()
        .unwrap();
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.unwrap();
    (
        reader.into_inner(),
        headers,
        serde_json::from_slice(&body).unwrap(),
    )
}

async fn reply(
    socket: &mut TcpStream,
    status: &str,
    extra_headers: &str,
    body: &Value,
) {
    let body = body.to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n{extra_headers}\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}

async fn serve_transcription_and_secret(server: &TcpListener) {
    let (mut socket, headers, body) = receive(server).await;
    assert!(headers.contains("x-amz-invocation-type: requestresponse"));
    assert_eq!(
        body,
        json!({"operation": "get_transcription", "recording_id": RECORDING})
    );
    let mut full = segments();
    for segment in full.as_array_mut().unwrap() {
        segment.as_object_mut().unwrap().extend(
            json!({
                "tokens":[10, 11], "temperature":0, "avg_logprob":-0.2,
                "compression_ratio":1.2, "no_speech_prob":0.1
            })
            .as_object()
            .unwrap()
            .clone(),
        );
    }
    reply(
        &mut socket,
        "200 OK",
        "",
        &json!({"operation": "get_transcription", "transcription": {
            "segments":full, "language":"en", "text":"Full transcription"
        }}),
    )
    .await;

    let (mut socket, headers, body) = receive(server).await;
    assert!(headers.contains("secretsmanager.getsecretvalue"));
    assert_eq!(body, json!({"SecretId": SECRET}));
    reply(
        &mut socket,
        "200 OK",
        "",
        &json!({"SecretString": "test-openai-key"}),
    )
    .await;
}

async fn receive_completion(
    server: &TcpListener,
    instructions: &str,
) -> TcpStream {
    let (socket, headers, body) = receive(server).await;
    assert!(headers.starts_with("post /chat/completions "));
    assert!(headers.contains("authorization: bearer test-openai-key"));
    assert_eq!(body["model"], "configured-model");
    assert_eq!(body["reasoning_effort"], "none");
    assert_eq!(
        body["messages"][0],
        json!({"role": "system", "content": instructions})
    );
    assert_eq!(body["messages"][1]["role"], "user");
    let input: Value =
        serde_json::from_str(body["messages"][1]["content"].as_str().unwrap())
            .unwrap();
    assert_eq!(
        input,
        json!({
            "transcription": segments(),
            "summarization_context": "previous summary context"
        })
    );
    let expected_schema: JsonSchema =
        serde_json::from_str(RESPONSE_JSON_SCHEMA).unwrap();
    assert_eq!(
        body["response_format"],
        json!({"type": "json_schema", "json_schema": expected_schema})
    );
    socket
}

#[tokio::test]
async fn preserves_openai_and_step_functions_contracts_and_waits_for_save() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", server.local_addr().unwrap());
    let app_context = context(&endpoint).await;
    let (save_started, save_received) = oneshot::channel();
    let (acknowledge, acknowledgement) = oneshot::channel();
    let receiver = tokio::spawn(async move {
        serve_transcription_and_secret(&server).await;
        let mut socket =
            receive_completion(&server, "override instructions").await;
        reply(
            &mut socket,
            "200 OK",
            "",
            &completion(&summary().to_string()),
        )
        .await;
        let (mut socket, headers, body) = receive(&server).await;
        assert!(headers.contains("x-amz-invocation-type: requestresponse"));
        assert_eq!(
            body,
            json!({
                "operation": "save_summary",
                "recording_id": RECORDING,
                "summary": summary()
            })
        );
        save_started.send(()).unwrap();
        acknowledgement.await.unwrap();
        reply(
            &mut socket,
            "200 OK",
            "",
            &json!({"operation": "save_summary"}),
        )
        .await;
    });
    let worker = tokio::spawn(async move {
        let mut input = request();
        input.summarization_instructions =
            Some("override instructions".into());
        summarize(&app_context, input, |key| openai_client(&endpoint, key))
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), save_received)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !worker.is_finished(),
        "success requires a persistence receipt"
    );
    acknowledge.send(()).unwrap();
    let response = worker.await.unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(response).unwrap(),
        json!({
            "transcription_context": "previous transcription context",
            "summarization_context": "new summary context"
        })
    );
    receiver.await.unwrap();
}

#[tokio::test]
async fn failed_persistence_fails_the_worker_with_the_existing_diagnostic() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", server.local_addr().unwrap());
    let receiver = tokio::spawn(async move {
        serve_transcription_and_secret(&server).await;
        let mut socket =
            receive_completion(&server, "configured system instructions")
                .await;
        reply(
            &mut socket,
            "200 OK",
            "",
            &completion(&summary().to_string()),
        )
        .await;
        let (mut socket, _, body) = receive(&server).await;
        assert_eq!(body["operation"], "save_summary");
        reply(
            &mut socket,
            "200 OK",
            "X-Amz-Function-Error: Unhandled\r\n",
            &json!({
                "errorType": "ServerError",
                "errorMessage": "Failed to update the summary in DynamoDB"
            }),
        )
        .await;
    });
    let error = summarize(&context(&endpoint).await, request(), |key| {
        openai_client(&endpoint, key)
    })
    .await
    .unwrap_err();
    let diagnostic = Diagnostic::from(error);
    assert_eq!(diagnostic.error_type, "ServerError");
    assert_eq!(
        diagnostic.error_message,
        "Failed to update the summary in DynamoDB"
    );
    receiver.await.unwrap();
}

#[tokio::test]
async fn failed_transcription_stops_before_fetching_secrets_or_calling_openai()
{
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", server.local_addr().unwrap());
    let receiver = tokio::spawn(async move {
        let (mut socket, _, body) = receive(&server).await;
        assert_eq!(body["operation"], "get_transcription");
        reply(
            &mut socket,
            "200 OK",
            "X-Amz-Function-Error: Unhandled\r\n",
            &json!({
                "errorType": "ItemNotFound",
                "errorMessage": "Transcription not found"
            }),
        )
        .await;
    });
    let error = handler(
        &context(&endpoint).await,
        LambdaEvent::new(request(), lambda_runtime::Context::default()),
    )
    .await
    .unwrap_err();
    assert_eq!(error.error_type, "ItemNotFound");
    assert_eq!(error.error_message, "Transcription not found");
    receiver.await.unwrap();
}

#[tokio::test]
async fn openai_rate_limits_and_invalid_summaries_never_reach_persistence() {
    for (status, body, error_type) in [
        (
            "429 Too Many Requests",
            json!({"error": {"message": "rate limited", "type": "rate_limit_error"}}),
            "RateLimitError",
        ),
        (
            "200 OK",
            completion("{\"title\":\"incomplete\"}"),
            "InvalidResponse",
        ),
    ] {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", server.local_addr().unwrap());
        let receiver = tokio::spawn(async move {
            serve_transcription_and_secret(&server).await;
            let mut socket =
                receive_completion(&server, "configured system instructions")
                    .await;
            reply(&mut socket, status, "", &body).await;
        });
        let error = summarize(&context(&endpoint).await, request(), |key| {
            openai_client(&endpoint, key)
        })
        .await
        .unwrap_err();
        assert_eq!(error.error_type, error_type);
        receiver.await.unwrap();
    }
}
