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

pub async fn playlists(
    ctx: &AppContext,
    ids: Vec<String>,
) -> Result<Vec<gt_ingestion_state::RecordingPlaylist>, ErrorResponse> {
    use aws_sdk_dynamodb::types::KeysAndAttributes;
    use std::collections::{HashMap, HashSet};

    let table = &ctx.config.metadata_table_name;
    let mut missing: HashSet<_> = ids.iter().collect();
    if ids.is_empty()
        || missing.len() != ids.len()
        || ids.iter().any(String::is_empty)
    {
        return Err(ErrorResponse(
            "InvalidInput",
            "Expected unique recording IDs",
        ));
    }
    let mut playlists = Vec::with_capacity(ids.len());
    // BatchGetItem accepts up to 100 keys and may return only a subset.
    for chunk in ids.chunks(100) {
        let keys = chunk
            .iter()
            .map(|id| {
                HashMap::from([("key".into(), AttributeValue::S(id.clone()))])
            })
            .collect();
        let request = KeysAndAttributes::builder()
            .set_keys(Some(keys))
            .consistent_read(true)
            .projection_expression("#key, hls_playlist")
            .expression_attribute_names("#key", "key")
            .build()
            .map_err(storage_error)?;
        let mut pending = Some(HashMap::from([(table.clone(), request)]));
        for attempt in 0..=4 {
            let mut batch = ctx
                .dynamodb
                .batch_get_item()
                .set_request_items(pending.take())
                .send()
                .await
                .map_err(storage_error)?;
            let items = batch
                .responses
                .as_mut()
                .and_then(|r| r.remove(table))
                .unwrap_or_default();
            for item in items {
                let field = |name: &str| {
                    item.get(name)
                        .and_then(|v| v.as_s().ok())
                        .filter(|v| !v.is_empty())
                        .cloned()
                        .ok_or(ErrorResponse(
                            "InvalidInput",
                            "Missing recording playlist metadata",
                        ))
                };
                let recording_id = field("key")?;
                if !missing.remove(&recording_id) {
                    return Err(ErrorResponse(
                        "InvalidInput",
                        "Unexpected recording ID",
                    ));
                }
                playlists.push(gt_ingestion_state::RecordingPlaylist {
                    recording_id,
                    playlist_key: field("hls_playlist")?,
                });
            }
            pending = batch.unprocessed_keys.filter(|keys| !keys.is_empty());
            if pending.is_none() {
                break;
            }
            if attempt == 4 {
                return Err(ErrorResponse(
                    "ServerError",
                    "Unprocessed recording playlist keys",
                ));
            }
            tokio::time::sleep(std::time::Duration::from_millis(
                50 << attempt,
            ))
            .await;
        }
    }
    if !missing.is_empty() {
        return Err(ErrorResponse(
            "ItemNotFound",
            "Recording playlist not found",
        ));
    }
    Ok(playlists)
}
