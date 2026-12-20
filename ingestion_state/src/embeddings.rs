use super::{AppContext, AttributeValue, ErrorResponse, HashMap};
use gt_ingestion_state::{EmbeddedContent, EmbeddingInput, EmbeddingResults};
use tokio_postgres::Client;

fn database_error(err: impl std::fmt::Display) -> ErrorResponse {
    tracing::error!(%err, "Embedding database operation failed");
    ErrorResponse("ServerError", "Embedding database operation failed")
}

async fn connect(ctx: &AppContext) -> Result<Client, ErrorResponse> {
    let client = gt_postgres::connect(&ctx.config.database, &ctx.aws_config)
        .await
        .map_err(database_error)?;
    ctx.schema
        .get_or_try_init(|| client.batch_execute(include_str!("schema.sql")))
        .await
        .map_err(database_error)?;
    Ok(client)
}

fn stream_id(
    item: &HashMap<String, AttributeValue>,
) -> Result<&str, ErrorResponse> {
    item.get("stream_id")
        .and_then(|v| v.as_s().ok())
        .map(String::as_str)
        .ok_or(ErrorResponse("InvalidInput", "Missing stream ID"))
}

fn sources(
    mut item: HashMap<String, AttributeValue>,
) -> Result<EmbeddingInput, ErrorResponse> {
    stream_id(&item)?;
    let transcription_text = item
        .get("transcription")
        .and_then(|t| t.as_m().ok())
        .and_then(|m| m.get("text")?.as_s().ok())
        .cloned()
        .ok_or(ErrorResponse("InvalidInput", "Missing transcription text"))?;
    let summary = item
        .remove("summary")
        .map(serde_dynamo::from_attribute_value)
        .transpose()
        .map_err(|_| ErrorResponse("InvalidInput", "Invalid summary"))?;
    Ok(EmbeddingInput {
        transcription_text,
        summary,
        existing: EmbeddedContent::default(),
    })
}

async fn existing(
    client: &Client,
    key: &str,
) -> Result<EmbeddedContent, tokio_postgres::Error> {
    let mut content = EmbeddedContent::default();
    let rows = client
        .query(
            "SELECT content_type, content FROM embeddings
         WHERE video_key = $1 AND embedding IS NOT NULL",
            &[&key],
        )
        .await?;
    for row in rows {
        match row.get::<_, &str>(0) {
            "transcription" => content.transcription = Some(row.get(1)),
            "summary" => content.summary = Some(row.get(1)),
            _ => {}
        }
    }
    Ok(content)
}

async fn recording(
    ctx: &AppContext,
    key: &str,
    include_sources: bool,
) -> Result<HashMap<String, AttributeValue>, ErrorResponse> {
    let mut request = ctx
        .dynamodb
        .get_item()
        .table_name(&ctx.config.metadata_table_name)
        .key("key", AttributeValue::S(key.to_owned()))
        .consistent_read(true);
    request = if include_sources {
        request
            .projection_expression("stream_id, transcription.#text, #summary")
            .expression_attribute_names("#text", "text")
            .expression_attribute_names("#summary", "summary")
    } else {
        request.projection_expression("stream_id")
    };
    request
        .send()
        .await
        .map_err(|err| {
            tracing::error!(?err, "Failed to read embedding sources");
            ErrorResponse("ServerError", "Failed to read embedding sources")
        })?
        .item
        .ok_or(ErrorResponse("ItemNotFound", "Video clip not found"))
}

pub async fn input(
    ctx: &AppContext,
    key: String,
) -> Result<EmbeddingInput, ErrorResponse> {
    let mut input = sources(recording(ctx, &key, true).await?)?;
    let client = connect(ctx).await?;
    input.existing = existing(&client, &key).await.map_err(database_error)?;
    Ok(input)
}

pub async fn save(
    ctx: &AppContext,
    key: String,
    results: EmbeddingResults,
) -> Result<(), ErrorResponse> {
    let item = recording(ctx, &key, false).await?;
    let stream = stream_id(&item)?;
    let mut client = connect(ctx).await?;
    persist(&mut client, &key, stream, results)
        .await
        .map_err(database_error)
}

async fn persist(
    client: &mut Client,
    key: &str,
    stream: &str,
    results: EmbeddingResults,
) -> Result<(), tokio_postgres::Error> {
    let tx = client.transaction().await?;
    for (kind, result) in [
        ("transcription", results.transcription),
        ("summary", results.summary),
    ] {
        let Some(result) = result else { continue };
        let metadata = if kind == "transcription" {
            serde_json::json!({"source":"dynamodb","video_key":key,"stream_id":stream})
        } else {
            serde_json::json!({})
        };
        let vector = pgvector::Vector::from(result.vector);
        tx.execute(
            "INSERT INTO embeddings (id, stream_id, video_key, content, content_type, embedding, metadata)
             VALUES ($1,$2,$3,$4,$5,$6,$7)
             ON CONFLICT (id) DO UPDATE SET
                 content = EXCLUDED.content, embedding = EXCLUDED.embedding, created_at = NOW()",
            &[&format!("{key}:{kind}"), &stream, &key, &result.content, &kind, &vector, &metadata],
        ).await?;
    }
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use gt_ingestion_state::{Embedding, EmbeddingSummary};
    use testcontainers::{ImageExt, runners::AsyncRunner};
    use testcontainers_modules::postgres::Postgres;

    #[test]
    fn reads_structured_summary_without_transcription_segments() {
        let mut item = HashMap::from([
            ("stream_id".into(), AttributeValue::S("s".into())),
            (
                "transcription".into(),
                AttributeValue::M(HashMap::from([(
                    "text".into(),
                    AttributeValue::S("speech".into()),
                )])),
            ),
        ]);
        item.insert("summary".into(),serde_dynamo::to_attribute_value(serde_json::json!({
            "summary_context":"context","summary_main_discussion":"main","title":"title",
            "keywords":[],"highlights":[],"attentions":[],"transcription_errors":[]
        })).unwrap());
        let input = sources(item).unwrap();
        assert_eq!(input.transcription_text, "speech");
        assert!(
            matches!(input.summary,Some(EmbeddingSummary::Complete(s)) if s.summary_main_discussion=="main")
        );
    }

    fn vector(text: &str) -> Embedding {
        Embedding {
            content: text.into(),
            vector: vec![0.1; 1536],
        }
    }

    #[tokio::test]
    #[ignore = "requires Docker with pgvector"]
    async fn upserts_changed_text_and_rolls_back_both_rows_on_failure() {
        let db = Postgres::default()
            .with_name("pgvector/pgvector")
            .with_tag("pg16")
            .start()
            .await
            .unwrap();
        let port = db.get_host_port_ipv4(5432).await.unwrap();
        let (mut client, connection) = tokio_postgres::connect(&format!("host=127.0.0.1 port={port} user=postgres password=postgres dbname=postgres"),tokio_postgres::NoTls).await.unwrap();
        tokio::spawn(connection);
        client
            .batch_execute(include_str!("schema.sql"))
            .await
            .unwrap();
        persist(
            &mut client,
            "r",
            "s",
            EmbeddingResults {
                transcription: Some(vector("speech")),
                summary: Some(vector("old")),
            },
        )
        .await
        .unwrap();
        persist(
            &mut client,
            "r",
            "s",
            EmbeddingResults {
                transcription: None,
                summary: Some(vector("new")),
            },
        )
        .await
        .unwrap();
        let before = existing(&client, "r").await.unwrap();
        assert_eq!(before.transcription.as_deref(), Some("speech"));
        assert_eq!(before.summary.as_deref(), Some("new"));
        let mut invalid = vector("invalid");
        invalid.vector.pop();
        assert!(
            persist(
                &mut client,
                "r",
                "s",
                EmbeddingResults {
                    transcription: Some(vector("changed")),
                    summary: Some(invalid)
                }
            )
            .await
            .is_err()
        );
        assert_eq!(existing(&client, "r").await.unwrap(), before);
    }
}
