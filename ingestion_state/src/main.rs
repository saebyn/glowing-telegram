//! The GT host implementation of the ingestion state interface.
//!
//! This direct-invocation Lambda owns the mapping between the shared
//! ingestion contract and GT's recording metadata in `DynamoDB`
//! and vector embeddings in PostgreSQL.

use aws_sdk_dynamodb::types::AttributeValue;
use gt_ingestion_state::{
    Request, Response, Silence, SummarizationOutput, Transcription,
    TranscriptionMetadata,
};
use lambda_runtime::{Diagnostic, Error, LambdaEvent, service_fn};
use serde::Deserialize;
use std::collections::HashMap;

mod embeddings;
mod video;
mod workflow;

#[derive(Debug, Deserialize)]
struct Config {
    metadata_table_name: String,
    streams_table_name: String,
    #[serde(flatten)]
    database: gt_postgres::PostgresConfig,
}

#[derive(Debug)]
struct AppContext {
    dynamodb: aws_sdk_dynamodb::Client,
    config: Config,
    aws_config: aws_config::SdkConfig,
    schema: tokio::sync::OnceCell<()>,
}

impl gt_app::ContextProvider<Config> for AppContext {
    async fn new(config: Config, aws_config: aws_config::SdkConfig) -> Self {
        Self {
            dynamodb: aws_sdk_dynamodb::Client::new(&aws_config),
            config,
            aws_config,
            schema: tokio::sync::OnceCell::new(),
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
        Request::GetRecordingPlaylists { recording_ids } => {
            let playlists =
                workflow::playlists(app_context, recording_ids).await?;
            Ok(Response::GetRecordingPlaylists { playlists })
        }
        Request::GetStreamIngestionSource { stream_id } => {
            let source = workflow::source(app_context, stream_id).await?;
            Ok(Response::GetStreamIngestionSource { source })
        }
        Request::SetRecordingCount { stream_id, count } => {
            workflow::set_count(app_context, stream_id, count).await?;
            Ok(Response::SetRecordingCount {})
        }
        Request::AssociateRecording {
            stream_id,
            recording_id,
        } => {
            workflow::associate(app_context, stream_id, recording_id).await?;
            Ok(Response::AssociateRecording {})
        }
        Request::GetRecordingIngestionInfo { recording_id } => {
            let info = workflow::info(app_context, recording_id).await?;
            Ok(Response::GetRecordingIngestionInfo { info })
        }
        Request::SetRecordingStartTime {
            recording_id,
            start_time,
        } => {
            workflow::set_start_time(app_context, recording_id, start_time)
                .await?;
            Ok(Response::SetRecordingStartTime {})
        }
        Request::GetEmbeddingInput { recording_id } => {
            let input = embeddings::input(app_context, recording_id).await?;
            Ok(Response::GetEmbeddingInput {
                input: Box::new(input),
            })
        }
        Request::SaveEmbeddings {
            recording_id,
            results,
        } => {
            embeddings::save(app_context, recording_id, results).await?;
            Ok(Response::SaveEmbeddings {})
        }
        Request::GetIngestionVersions { recording_id } => {
            let versions = video::versions(app_context, recording_id).await?;
            Ok(Response::GetIngestionVersions { versions })
        }
        Request::SaveVideoIngestionResults {
            recording_id,
            results,
        } => {
            video::save(app_context, recording_id, *results).await?;
            Ok(Response::SaveVideoIngestionResults {})
        }
        Request::GetTranscriptionMetadata { recording_id } => {
            let item = recording(app_context, recording_id).await?;
            Ok(Response::GetTranscriptionMetadata {
                metadata: timing(&item),
            })
        }
        Request::GetTranscription { recording_id } => {
            let mut item = recording(app_context, recording_id).await?;
            let value = item.remove("transcription").ok_or(ErrorResponse(
                "ItemNotFound",
                "Transcription not found",
            ))?;
            if !value.as_m().is_ok_and(|map| map.contains_key("segments")) {
                return Err(ErrorResponse(
                    "InvalidInput",
                    "Invalid transcription format",
                ));
            }
            let transcription = serde_dynamo::from_attribute_value(value)
                .map_err(|_| {
                    ErrorResponse("InvalidInput", "Invalid transcription")
                })?;
            Ok(Response::GetTranscription { transcription })
        }
        Request::SaveTranscription {
            recording_id,
            transcription,
        } => {
            save_transcription(app_context, recording_id, transcription)
                .await?;
            Ok(Response::SaveTranscription {})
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

async fn recording(
    app_context: &AppContext,
    recording_id: String,
) -> Result<HashMap<String, AttributeValue>, ErrorResponse> {
    app_context
        .dynamodb
        .get_item()
        .table_name(&app_context.config.metadata_table_name)
        .key("key", AttributeValue::S(recording_id))
        .send()
        .await
        .or(Err(ErrorResponse("ItemNotFound", "Video clip not found")))?
        .item
        .ok_or(ErrorResponse("ItemNotFound", "Video clip not found"))
}

fn recording_duration(item: &HashMap<String, AttributeValue>) -> Option<f64> {
    item.get("metadata")
        .and_then(|v| v.as_m().ok())
        .and_then(|m| m.get("format")?.as_m().ok())
        .and_then(|m| m.get("duration")?.as_n().ok()?.parse().ok())
}

// A bad duration must not discard usable silence intervals, or vice versa.
fn timing(item: &HashMap<String, AttributeValue>) -> TranscriptionMetadata {
    let duration = recording_duration(item);
    let silence = item
        .get("silence")
        .and_then(|v| v.as_l().ok())
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let map = v.as_m().ok()?;
            Some((
                map.get("start")?.as_n().ok()?,
                map.get("end")?.as_n().ok()?,
            ))
        })
        .map(|(start, end)| {
            Ok(Silence {
                start: Some(start.parse()?),
                end: Some(end.parse()?),
            })
        })
        .collect::<Result<Vec<_>, std::num::ParseFloatError>>()
        .unwrap_or_default();
    TranscriptionMetadata { silence, duration }
}

async fn save_transcription(
    app_context: &AppContext,
    recording_id: String,
    transcription: Transcription,
) -> Result<(), ErrorResponse> {
    let value: AttributeValue =
        serde_dynamo::to_attribute_value(transcription).map_err(|_| {
            ErrorResponse("InvalidInput", "Invalid transcription")
        })?;
    app_context
        .dynamodb
        .update_item()
        .table_name(&app_context.config.metadata_table_name)
        .key("key", AttributeValue::S(recording_id))
        .update_expression("SET transcription = :t")
        .expression_attribute_values(":t", value)
        .send()
        .await
        .map_err(|err| {
            tracing::error!(?err, "Failed to persist transcription");
            ErrorResponse("ServerError", "Failed to persist transcription")
        })?;
    Ok(())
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
