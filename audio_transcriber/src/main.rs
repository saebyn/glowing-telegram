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

    let args: Vec<String> = env::args().skip(1).collect();
    let Some((item_key, input_key, initial_prompt, language)) =
        parse_args(&args)
    else {
        eprintln!(
            "Usage: audio_transcriber <item_key> <input_key> [initial_prompt] <language>"
        );
        std::process::exit(1);
    };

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
        .get_transcription_metadata(item_key)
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
        initial_prompt: initial_prompt.to_owned(),
        language: language.to_owned(),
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
        input_key,
        options,
    )
    .await
    .expect("failed to run whisper");

    state
        .save_transcription(item_key, whisper_output)
        .await
        .expect("failed to persist transcription");
}

fn parse_args(args: &[String]) -> Option<(&str, &str, &str, &str)> {
    match args {
        [item, input, language] => Some((item, input, "", language)),
        [item, input, prompt, language] => {
            Some((item, input, prompt, language))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::parse_args;

    #[test]
    fn language_stays_last_with_or_without_a_prompt() {
        assert_eq!(
            parse_args(&["id", "audio", "fr"].map(String::from)),
            Some(("id", "audio", "", "fr"))
        );
        assert_eq!(
            parse_args(
                &["id", "audio", "prior speech", "fr"].map(String::from)
            ),
            Some(("id", "audio", "prior speech", "fr"))
        );
        assert!(parse_args(&["id", "audio"].map(String::from)).is_none());
    }
}
