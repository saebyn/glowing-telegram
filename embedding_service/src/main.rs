use aws_config::{BehaviorVersion, meta::region::RegionProviderChain};
use figment::{Figment, providers::Env};
use gt_ingestion_state::{
    Client as StateClient, Embedding as Generated, EmbeddingInput as Sources,
    EmbeddingResults, EmbeddingSummary,
};
use openai_dive::v1::api::Client;
use openai_dive::v1::models::EmbeddingModel;
use openai_dive::v1::resources::embedding::{
    Embedding, EmbeddingEncodingFormat, EmbeddingInput, EmbeddingOutput,
    EmbeddingParametersBuilder,
};
use serde::Deserialize;
use std::env;

#[cfg(test)]
mod tests;

#[derive(Deserialize, Debug, Clone)]
struct Config {
    ingestion_state_function_arn: String,
    openai_secret_arn: String,
    openai_model: Option<EmbeddingModel>,
    openai_base_url: Option<String>,
    aws_endpoint_url: Option<String>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tracing_subscriber::fmt::init();
    let args: Vec<_> = env::args().collect();
    if args.len() != 3 || args[1] != "process" {
        return Err("Usage: embedding_service process <video_key>".into());
    }
    let recording_id = &args[2];
    let config: Config = Figment::new().merge(Env::raw()).extract()?;
    let region_provider =
        RegionProviderChain::default_provider().or_else("us-east-1");
    let mut aws_config_builder =
        aws_config::defaults(BehaviorVersion::latest())
            .region(region_provider);

    if let Some(endpoint) = &config.aws_endpoint_url {
        tracing::info!("Using custom AWS endpoint: {}", endpoint);
        aws_config_builder = aws_config_builder.endpoint_url(endpoint);
    }

    let sdk_config = aws_config_builder.load().await;

    process_with_config(recording_id, &config, &sdk_config).await
}

async fn process_with_config(
    recording_id: &str,
    config: &Config,
    sdk_config: &aws_config::SdkConfig,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = StateClient::new(
        aws_sdk_lambda::Client::new(sdk_config),
        &config.ingestion_state_function_arn,
    );
    let input = state.get_embedding_input(recording_id).await?;
    let (transcription, summary) = changed_sources(input);
    if transcription.is_none() && summary.is_none() {
        tracing::info!("No changed embedding sources for {recording_id}");
        return Ok(());
    }
    let client = get_openai_client(config, sdk_config).await?;
    let results = EmbeddingResults {
        transcription: generate_if_changed(&client, transcription, config)
            .await?,
        summary: generate_if_changed(&client, summary, config).await?,
    };
    state.save_embeddings(recording_id, results).await?;
    Ok(())
}

fn changed_sources(input: Sources) -> (Option<String>, Option<String>) {
    let summary = input.summary.and_then(|s| match s {
        EmbeddingSummary::Complete(summary) => {
            Some(summary.summary_main_discussion)
        }
        EmbeddingSummary::Partial {
            summary_main_discussion,
            title,
        } => summary_main_discussion.or(title),
    });
    (
        Some(input.transcription_text).filter(|s| {
            !s.is_empty() && Some(s) != input.existing.transcription.as_ref()
        }),
        summary.filter(|s| {
            !s.is_empty() && Some(s) != input.existing.summary.as_ref()
        }),
    )
}

async fn get_openai_client(
    config: &Config,
    sdk_config: &aws_config::SdkConfig,
) -> Result<Client, Box<dyn std::error::Error + Send + Sync>> {
    let secrets_client = aws_sdk_secretsmanager::Client::new(sdk_config);

    tracing::debug!(
        "Attempting to retrieve OpenAI secret: {}",
        config.openai_secret_arn
    );
    let secret_response = secrets_client
        .get_secret_value()
        .secret_id(&config.openai_secret_arn)
        .send()
        .await
        .map_err(|e| {
            tracing::error!(
                "Failed to get secret from AWS Secrets Manager: {:?}",
                e
            );
            e
        })?;

    let api_key = secret_response
        .secret_string()
        .ok_or("No secret string found")?;
    tracing::debug!(
        "Successfully retrieved OpenAI API key from secrets manager"
    );

    let mut client = Client::new(api_key.to_string());

    if let Some(base_url) = &config.openai_base_url {
        tracing::info!("Using custom OpenAI base URL: {}", base_url);
        client.base_url.clone_from(base_url);
    }

    Ok(client)
}

async fn generate_if_changed(
    client: &Client,
    text: Option<String>,
    config: &Config,
) -> Result<Option<Generated>, Box<dyn std::error::Error + Send + Sync>> {
    let Some(content) = text else { return Ok(None) };
    let parameters = EmbeddingParametersBuilder::default()
        .model(
            config
                .openai_model
                .as_ref()
                .unwrap_or(&EmbeddingModel::TextEmbedding3Small)
                .to_string(),
        )
        .input(EmbeddingInput::String(content.clone()))
        .encoding_format(EmbeddingEncodingFormat::Float)
        .build()?;

    let response = client.embeddings().create(parameters).await?;
    if let Some(Embedding {
        embedding: EmbeddingOutput::Float(embedding),
        index: _,
        object: _,
    }) = response.data.first()
    {
        let f32_embedding: Vec<f32> =
            embedding.iter().map(|&x| x as f32).collect();
        Ok(Some(Generated {
            content,
            vector: f32_embedding,
        }))
    } else {
        Err("No embedding data returned".into())
    }
}
