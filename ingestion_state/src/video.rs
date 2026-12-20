use super::{AppContext, AttributeValue, ErrorResponse, HashMap};
use gt_ingestion_state::{
    IngestionVersions, STEP_AUDIO_UPLOAD, STEP_KEYFRAMES, STEP_METADATA,
    STEP_PEAKS, STEP_SILENCE, STEP_TRANSCODE_HLS, VideoIngestionResults,
};

pub async fn versions(
    ctx: &AppContext,
    recording_id: String,
) -> Result<IngestionVersions, ErrorResponse> {
    let response = ctx
        .dynamodb
        .get_item()
        .table_name(&ctx.config.metadata_table_name)
        .key("key", AttributeValue::S(recording_id))
        .projection_expression("ingestion_versions, ingestion_version")
        .send()
        .await
        .map_err(|err| {
            tracing::error!(?err, "Failed to retrieve ingestion versions");
            ErrorResponse(
                "ServerError",
                "Failed to retrieve ingestion versions",
            )
        })?;
    let mut versions = IngestionVersions::new();
    if let Some(mut item) = response.item {
        if let Some(AttributeValue::M(map)) = item.remove("ingestion_versions")
        {
            for (step, value) in map {
                if let AttributeValue::S(version) = value {
                    versions.insert(step, version);
                }
            }
        }
        // GT's last global version predates per-step versioning.
        if versions.is_empty()
            && matches!(item.get("ingestion_version"), Some(AttributeValue::S(v)) if v == "v1.1.0")
        {
            for step in [
                STEP_AUDIO_UPLOAD,
                STEP_KEYFRAMES,
                STEP_METADATA,
                STEP_SILENCE,
                STEP_TRANSCODE_HLS,
                STEP_PEAKS,
            ] {
                versions.insert(step.to_owned(), "v1.0.0".to_owned());
            }
        }
    }
    Ok(versions)
}

#[derive(Default)]
struct Update {
    assignments: Vec<String>,
    names: HashMap<String, String>,
    values: HashMap<String, AttributeValue>,
}

impl Update {
    fn step<const N: usize>(
        &mut self,
        step: &str,
        version: String,
        fields: [(&str, AttributeValue); N],
    ) {
        for (name, value) in fields {
            self.assignments.push(format!("{name} = :{name}"));
            self.values.insert(format!(":{name}"), value);
        }
        self.assignments.push(format!(
            "ingestion_versions.#step_{step} = :version_{step}"
        ));
        self.names.insert(format!("#step_{step}"), step.to_owned());
        self.values
            .insert(format!(":version_{step}"), AttributeValue::S(version));
    }
}

fn build_update(results: VideoIngestionResults) -> Update {
    use AttributeValue::{L, M, N, S, Ss};
    let mut update = Update::default();
    if let Some(metadata) = results.metadata {
        update.step(
            STEP_METADATA,
            metadata.version,
            [
                (
                    "metadata",
                    types::utils::convert_json_to_attribute_value(
                        metadata.value.probe,
                    ),
                ),
                (
                    "video_frame_count",
                    N(metadata.value.video_frame_count.to_string()),
                ),
            ],
        );
    }
    if let Some(audio) = results.audio {
        update.step(
            STEP_AUDIO_UPLOAD,
            audio.version,
            [("audio", S(audio.value))],
        );
    }
    if let Some(keyframes) = results.keyframes {
        update.step(
            STEP_KEYFRAMES,
            keyframes.version,
            [("keyframes", Ss(keyframes.value))],
        );
    }
    if let Some(silence) = results.silence {
        let intervals = silence
            .value
            .into_iter()
            .map(|segment| {
                M(HashMap::from([
                    ("start".into(), N(segment.start.as_secs().to_string())),
                    ("end".into(), N(segment.end.as_secs().to_string())),
                ]))
            })
            .collect();
        update.step(
            STEP_SILENCE,
            silence.version,
            [("silence", L(intervals))],
        );
    }
    if let Some(transcode) = results.transcode {
        let segments = transcode
            .value
            .segments
            .into_iter()
            .map(|entry| {
                M(HashMap::from([
                    ("path".into(), S(entry.path)),
                    ("duration".into(), N(entry.duration.to_string())),
                ]))
            })
            .collect();
        update.step(
            STEP_TRANSCODE_HLS,
            transcode.version,
            [
                ("hls_playlist", S(transcode.value.playlist_key)),
                ("transcode", L(segments)),
            ],
        );
    }
    if let Some(peaks) = results.peaks {
        update.step(STEP_PEAKS, peaks.version, [("peaks", S(peaks.value))]);
    }
    update
}

pub async fn save(
    ctx: &AppContext,
    recording_id: String,
    results: VideoIngestionResults,
) -> Result<(), ErrorResponse> {
    let update = build_update(results);
    if update.assignments.is_empty() {
        return Ok(());
    }

    let request = || {
        ctx.dynamodb
            .update_item()
            .table_name(&ctx.config.metadata_table_name)
            .key("key", AttributeValue::S(recording_id.clone()))
    };
    // DynamoDB requires an existing parent map before updating nested paths.
    // Publish all selected fields and their versions together in the second update.
    request()
        .update_expression("SET ingestion_versions = if_not_exists(ingestion_versions, :empty_ingestion_versions)")
        .expression_attribute_values(":empty_ingestion_versions", AttributeValue::M(HashMap::new()))
        .send().await.map_err(|err| {
            tracing::error!(?err, "Failed to initialize ingestion versions");
            ErrorResponse("ServerError", "Failed to initialize ingestion versions")
        })?;
    request()
        .update_expression(format!("SET {}", update.assignments.join(", ")))
        .set_expression_attribute_names(Some(update.names))
        .set_expression_attribute_values(Some(update.values))
        .send()
        .await
        .map_err(|err| {
            tracing::error!(?err, "Failed to persist video ingestion results");
            ErrorResponse(
                "ServerError",
                "Failed to persist video ingestion results",
            )
        })?;
    Ok(())
}
