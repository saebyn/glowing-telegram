use std::sync::Arc;

use aws_config::BehaviorVersion;
use figment::{Figment, providers::Env};
use gt_postgres::PostgresConfig;
use lambda_runtime::{Error, LambdaEvent, run, service_fn};
use serde::Deserialize;
use tokio_postgres::Client;
use uuid::Uuid;

#[derive(Deserialize)]
struct Config {
    #[serde(flatten)]
    postgres: PostgresConfig,
    media_domain: String,
}

#[derive(Deserialize)]
struct RenderEvent {
    #[serde(rename = "detail-type")]
    kind: EventKind,
    detail: RenderDetail,
}

#[derive(Deserialize, PartialEq)]
enum EventKind {
    RenderSubmitted,
    RenderProgress,
    RenderCompleted,
    RenderFailed,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RenderDetail {
    version: u32,
    render_id: String,
    batch_job_id: String,
    percent: Option<i32>,
    reason: Option<String>,
    output_key: Option<String>,
    render_seconds: Option<i32>,
}

fn is_current_attempt(
    status: &str,
    stored_job_id: Option<&str>,
    event_job_id: &str,
) -> bool {
    status == "running" && stored_job_id == Some(event_job_id)
}

fn media_url(media_domain: &str, key: &str) -> Result<String, Error> {
    if media_domain.is_empty() || media_domain.contains(['/', '\\']) {
        return Err("MEDIA_DOMAIN must be a host name".into());
    }
    if !key
        .strip_prefix("new/renders/")
        .and_then(|name| name.strip_suffix(".mp4"))
        .is_some_and(|id| {
            Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
        })
    {
        return Err("Unexpected render output key".into());
    }
    Ok(format!("https://{media_domain}/{key}"))
}

async fn apply_event(
    client: &mut Client,
    media_domain: &str,
    event: &RenderEvent,
) -> Result<(), Error> {
    let detail = &event.detail;
    if detail.version != 1 {
        return Err("Unsupported render event version".into());
    }
    // The start adapter records the submitted Batch ID before releasing its locks.
    if event.kind == EventKind::RenderSubmitted {
        return Ok(());
    }

    let tx = client.transaction().await?;
    let Some(identity) = tx
        .query_opt(
            "SELECT episode_id, tenant_id FROM render_jobs WHERE id = $1",
            &[&detail.render_id],
        )
        .await?
    else {
        return Ok(());
    };
    let episode_id: String = identity.get("episode_id");
    let tenant_id: String = identity.get("tenant_id");
    // Match the start adapter's lock order; an early event waits for its Batch ID to commit.
    if tx.query_opt(
        "SELECT id FROM episodes WHERE id = $1 AND tenant_id = $2 FOR UPDATE",
        &[&episode_id, &tenant_id],
    ).await?.is_none() {
        return Ok(());
    }
    let Some(job) = tx.query_opt(
        "SELECT status::text AS status, glowing_telegram_id FROM render_jobs \
         WHERE id = $1 AND episode_id = $2 AND tenant_id = $3 FOR UPDATE",
        &[&detail.render_id, &episode_id, &tenant_id],
    ).await? else {
        return Ok(());
    };
    let stored_job_id: Option<String> = job.get("glowing_telegram_id");
    if !is_current_attempt(
        job.get("status"),
        stored_job_id.as_deref(),
        &detail.batch_job_id,
    ) {
        return Ok(());
    }

    match event.kind {
        EventKind::RenderProgress => {
            let percent = detail
                .percent
                .filter(|percent| (1..=99).contains(percent))
                .ok_or("Invalid render progress")?;
            tx.execute(
                "UPDATE render_jobs SET progress = $2, updated_at = NOW() \
                 WHERE id = $1 AND COALESCE(progress, 0) < $2",
                &[&detail.render_id, &percent],
            )
            .await?;
        }
        EventKind::RenderCompleted => {
            let output_key =
                detail.output_key.as_deref().ok_or("Missing output key")?;
            let output_url = media_url(media_domain, output_key)?;
            let seconds = detail
                .render_seconds
                .filter(|seconds| *seconds > 0)
                .ok_or("Invalid render duration")?;
            tx.execute(
                "UPDATE render_jobs SET status = 'completed', progress = 100, \
                 output_key = $2, error_message = NULL, updated_at = NOW() WHERE id = $1",
                &[&detail.render_id, &output_key],
            )
            .await?;
            tx.execute(
                "UPDATE episodes AS e SET status = 'rendered', rendered_hls_url = $1, updated_at = NOW() \
                 WHERE e.id = $2 AND e.tenant_id = $3 AND e.status = 'rendering' \
                 AND NOT EXISTS (SELECT 1 FROM render_jobs AS r WHERE r.episode_id = e.id \
                    AND r.tenant_id = e.tenant_id AND r.status = 'running')",
                &[&output_url, &episode_id, &tenant_id],
            ).await?;
            tx.execute(
                "INSERT INTO usage_records (id, tenant_id, resource_type, render_job_id, render_seconds) \
                 VALUES ($1, $2, 'render_minutes', $3, $4)",
                &[&Uuid::now_v7().to_string(), &tenant_id, &detail.render_id, &seconds],
            ).await?;
        }
        EventKind::RenderFailed => {
            let reason: String = detail
                .reason
                .as_deref()
                .unwrap_or("Render job failed")
                .chars()
                .take(4_000)
                .collect();
            tx.execute(
                "UPDATE render_jobs SET status = 'failed', error_message = $2, updated_at = NOW() WHERE id = $1",
                &[&detail.render_id, &reason],
            ).await?;
            tx.execute(
                "UPDATE episodes AS e SET status = 'approved', updated_at = NOW() \
                 WHERE e.id = $1 AND e.tenant_id = $2 AND e.status = 'rendering' \
                 AND NOT EXISTS (SELECT 1 FROM render_jobs AS r WHERE r.episode_id = e.id \
                    AND r.tenant_id = e.tenant_id AND r.status = 'running')",
                &[&episode_id, &tenant_id],
            ).await?;
        }
        EventKind::RenderSubmitted => {
            unreachable!("submission is already recorded")
        }
    }
    tx.commit().await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .without_time()
        .init();
    let config: Config = Figment::new().merge(Env::raw()).extract()?;
    let aws_config =
        aws_config::defaults(BehaviorVersion::latest()).load().await;
    let database = Arc::new(tokio::sync::Mutex::new(
        gt_postgres::connect(&config.postgres, &aws_config).await?,
    ));
    let domain: Arc<str> = config.media_domain.into();
    run(service_fn(move |event: LambdaEvent<RenderEvent>| {
        let database = database.clone();
        let domain = domain.clone();
        async move {
            apply_event(&mut *database.lock().await, &domain, &event.payload)
                .await
        }
    }))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_terminal_rows_and_events_from_replaced_attempts() {
        assert!(is_current_attempt("running", Some("current"), "current"));
        assert!(!is_current_attempt(
            "running",
            Some("replacement"),
            "current"
        ));
        assert!(!is_current_attempt("completed", Some("current"), "current"));
        assert!(!is_current_attempt("failed", Some("current"), "current"));
        assert!(!is_current_attempt("pending", None, "current"));
    }

    #[test]
    fn converts_only_pipeline_outputs_into_media_urls() {
        let key = "new/renders/9382c7f4-28e5-406f-a669-b434e74fe4be.mp4";
        let expected = "https://media.example.test/new/renders/9382c7f4-28e5-406f-a669-b434e74fe4be.mp4";
        assert_eq!(media_url("media.example.test", key).unwrap(), expected);
        assert!(media_url("media.example.test", "private/clip.mp4").is_err());
        assert!(media_url("https://media.example.test", key).is_err());
    }

    fn completion(batch_id: &str, key: Option<&str>) -> RenderEvent {
        serde_json::from_value(serde_json::json!({
            "detail-type": "RenderCompleted",
            "detail": {
                "version": 1, "renderId": "job", "batchJobId": batch_id,
                "renderSeconds": 55, "outputKey": key
            }
        }))
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires a local test database via RENDER_TEST_DATABASE_URL"]
    async fn applies_redelivered_and_out_of_order_events_to_postgres() {
        let url = std::env::var("RENDER_TEST_DATABASE_URL").unwrap();
        let (mut client, connection) =
            tokio_postgres::connect(&url, tokio_postgres::NoTls)
                .await
                .unwrap();
        tokio::spawn(async move { connection.await.unwrap() });
        client.batch_execute("
            CREATE TEMP TABLE episodes (id text PRIMARY KEY, tenant_id text, status text, rendered_hls_url text, updated_at timestamptz);
            CREATE TEMP TABLE render_jobs (id text PRIMARY KEY, tenant_id text, episode_id text, status text,
                glowing_telegram_id text, progress integer, error_message text, output_key text, updated_at timestamptz);
            CREATE TEMP TABLE usage_records (id text PRIMARY KEY, tenant_id text, resource_type text, render_job_id text, render_seconds integer);
            INSERT INTO episodes VALUES ('episode', 'tenant', 'rendering');
            INSERT INTO render_jobs VALUES ('job', 'tenant', 'episode', 'running', 'attempt', 0);
        ").await.unwrap();
        let mut event: RenderEvent = serde_json::from_value(serde_json::json!({
            "detail-type": "RenderProgress",
            "detail": { "version": 1, "renderId": "job", "batchJobId": "attempt", "percent": 70 }
        })).unwrap();
        let domain = "media.example.test";
        apply_event(&mut client, domain, &event).await.unwrap();
        event.detail.percent = Some(20);
        apply_event(&mut client, domain, &event).await.unwrap();
        let progress: i32 = client
            .query_one("SELECT progress FROM render_jobs", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(progress, 70);
        event.kind = EventKind::RenderFailed;
        event.detail.batch_job_id = "old-attempt".into();
        apply_event(&mut client, domain, &event).await.unwrap();

        let key = "new/renders/9382c7f4-28e5-406f-a669-b434e74fe4be.mp4";
        let other_key = "new/renders/95569afc-c551-4911-9846-6ac246820c67.mp4";
        let stale = completion("old-attempt", Some(other_key));
        apply_event(&mut client, domain, &stale).await.unwrap();

        for invalid_key in [None, Some("private/clip.mp4")] {
            let invalid = completion("attempt", invalid_key);
            assert!(apply_event(&mut client, domain, &invalid).await.is_err());
        }
        let running = client
            .query_one("SELECT status, output_key FROM render_jobs", &[])
            .await
            .unwrap();
        assert_eq!(running.get::<_, String>("status"), "running");
        assert_eq!(running.get::<_, Option<String>>("output_key"), None);

        let completed = completion("attempt", Some(key));
        apply_event(&mut client, domain, &completed).await.unwrap();
        // Neither a replay nor a conflicting late completion can replace the output.
        apply_event(&mut client, domain, &completed).await.unwrap();
        let conflict = completion("attempt", Some(other_key));
        apply_event(&mut client, domain, &conflict).await.unwrap();
        event.detail.batch_job_id = "attempt".into();
        for kind in [EventKind::RenderFailed, EventKind::RenderProgress] {
            event.kind = kind;
            apply_event(&mut client, domain, &event).await.unwrap();
        }

        let job = client
            .query_one(
                "SELECT status, progress, output_key FROM render_jobs",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(job.get::<_, String>("status"), "completed");
        assert_eq!(job.get::<_, i32>("progress"), 100);
        assert_eq!(job.get::<_, Option<&str>>("output_key"), Some(key));
        let episode = client
            .query_one("SELECT status, rendered_hls_url FROM episodes", &[])
            .await
            .unwrap();
        assert_eq!(episode.get::<_, String>(0), "rendered");
        assert_eq!(
            episode.get::<_, String>(1),
            format!("https://{domain}/{key}")
        );
        let usage = client
            .query("SELECT render_seconds FROM usage_records", &[])
            .await
            .unwrap();
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].get::<_, i32>(0), 55);
    }
}
