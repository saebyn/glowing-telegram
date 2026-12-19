//! The GT host implementation of the ingestion state interface.
//!
//! This direct-invocation Lambda owns the mapping between the shared
//! ingestion contract and GT's existing recording metadata in DynamoDB.

use aws_sdk_dynamodb::types::AttributeValue;
use gt_ingestion_state::{
    Request, Response, SummarizationOutput, TranscriptionSegment,
};
use lambda_runtime::{Diagnostic, Error, LambdaEvent, service_fn};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Config {
    metadata_table_name: String,
}

#[derive(Debug)]
struct AppContext {
    dynamodb: aws_sdk_dynamodb::Client,
    config: Config,
}

impl gt_app::ContextProvider<Config> for AppContext {
    async fn new(config: Config, aws_config: aws_config::SdkConfig) -> Self {
        Self {
            dynamodb: aws_sdk_dynamodb::Client::new(&aws_config),
            config,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ErrorResponse(&'static str, &'static str);

impl From<ErrorResponse> for Diagnostic {
    fn from(error: ErrorResponse) -> Self {
        Self {
            error_type: error.0.to_string(),
            error_message: error.1.to_string(),
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let app_context = &gt_app::create_app_context().await?;

    lambda_runtime::run(service_fn(
        move |event: LambdaEvent<Request>| async move {
            handler(app_context, event).await
        },
    ))
    .await
}

async fn handler(
    app_context: &AppContext,
    event: LambdaEvent<Request>,
) -> Result<Response, ErrorResponse> {
    match event.payload {
        Request::GetTranscription { recording_id } => {
            let segments =
                retrieve_transcription(app_context, recording_id).await?;
            Ok(Response::GetTranscription { segments })
        }
        Request::SaveSummary {
            recording_id,
            summary,
        } => {
            save_summary(app_context, recording_id, summary).await?;
            Ok(Response::SaveSummary {})
        }
    }
}

async fn retrieve_transcription(
    app_context: &AppContext,
    recording_id: String,
) -> Result<Vec<TranscriptionSegment>, ErrorResponse> {
    let video_clip_record = app_context
        .dynamodb
        .get_item()
        .table_name(&app_context.config.metadata_table_name)
        .key("key", AttributeValue::S(recording_id))
        .send()
        .await
        .or(Err(ErrorResponse("ItemNotFound", "Video clip not found")))?
        .item
        .ok_or(ErrorResponse("ItemNotFound", "Video clip not found"))?;

    let transcription = video_clip_record
        .get("transcription")
        .ok_or(ErrorResponse("ItemNotFound", "Transcription not found"))?;

    let transcription_segments = transcription
        .as_m()
        .map_err(|_| {
            ErrorResponse("InvalidInput", "Invalid transcription format")
        })?
        .get("segments")
        .ok_or(ErrorResponse(
            "InvalidInput",
            "Invalid transcription format",
        ))?
        .clone();

    serde_dynamo::from_attribute_value(transcription_segments)
        .or(Err(ErrorResponse("InvalidInput", "Invalid transcription")))
}

async fn save_summary(
    app_context: &AppContext,
    recording_id: String,
    summary: SummarizationOutput,
) -> Result<(), ErrorResponse> {
    // Preserve the conversion used by summarize_transcription, including
    // DynamoDB lists for keywords and the nested highlight/error maps.
    let summary = serde_json::to_value(summary).or(Err(ErrorResponse(
        "InvalidResponse",
        "Invalid response from OpenAI",
    )))?;
    let summary = types::utils::convert_json_to_attribute_value(summary);

    app_context
        .dynamodb
        .update_item()
        .table_name(&app_context.config.metadata_table_name)
        .key("key", AttributeValue::S(recording_id))
        .update_expression("SET #summary = :summary")
        .expression_attribute_names("#summary", "summary")
        .expression_attribute_values(":summary", summary)
        .send()
        .await
        .inspect_err(|err| {
            tracing::error!(
                "Failed to update the summary in DynamoDB: {:?}",
                err
            );
        })
        .or(Err(ErrorResponse(
            "ServerError",
            "Failed to update the summary in DynamoDB",
        )))?;

    Ok(())
}

#[cfg(test)]
mod tests;
