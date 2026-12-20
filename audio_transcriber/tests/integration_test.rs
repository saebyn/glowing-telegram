use axum::{Json, Router, routing::post};
use gt_ingestion_state::{Request, Response, TranscriptionMetadata};
use std::fs;
use std::path::Path;
use std::process::Stdio;
use testcontainers::{ImageExt, runners::AsyncRunner};
use testcontainers_modules::localstack::LocalStack;
use tokio::process::Command;
use tokio::time::timeout;

mod test_config;
use test_config::TestConfig;

/// Integration test using real audio fixture file
#[tokio::test]
#[ignore]
async fn test_audio_transcriber_with_real_audio() {
    let config = TestConfig::from_env();

    println!("🚀 Starting audio_transcriber real audio integration test");
    println!("📋 Test configuration: {:?}", config);

    // Check if fixture file exists
    let fixture_path = "tests/fixtures/test_speech.wav";
    if !Path::new(fixture_path).exists() {
        panic!(
            "❌ Fixture file not found: {}\n\
            Please record the audio file as described in tests/fixtures/README.md",
            fixture_path
        );
    }

    // Start LocalStack container with timeout
    println!("🐳 Starting LocalStack container...");
    let localstack = timeout(
        config.localstack_startup_timeout,
        LocalStack::default().with_env_var("SERVICES", "s3").start(),
    )
    .await
    .expect("LocalStack startup timed out")
    .expect("Failed to start LocalStack container");

    let localstack_port = localstack
        .get_host_port_ipv4(4566)
        .await
        .expect("Failed to get LocalStack port");

    println!("✅ LocalStack started on port {}", localstack_port);

    // Set up AWS clients for LocalStack
    let endpoint_url = format!("http://localhost:{}", localstack_port);
    let s3_client = aws_sdk_s3::Client::from_conf(
        aws_sdk_s3::Config::builder()
            .behavior_version_latest()
            .force_path_style(true)
            .endpoint_url(&endpoint_url)
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                "test", "test", None, None, "test",
            ))
            .build(),
    );

    // Test identifiers
    let test_item_key =
        format!("test-real-audio-{}", chrono::Utc::now().timestamp());
    let test_audio_key =
        format!("real-test-audio-{}.wav", chrono::Utc::now().timestamp());

    println!("🗄️ Setting up test infrastructure...");

    // Create S3 bucket
    s3_client
        .create_bucket()
        .bucket(&config.test_bucket)
        .send()
        .await
        .expect("Failed to create S3 bucket");
    println!("✅ Created S3 bucket: {}", config.test_bucket);

    // Upload real audio fixture file
    println!("📁 Loading audio fixture: {}", fixture_path);
    let audio_content =
        fs::read(fixture_path).expect("Failed to read audio fixture file");

    s3_client
        .put_object()
        .bucket(&config.test_bucket)
        .key(&test_audio_key)
        .body(audio_content.into())
        .content_type("audio/wav")
        .send()
        .await
        .expect("Failed to upload real audio file");
    println!("✅ Uploaded real audio file: {}", test_audio_key);

    // The container uses real Whisper and S3 with a local Lambda Invoke endpoint.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let state_url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let router = Router::new().route(
        "/2015-03-31/functions/state/invocations",
        post(move |body: axum::body::Bytes| {
            let request: Request = serde_json::from_slice(&body).unwrap();
            let tx = tx.clone();
            async move {
                let reply = match &request {
                    Request::GetTranscriptionMetadata { .. } => {
                        Response::GetTranscriptionMetadata {
                            metadata: TranscriptionMetadata::default(),
                        }
                    }
                    Request::SaveTranscription { .. } => {
                        Response::SaveTranscription {}
                    }
                    _ => panic!("unexpected state operation"),
                };
                tx.send(request).await.unwrap();
                Json(reply)
            }
        }),
    );
    let server =
        tokio::spawn(
            async move { axum::serve(listener, router).await.unwrap() },
        );

    // Run the container with real audio
    println!("🏃 Running audio_transcriber container with real audio...");
    let run_result = timeout(
        config.container_run_timeout,
        run_real_audio_transcriber_container(
            &config,
            &endpoint_url,
            &config.test_bucket,
            &state_url,
            &test_item_key,
            &test_audio_key,
        ),
    )
    .await;

    let container_output = match run_result {
        Ok(Ok(output)) => {
            println!("✅ Container completed successfully");
            output
        }
        Ok(Err(e)) => panic!("❌ Container run failed: {}", e),
        Err(_) => panic!(
            "❌ Container run timed out after {:?}",
            config.container_run_timeout
        ),
    };

    // Verify results with expected content
    println!("🔍 Verifying real audio transcription results...");
    server.abort();
    assert_eq!(
        rx.try_recv().unwrap(),
        Request::GetTranscriptionMetadata {
            recording_id: test_item_key.clone()
        }
    );
    let Request::SaveTranscription {
        recording_id,
        transcription,
    } = rx.try_recv().unwrap()
    else {
        panic!("expected save")
    };
    assert_eq!(recording_id, test_item_key);
    assert_eq!(transcription.language, "en");
    assert!(!transcription.segments.is_empty());
    let text = transcription.text.to_lowercase();
    let phrases = [
        "test recording",
        "audio transcriber",
        "quick brown fox",
        "lazy dog",
        "testing",
    ];
    assert!(
        phrases
            .iter()
            .filter(|phrase| text.contains(**phrase))
            .count()
            >= 3,
        "unexpected transcription: {text}"
    );
    assert!(container_output.contains("Processing"));

    println!("🎉 Real audio integration test completed successfully!");

    if config.keep_containers_for_debug {
        println!(
            "🐛 Keeping containers running for debugging (TEST_KEEP_CONTAINERS=true)"
        );
        println!("   LocalStack endpoint: {}", endpoint_url);
        println!("   Press Ctrl+C to stop the test and clean up containers");
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to listen for ctrl+c");
    }
}

async fn run_real_audio_transcriber_container(
    config: &TestConfig,
    endpoint_url: &str,
    bucket: &str,
    state_url: &str,
    item_key: &str,
    audio_key: &str,
) -> Result<String, String> {
    let container_name = format!(
        "test-real-audio-transcriber-{}",
        chrono::Utc::now().timestamp()
    );

    let output = Command::new("docker")
        .args(&[
            "run",
            "--rm",
            "--name",
            &container_name,
            "--network",
            "host", // Use host network to access LocalStack
            "-e",
            &format!("INPUT_BUCKET={}", bucket),
            "-e",
            "INGESTION_STATE_FUNCTION_ARN=state",
            "-e",
            &format!("AWS_ENDPOINT_URL_LAMBDA={state_url}"),
            "-e",
            &format!("AWS_ENDPOINT_URL_S3={}", endpoint_url),
            "-e",
            "DEVICE=cpu", // Use CPU for testing
            "-e",
            "AWS_ACCESS_KEY_ID=test",
            "-e",
            "AWS_SECRET_ACCESS_KEY=test",
            "-e",
            "AWS_REGION=us-east-1",
            "-e",
            "RUST_LOG=info", // Enable logging
            &config.image_name,
            item_key,
            audio_key,
            "",   // No initial prompt for real audio test
            "en", // English language
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| format!("Failed to execute docker run: {}", e))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    println!("📋 Container stdout:\n{}", stdout);
    if !stderr.is_empty() {
        println!("📋 Container stderr:\n{}", stderr);
    }

    if !output.status.success() {
        return Err(format!(
            "Container failed with exit code {}\nSTDOUT:\n{}\nSTDERR:\n{}",
            output.status.code().unwrap_or(-1),
            stdout,
            stderr
        ));
    }

    Ok(stdout.to_string())
}
