use aws_config::{BehaviorVersion, meta::region::RegionProviderChain};
use figment::{Figment, providers::Env};
use gt_ingestion_state::{Client, TranscriptionMetadata};
use serde::Deserialize;
use std::env;

pub mod whisper;

use whisper::{WhisperModel, WhisperOptions};

#[derive(Deserialize, Debug, Clone)]
struct Config {
    input_bucket: String,

    ingestion_state_function_arn: String,

    aws_endpoint_url: Option<String>,

    device: Option<String>,
}

fn load_config() -> Result<Config, figment::Error> {
    let figment = Figment::new().merge(Env::raw());

    figment.extract()
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    // Read configuration from environment variables with figment
    let config = load_config().expect("failed to load config");

    // Parse command line arguments
    let args: Vec<String> = env::args().collect();

    if args.len() != 5 {
        eprintln!(
            "Usage: audio_transcriber <item_key> <input_key> <initial_prompt> <language>",
        );
        std::process::exit(1);
    }

    let item_key = args[1].clone();
    let input_key = args[2].clone();
    let initial_prompt = args[3].clone();
    let language = args[4].clone();

    tracing::info!("Processing audio with key: {}", input_key);

    // Load AWS configuration
    let region_provider =
        RegionProviderChain::default_provider().or_else("us-east-1");
    let aws_config_builder = aws_config::defaults(BehaviorVersion::latest())
        .region(region_provider);

    let aws_config_builder = if let Some(endpoint) = &config.aws_endpoint_url {
        tracing::info!("Using custom AWS endpoint: {}", endpoint);
        aws_config_builder.endpoint_url(endpoint)
    } else {
        aws_config_builder
    };

    let aws_config = aws_config_builder.load().await;

    // Create clients
    let s3_config = aws_sdk_s3::config::Builder::from(&aws_config)
        .force_path_style(true)
        .build();
    let s3 = aws_sdk_s3::Client::from_conf(s3_config);
    let state = Client::new(
        aws_sdk_lambda::Client::new(&aws_config),
        config.ingestion_state_function_arn,
    );
    let metadata = state
        .get_transcription_metadata(&item_key)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "Transcribing without timing metadata");
            TranscriptionMetadata::default()
        });

    // Convert silence to clip timestamps
    let clip_timestamps = whisper::convert_silence_to_clip_timestamps(
        &metadata.silence,
        metadata.duration,
    );
    tracing::info!("Using clip_timestamps: {}", clip_timestamps);

    let options = WhisperOptions {
        model: WhisperModel::Turbo,
        model_dir: "/model/".to_string(),
        initial_prompt,
        language,
        clip_timestamps,
        verbose: false,
        device: match config.device {
            Some(device) => match device.as_str() {
                "cpu" => whisper::Device::CPU,
                "cuda" => whisper::Device::GPU,
                _ => {
                    tracing::warn!(
                        "Unknown device '{}', defaulting to CPU",
                        device
                    );
                    whisper::Device::CPU
                }
            },
            None => whisper::Device::GPU, // Default to CUDA if not specified for backwards compatibility
        },
    };

    // capture output
    let whisper_output = whisper::run_whisper_on_s3_object(
        &s3,
        &config.input_bucket,
        &input_key,
        options,
    )
    .await
    .expect("failed to run whisper");

    state
        .save_transcription(&item_key, whisper_output)
        .await
        .expect("failed to persist transcription");
}
