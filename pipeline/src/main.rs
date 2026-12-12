use std::sync::Arc;

use aws_config::BehaviorVersion;
use aws_sdk_lambda::{Client as LambdaClient, primitives::Blob};
use figment::{Figment, providers::Env};
use gt_postgres::PostgresConfig;
use lambda_runtime::{Error, LambdaEvent, run, service_fn};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;
use tokio_postgres::{Client as PgClient, Transaction};

#[derive(Clone, Debug, Deserialize)]
struct Config {
    #[serde(flatten)]
    postgres: PostgresConfig,
    render_start_function: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct StartRenderRequest {
    operation: Operation,
    #[serde(deserialize_with = "deserialize_nonempty")]
    tenant_id: String,
    #[serde(deserialize_with = "deserialize_nonempty")]
    episode_id: String,
    #[serde(deserialize_with = "deserialize_nonempty")]
    render_job_id: String,
}

#[derive(Clone, Copy, Debug, Deserialize)]
enum Operation {
    #[serde(rename = "startRender")]
    StartRender,
}

#[derive(Debug, Serialize)]
struct AcceptedResponse {
    accepted: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RenderSubmission {
    batch_job_id: Option<String>,
    rejected: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum StartDecision {
    AlreadyRunning,
    Submit,
    FailPending,
    RejectJob,
}

fn start_decision(
    episode_status: &str,
    has_cut_list: bool,
    render_status: &str,
    existing_batch_job_id: Option<&str>,
) -> StartDecision {
    if episode_status == "rendering"
        && has_cut_list
        && render_status == "running"
        && existing_batch_job_id.is_some()
    {
        StartDecision::AlreadyRunning
    } else if render_status != "pending" {
        StartDecision::RejectJob
    } else if episode_status != "approved" || !has_cut_list {
        StartDecision::FailPending
    } else {
        StartDecision::Submit
    }
}

#[derive(Clone)]
struct AppContext {
    lambda: LambdaClient,
    config: Config,
    database: Arc<tokio::sync::Mutex<PgClient>>,
}

#[derive(Debug, Error)]
enum StartRenderError {
    #[error("tenant does not exist")]
    TenantNotFound,
    #[error("episode does not exist or is not approved with a cut list")]
    EpisodeNotReady,
    #[error("render job does not exist or is not pending")]
    RenderJobNotPending,
    #[error("database operation failed: {0}")]
    Database(#[from] tokio_postgres::Error),
    #[error("Render submission failed: {0}")]
    Submit(String),
    #[error("Render pipeline returned no Batch job ID")]
    MissingBatchJobId,
    #[error(
        "database operation failed after Batch submission: {database}; Batch cleanup failed: {cleanup}"
    )]
    DatabaseAndCleanup {
        database: tokio_postgres::Error,
        cleanup: String,
    },
    #[error(
        "database operation failed after Batch submission: {database}; failure writeback failed: {writeback}"
    )]
    DatabaseAndWriteback {
        database: tokio_postgres::Error,
        writeback: String,
    },
}

fn deserialize_nonempty<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if value.trim().is_empty() {
        return Err(serde::de::Error::custom("ID must not be empty"));
    }
    Ok(value)
}

async fn invoke_pipeline(
    context: &AppContext,
    payload: serde_json::Value,
) -> Result<Blob, String> {
    let response = context
        .lambda
        .invoke()
        .function_name(&context.config.render_start_function)
        .payload(Blob::new(payload.to_string().into_bytes()))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if response.function_error().is_some() {
        let error = response
            .payload()
            .and_then(|body| {
                serde_json::from_slice::<serde_json::Value>(body.as_ref()).ok()
            })
            .and_then(|body| {
                body["errorMessage"]
                    .as_str()
                    .map(|message| message.chars().take(4_000).collect())
            })
            .unwrap_or_else(|| "Render pipeline invocation failed".to_owned());
        return Err(error);
    }
    response
        .payload
        .ok_or_else(|| "Render pipeline response was empty".to_owned())
}

async fn fail_pending_render(
    transaction: Transaction<'_>,
    request: &StartRenderRequest,
    error_message: &str,
) -> Result<(), StartRenderError> {
    let updated = transaction
        .execute(
            "UPDATE render_jobs SET status = 'failed', progress = 0, \
             error_message = $2, updated_at = NOW() \
             WHERE id = $1 AND tenant_id = $3 AND episode_id = $4 \
             AND status = 'pending'",
            &[
                &request.render_job_id,
                &error_message,
                &request.tenant_id,
                &request.episode_id,
            ],
        )
        .await?;
    if updated != 1 {
        return Err(StartRenderError::RenderJobNotPending);
    }
    transaction.commit().await?;
    Ok(())
}

async fn fail_submitted_render(
    client: &mut PgClient,
    request: &StartRenderRequest,
    batch_job_id: &str,
    error_message: &str,
) -> Result<(), StartRenderError> {
    let transaction = client.transaction().await?;
    transaction
        .query_one(
            "SELECT id FROM episodes WHERE id = $1 AND tenant_id = $2 FOR UPDATE",
            &[&request.episode_id, &request.tenant_id],
        )
        .await?;
    let updated = transaction
        .execute(
            "UPDATE render_jobs SET status = 'failed', progress = 0, \
             glowing_telegram_id = $2, error_message = $3, updated_at = NOW() \
             WHERE id = $1 AND tenant_id = $4 AND episode_id = $5 \
             AND status IN ('pending', 'running', 'failed') \
             AND (glowing_telegram_id IS NULL OR glowing_telegram_id = $2)",
            &[
                &request.render_job_id,
                &batch_job_id,
                &error_message,
                &request.tenant_id,
                &request.episode_id,
            ],
        )
        .await?;
    if updated != 1 {
        return Err(StartRenderError::RenderJobNotPending);
    }
    transaction
        .execute(
            "UPDATE episodes AS e SET status = 'approved', updated_at = NOW() \
             WHERE e.id = $1 AND e.tenant_id = $2 AND e.status = 'rendering' \
             AND NOT EXISTS (SELECT 1 FROM render_jobs AS r \
                 WHERE r.episode_id = e.id AND r.tenant_id = e.tenant_id \
                 AND r.id <> $3 AND r.status = 'running')",
            &[
                &request.episode_id,
                &request.tenant_id,
                &request.render_job_id,
            ],
        )
        .await?;
    transaction.commit().await?;
    Ok(())
}

async fn start_render(
    context: &AppContext,
    request: &StartRenderRequest,
) -> Result<AcceptedResponse, StartRenderError> {
    let mut database = context.database.lock().await;
    let transaction = database.transaction().await?;

    let tenant = transaction
        .query_opt(
            "SELECT id FROM tenants WHERE id = $1 FOR UPDATE",
            &[&request.tenant_id],
        )
        .await?;
    if tenant.is_none() {
        return Err(StartRenderError::TenantNotFound);
    }

    let episode = transaction
        .query_opt(
            "SELECT status::text AS status, cut_list \
             FROM episodes WHERE id = $1 AND tenant_id = $2 FOR UPDATE",
            &[&request.episode_id, &request.tenant_id],
        )
        .await?;
    let Some(episode) = episode else {
        return Err(StartRenderError::EpisodeNotReady);
    };

    let render_job = transaction
        .query_opt(
            "SELECT status::text AS status, glowing_telegram_id FROM render_jobs \
             WHERE id = $1 AND tenant_id = $2 \
             AND episode_id = $3 FOR UPDATE",
            &[
                &request.render_job_id,
                &request.tenant_id,
                &request.episode_id,
            ],
        )
        .await?;
    let Some(render_job) = render_job else {
        return Err(StartRenderError::RenderJobNotPending);
    };

    let episode_status: String = episode.get("status");
    let cut_list: Option<serde_json::Value> = episode.get("cut_list");
    let has_cut_list = cut_list.is_some();
    let render_status: String = render_job.get("status");
    let existing_batch_job_id: Option<String> =
        render_job.get("glowing_telegram_id");

    match start_decision(
        &episode_status,
        has_cut_list,
        &render_status,
        existing_batch_job_id.as_deref(),
    ) {
        StartDecision::AlreadyRunning => {
            transaction.commit().await?;
            return Ok(AcceptedResponse { accepted: true });
        }
        StartDecision::FailPending => {
            let error = StartRenderError::EpisodeNotReady;
            fail_pending_render(transaction, request, &error.to_string())
                .await?;
            return Ok(AcceptedResponse { accepted: false });
        }
        StartDecision::RejectJob => {
            return Err(StartRenderError::RenderJobNotPending);
        }
        StartDecision::Submit => {}
    }

    let submission = invoke_pipeline(
        context,
        serde_json::json!({
            "renderId": request.render_job_id,
            "cutList": cut_list,
        }),
    )
    .await;
    let submission = match submission
        .map_err(StartRenderError::Submit)
        .and_then(|body| {
            serde_json::from_slice::<RenderSubmission>(body.as_ref())
                .map_err(|_| StartRenderError::MissingBatchJobId)
        }) {
        Ok(submission) => submission,
        Err(error) => {
            fail_pending_render(transaction, request, &error.to_string())
                .await?;
            return Err(error);
        }
    };
    if let Some(reason) = submission.rejected {
        fail_pending_render(transaction, request, &reason).await?;
        return Ok(AcceptedResponse { accepted: false });
    }
    let Some(batch_job_id) =
        submission.batch_job_id.filter(|id| !id.is_empty())
    else {
        let error = StartRenderError::MissingBatchJobId;
        fail_pending_render(transaction, request, &error.to_string()).await?;
        return Err(error);
    };

    let database_result = async {
        transaction
            .execute(
                "UPDATE render_jobs SET status = 'running', \
                 glowing_telegram_id = $2, progress = 0, error_message = NULL, \
                 updated_at = NOW() WHERE id = $1",
                &[&request.render_job_id, &batch_job_id],
            )
            .await?;
        transaction
            .execute(
                "UPDATE episodes SET status = 'rendering', updated_at = NOW() \
                 WHERE id = $1",
                &[&request.episode_id],
            )
            .await?;
        transaction.commit().await
    }
    .await;

    if let Err(database_error) = database_result {
        let cleanup = invoke_pipeline(
            context,
            serde_json::json!({
                "operation": "cancel", "batchJobId": batch_job_id,
            }),
        )
        .await;
        return match cleanup {
            Ok(_) => {
                let message = format!(
                    "database operation failed after Batch submission: {database_error}"
                );
                match fail_submitted_render(
                    &mut database,
                    request,
                    &batch_job_id,
                    &message,
                )
                .await
                {
                    Ok(()) => Err(StartRenderError::Database(database_error)),
                    Err(writeback_error) => {
                        Err(StartRenderError::DatabaseAndWriteback {
                            database: database_error,
                            writeback: writeback_error.to_string(),
                        })
                    }
                }
            }
            Err(cleanup_error) => Err(StartRenderError::DatabaseAndCleanup {
                database: database_error,
                cleanup: cleanup_error.to_string(),
            }),
        };
    }

    Ok(AcceptedResponse { accepted: true })
}

async fn handler(
    context: Arc<AppContext>,
    event: LambdaEvent<StartRenderRequest>,
) -> Result<AcceptedResponse, Error> {
    let (request, _) = event.into_parts();
    let _ = request.operation;
    start_render(&context, &request)
        .await
        .map_err(|error| Error::from(error.to_string()))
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
    let database = gt_postgres::connect(&config.postgres, &aws_config).await?;
    let context = Arc::new(AppContext {
        // The child may have submitted a job before an invocation response is lost.
        lambda: LambdaClient::from_conf(
            aws_sdk_lambda::config::Builder::from(&aws_config)
                .retry_config(
                    aws_sdk_lambda::config::retry::RetryConfig::standard()
                        .with_max_attempts(1),
                )
                .build(),
        ),
        config,
        database: Arc::new(tokio::sync::Mutex::new(database)),
    });

    run(service_fn(move |event| handler(context.clone(), event))).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_request(
        value: &str,
    ) -> Result<StartRenderRequest, serde_json::Error> {
        serde_json::from_str(value)
    }

    #[test]
    fn accepts_only_the_canonical_request() {
        let request = parse_request(
            r#"{"operation":"startRender","tenantId":"tenant","episodeId":"episode","renderJobId":"job"}"#,
        )
        .unwrap();

        assert_eq!(request.tenant_id, "tenant");
        assert_eq!(request.episode_id, "episode");
        assert_eq!(request.render_job_id, "job");
    }

    #[test]
    fn rejects_empty_or_whitespace_ids() {
        for field in ["tenantId", "episodeId", "renderJobId"] {
            let mut value = serde_json::json!({
                "operation": "startRender",
                "tenantId": "tenant",
                "episodeId": "episode",
                "renderJobId": "job"
            });
            value[field] = serde_json::Value::String(" ".to_owned());
            assert!(
                serde_json::from_value::<StartRenderRequest>(value).is_err(),
                "accepted empty {field}"
            );
        }
    }

    #[test]
    fn rejects_other_operations_and_fields() {
        assert!(
            parse_request(
                r#"{"operation":"retryRender","tenantId":"tenant","episodeId":"episode","renderJobId":"job"}"#,
            )
            .is_err()
        );
        assert!(
            parse_request(
                r#"{"operation":"startRender","tenantId":"tenant","episodeId":"episode","renderJobId":"job","extra":true}"#,
            )
            .is_err()
        );
    }

    #[test]
    fn competing_pending_job_is_failed_after_episode_starts_rendering() {
        assert_eq!(
            start_decision("rendering", true, "pending", None),
            StartDecision::FailPending
        );
        assert_eq!(
            start_decision("rendering", true, "running", Some("batch-job-id")),
            StartDecision::AlreadyRunning
        );
    }
}
