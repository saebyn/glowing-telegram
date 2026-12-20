use super::*;
use axum::{Json, Router, body::Bytes, routing::post};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

fn source(summary: &Value, previous: &Value) -> Sources {
    serde_json::from_value(json!({
        "transcription_text":"spoken", "summary":summary, "existing":previous
    }))
    .unwrap()
}

#[test]
fn selects_only_changed_nonempty_text() {
    let prior = json!({"transcription":"spoken","summary":"topic"});
    assert_eq!(
        changed_sources(source(&json!({"title":"topic"}), &prior)),
        (None, None)
    );
    assert_eq!(
        changed_sources(source(
            &json!({"title":"new","summary_main_discussion":"topic"}),
            &prior
        )),
        (None, None)
    );
    assert_eq!(
        changed_sources(source(
            &json!({"title":"new","summary_main_discussion":""}),
            &prior
        )),
        (None, None)
    );
    assert_eq!(changed_sources(source(&Value::Null, &prior)), (None, None));
    assert_eq!(
        changed_sources(source(
            &json!({"title":"topic"}),
            &json!({"transcription":"old","summary":"topic"})
        )),
        (Some("spoken".into()), None)
    );
    assert_eq!(
        changed_sources(source(&json!({"title":"topic"}), &json!({}))),
        (Some("spoken".into()), Some("topic".into()))
    );
}

// Use real SDK serialization against a loopback endpoint for all three APIs.
async fn run_worker(
    existing: Value,
    receipt: &'static str,
    success: bool,
) -> Vec<Value> {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&calls);
    let router = Router::new().fallback(post(move |body:Bytes| {
        let log = Arc::clone(&log);
        let existing = existing.clone();
        async move {
            let request:Value = serde_json::from_slice(&body).unwrap();
            log.lock().unwrap().push(request.clone());
            Json(match request["operation"].as_str() {
                Some("get_embedding_input") => json!({"operation":"get_embedding_input","input":{
                    "transcription_text":"spoken","summary":{"title":"fallback","summary_main_discussion":"topic"},"existing":existing
                }}),
                Some("save_embeddings") => json!({"operation":receipt}),
                _ if request.get("SecretId").is_some() => json!({"SecretString":"test"}),
                _ => json!({"object":"list","model":"text-embedding-3-small",
                    "data":[{"object":"embedding","index":0,"embedding":[0.25,0.5]}],
                    "usage":{"prompt_tokens":1,"total_tokens":1}})
            })
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let task =
        tokio::spawn(
            async move { axum::serve(listener, router).await.unwrap() },
        );
    let config = Config {
        ingestion_state_function_arn: "ingestion".into(),
        openai_secret_arn: "openai".into(),
        openai_model: None,
        openai_base_url: Some(endpoint.clone()),
        aws_endpoint_url: Some(endpoint.clone()),
    };
    let sdk_config = aws_config::defaults(BehaviorVersion::latest())
        .region(aws_config::Region::new("us-east-1"))
        .credentials_provider(aws_sdk_lambda::config::Credentials::new(
            "test", "test", None, None, "test",
        ))
        .endpoint_url(endpoint)
        .load()
        .await;
    let result = process_with_config("r", &config, &sdk_config).await;
    task.abort();
    assert_eq!(result.is_ok(), success, "{result:?}");
    calls.lock().unwrap().clone()
}

#[tokio::test]
async fn skips_unchanged_and_submits_only_changed_summary() {
    let calls = run_worker(
        json!({"transcription":"spoken","summary":"topic"}),
        "save_embeddings",
        true,
    )
    .await;
    assert_eq!(calls.len(), 1);
    let calls = run_worker(
        json!({"transcription":"spoken","summary":"old"}),
        "save_embeddings",
        true,
    )
    .await;
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[2]["input"], "topic");
    assert_eq!(
        calls[3],
        json!({"operation":"save_embeddings","recording_id":"r",
        "results":{"summary":{"content":"topic","vector":[0.25,0.5]}}})
    );
}

#[tokio::test]
async fn both_vectors_share_one_save_and_require_a_matching_receipt() {
    let calls = run_worker(json!({}), "save_summary", false).await;
    assert_eq!(calls.len(), 5);
    assert_eq!(calls[4]["results"]["transcription"]["content"], "spoken");
    assert_eq!(calls[4]["results"]["summary"]["content"], "topic");
}
