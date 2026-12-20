use serde::Deserialize;
use std::time::Duration;

/// Configuration for integration tests
#[derive(Debug, Deserialize, Clone)]
pub struct TestConfig {
    /// How long to wait for LocalStack services to be ready
    pub localstack_startup_timeout: Duration,

    /// Container build timeout
    pub container_build_timeout: Duration,

    /// Container run timeout
    pub container_run_timeout: Duration,

    /// Test bucket name
    pub test_bucket: String,

    /// Whether to cleanup resources after test
    pub cleanup_after_test: bool,

    /// Whether to keep containers running for debugging
    pub keep_containers_for_debug: bool,

    /// Docker image name for the audio transcriber
    pub image_name: String,
}

impl Default for TestConfig {
    fn default() -> Self {
        Self {
            localstack_startup_timeout: Duration::from_secs(30),
            container_build_timeout: Duration::from_secs(600), // 10 minutes
            container_run_timeout: Duration::from_secs(300),   // 5 minutes
            test_bucket: "test-input-bucket".to_string(),
            cleanup_after_test: true,
            keep_containers_for_debug: false,
            image_name: "159222827421.dkr.ecr.us-west-2.amazonaws.com/glowing-telegram/audio-transcription:latest".to_string(),
        }
    }
}

impl TestConfig {
    /// Load configuration from environment variables with defaults
    pub fn from_env() -> Self {
        let mut config = Self::default();

        if let Ok(val) = std::env::var("TEST_LOCALSTACK_TIMEOUT") {
            if let Ok(seconds) = val.parse::<u64>() {
                config.localstack_startup_timeout =
                    Duration::from_secs(seconds);
            }
        }

        if let Ok(val) = std::env::var("TEST_BUILD_TIMEOUT") {
            if let Ok(seconds) = val.parse::<u64>() {
                config.container_build_timeout = Duration::from_secs(seconds);
            }
        }

        if let Ok(val) = std::env::var("TEST_RUN_TIMEOUT") {
            if let Ok(seconds) = val.parse::<u64>() {
                config.container_run_timeout = Duration::from_secs(seconds);
            }
        }

        if let Ok(val) = std::env::var("TEST_BUCKET") {
            config.test_bucket = val;
        }

        if let Ok(val) = std::env::var("TEST_CLEANUP") {
            config.cleanup_after_test = val.to_lowercase() != "false";
        }

        if let Ok(val) = std::env::var("TEST_KEEP_CONTAINERS") {
            config.keep_containers_for_debug = val.to_lowercase() == "true";
        }

        if let Ok(val) = std::env::var("TEST_IMAGE_NAME") {
            config.image_name = val;
        }

        config
    }
}
