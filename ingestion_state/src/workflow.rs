use super::{AppContext, AttributeValue, ErrorResponse};
use gt_ingestion_state::{RecordingIngestionInfo, StreamIngestionSource};

fn storage_error(err: impl std::fmt::Debug) -> ErrorResponse {
    tracing::error!(?err, "Workflow state operation failed");
    ErrorResponse("ServerError", "Workflow state operation failed")
}

pub async fn source(
    ctx: &AppContext,
    stream_id: String,
) -> Result<StreamIngestionSource, ErrorResponse> {
    let item = ctx
        .dynamodb
        .get_item()
        .table_name(&ctx.config.streams_table_name)
        .key("id", AttributeValue::S(stream_id))
        .projection_expression("#prefix")
        .expression_attribute_names("#prefix", "prefix")
        .send()
        .await
        .map_err(storage_error)?
        .item
        .ok_or(ErrorResponse("ItemNotFound", "Stream not found"))?;
    let prefix = item
        .get("prefix")
        .and_then(|p| p.as_s().ok())
        .cloned()
        .ok_or(ErrorResponse("InvalidInput", "Missing stream prefix"))?;
    Ok(StreamIngestionSource { prefix })
}

pub async fn info(
    ctx: &AppContext,
    recording_id: String,
) -> Result<RecordingIngestionInfo, ErrorResponse> {
    let item = ctx
        .dynamodb
        .get_item()
        .table_name(&ctx.config.metadata_table_name)
        .key("key", AttributeValue::S(recording_id))
        .consistent_read(true)
        .projection_expression("#audio, #metadata.#format.#duration")
        .expression_attribute_names("#audio", "audio")
        .expression_attribute_names("#metadata", "metadata")
        .expression_attribute_names("#format", "format")
        .expression_attribute_names("#duration", "duration")
        .send()
        .await
        .map_err(storage_error)?
        .item
        .ok_or(ErrorResponse("ItemNotFound", "Recording not found"))?;
    let audio_key = item
        .get("audio")
        .and_then(|v| v.as_s().ok())
        .cloned()
        .ok_or(ErrorResponse("InvalidInput", "Missing recording audio key"))?;
    let duration = super::recording_duration(&item)
        .filter(|v| v.is_finite())
        .ok_or(ErrorResponse(
            "InvalidInput",
            "Missing or invalid recording duration",
        ))?;
    Ok(RecordingIngestionInfo {
        audio_key,
        duration,
    })
}

async fn update(
    ctx: &AppContext,
    table: &str,
    key: (&str, String),
    field: &str,
    value: AttributeValue,
) -> Result<(), ErrorResponse> {
    ctx.dynamodb
        .update_item()
        .table_name(table)
        .key(key.0, AttributeValue::S(key.1))
        .update_expression("SET #field = :value")
        .expression_attribute_names("#field", field)
        .expression_attribute_values(":value", value)
        .send()
        .await
        .map_err(storage_error)?;
    Ok(())
}

pub async fn set_count(
    ctx: &AppContext,
    stream_id: String,
    count: u64,
) -> Result<(), ErrorResponse> {
    update(
        ctx,
        &ctx.config.streams_table_name,
        ("id", stream_id),
        "video_clip_count",
        AttributeValue::N(count.to_string()),
    )
    .await
}

pub async fn associate(
    ctx: &AppContext,
    stream_id: String,
    recording_id: String,
) -> Result<(), ErrorResponse> {
    update(
        ctx,
        &ctx.config.metadata_table_name,
        ("key", recording_id),
        "stream_id",
        AttributeValue::S(stream_id),
    )
    .await
}

pub async fn set_start_time(
    ctx: &AppContext,
    recording_id: String,
    start_time: f64,
) -> Result<(), ErrorResponse> {
    update(
        ctx,
        &ctx.config.metadata_table_name,
        ("key", recording_id),
        "start_time",
        AttributeValue::N(start_time.to_string()),
    )
    .await
}
