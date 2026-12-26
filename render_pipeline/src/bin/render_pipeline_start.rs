use aws_sdk_s3::primitives::ByteStream;
use lambda_runtime::{Error, LambdaEvent, run, service_fn};
use render_pipeline::{
    EventConfig, Publisher, event_detail, valid_batch_job_id, valid_render_id,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Deserialize)]
struct Config {
    #[serde(flatten)]
    events: EventConfig,
    staging_bucket: String,
    output_prefix: String,
    #[serde(default)]
    input_bucket_aliases: Vec<String>,
    job_queue: String,
    job_definition: String,
    failure_queue: String,
}

trait Effects {
    async fn stage(&self, key: &str, manifest: &Value) -> Result<(), Error>;
    async fn submit(
        &self,
        attempt_id: &str,
        render_id: &str,
    ) -> Result<String, Error>;
    async fn cancel(&self, batch_job_id: &str) -> Result<(), Error>;
    async fn publish_submitted(&self, detail: &Value) -> Result<(), Error>;
    async fn queue_submission_event(
        &self,
        detail: &Value,
    ) -> Result<(), Error>;
}

struct Services {
    batch: aws_sdk_batch::Client,
    s3: aws_sdk_s3::Client,
    sqs: aws_sdk_sqs::Client,
    publisher: Publisher,
    output_prefix: String,
    input_bucket_aliases: Vec<String>,
    staging_bucket: String,
    job_queue: String,
    job_definition: String,
    failure_queue: String,
}

impl gt_app::ContextProvider<Config> for Services {
    fn new(
        config: Config,
        aws_config: aws_config::SdkConfig,
    ) -> impl Future<Output = Self> {
        std::future::ready(Self {
            output_prefix: config.output_prefix,
            input_bucket_aliases: config.input_bucket_aliases,
            batch: aws_sdk_batch::Client::from_conf(
                aws_sdk_batch::config::Builder::from(&aws_config)
                    .retry_config(
                        aws_sdk_batch::config::retry::RetryConfig::standard()
                            .with_max_attempts(1),
                    )
                    .build(),
            ),
            s3: aws_sdk_s3::Client::new(&aws_config),
            sqs: aws_sdk_sqs::Client::new(&aws_config),
            publisher: Publisher {
                client: aws_sdk_eventbridge::Client::new(&aws_config),
                config: config.events,
            },
            staging_bucket: config.staging_bucket,
            job_queue: config.job_queue,
            job_definition: config.job_definition,
            failure_queue: config.failure_queue,
        })
    }
}

impl Effects for Services {
    async fn stage(&self, key: &str, manifest: &Value) -> Result<(), Error> {
        self.s3
            .put_object()
            .bucket(&self.staging_bucket)
            .key(key)
            .content_type("application/json")
            .body(ByteStream::from(serde_json::to_vec(manifest)?))
            .send()
            .await?;
        Ok(())
    }

    async fn submit(
        &self,
        attempt_id: &str,
        render_id: &str,
    ) -> Result<String, Error> {
        let response = self
            .batch
            .submit_job()
            .job_name(format!("render-{attempt_id}"))
            .job_queue(&self.job_queue)
            .job_definition(&self.job_definition)
            .parameters("attempt_id", attempt_id)
            .parameters("render_id", render_id)
            .send()
            .await?;
        Ok(response.job_id().unwrap_or_default().to_owned())
    }

    async fn cancel(&self, batch_job_id: &str) -> Result<(), Error> {
        let response =
            self.batch.describe_jobs().jobs(batch_job_id).send().await?;
        let job = response
            .jobs()
            .first()
            .ok_or("Job does not belong to this render pipeline")?;
        if job.job_queue() != Some(self.job_queue.as_str())
            || job.job_definition() != Some(self.job_definition.as_str())
        {
            return Err("Job does not belong to this render pipeline".into());
        }
        if job.status().is_some_and(|status| {
            matches!(
                status,
                aws_sdk_batch::types::JobStatus::Succeeded
                    | aws_sdk_batch::types::JobStatus::Failed
            )
        }) {
            return Ok(());
        }
        self.batch
            .terminate_job()
            .job_id(batch_job_id)
            .reason("Render request could not be recorded")
            .send()
            .await?;
        Ok(())
    }

    async fn publish_submitted(&self, detail: &Value) -> Result<(), Error> {
        self.publisher.publish("RenderSubmitted", detail).await
    }

    async fn queue_submission_event(
        &self,
        detail: &Value,
    ) -> Result<(), Error> {
        self.sqs
            .send_message()
            .queue_url(&self.failure_queue)
            .message_body(
                json!({
                    "source": self.publisher.config.event_source,
                    "detail-type": "RenderSubmitted",
                    "detail": detail
                })
                .to_string(),
            )
            .send()
            .await?;
        Ok(())
    }
}

fn nonempty_array(value: &Value) -> bool {
    value.as_array().is_some_and(|items| !items.is_empty())
}

async fn start(
    request: &Value,
    effects: &impl Effects,
    output_prefix: &str,
    aliases: &[String],
    attempt_id: Uuid,
) -> Result<Value, Error> {
    if request["operation"] == "cancel" {
        let batch_job_id = request["batchJobId"]
            .as_str()
            .filter(|id| valid_batch_job_id(id))
            .ok_or("Invalid Batch job ID")?;
        effects.cancel(batch_job_id).await?;
        return Ok(json!({}));
    }
    let Some(render_id) = request["renderId"]
        .as_str()
        .filter(|id| valid_render_id(id))
    else {
        return Ok(json!({ "rejected": "Invalid render ID" }));
    };
    let cut_list = &request["cutList"];
    let Some(inputs) = cut_list["inputMedia"].as_array() else {
        return Ok(json!({ "rejected": "Invalid render cut list" }));
    };
    if cut_list["version"] != "1.0.0"
        || inputs.is_empty()
        || !nonempty_array(&cut_list["outputTrack"])
    {
        return Ok(json!({ "rejected": "Invalid render cut list" }));
    }

    for alias in inputs.iter().filter_map(|media| media.get("bucketAlias")) {
        if !alias.as_str().is_some_and(|name| {
            name == "default" || aliases.iter().any(|allowed| allowed == name)
        }) {
            return Ok(json!({ "rejected": "Invalid input bucket alias" }));
        }
    }

    effects
        .stage(
            &format!("inputs/{attempt_id}.json"),
            &json!({
                "version": 1,
                "renderId": render_id,
                "cutList": cut_list,
                "outputKey": format!("{output_prefix}{attempt_id}.mp4"),
            }),
        )
        .await?;
    let batch_job_id =
        effects.submit(&attempt_id.to_string(), render_id).await?;
    if batch_job_id.is_empty() {
        return Err("Batch did not return a job ID".into());
    }
    let detail = event_detail(render_id, &batch_job_id);
    if let Err(error) = effects.publish_submitted(&detail).await {
        // The job is already accepted. Preserve that result even if observability fails.
        tracing::error!(%error, %batch_job_id, "Failed to publish RenderSubmitted");
        if let Err(error) = effects.queue_submission_event(&detail).await {
            tracing::error!(%error, %batch_job_id, "Failed to queue RenderSubmitted");
        }
    }
    Ok(json!({ "batchJobId": batch_job_id }))
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let services: &Services = &gt_app::create_app_context().await?;
    let output_prefix = &services.output_prefix;
    run(service_fn(move |event: LambdaEvent<Value>| async move {
        start(
            &event.payload,
            services,
            output_prefix,
            &services.input_bucket_aliases,
            Uuid::new_v4(),
        )
        .await
    }))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const ATTEMPT: &str = "9382c7f4-28e5-406f-a669-b434e74fe4be";

    #[tokio::test]
    async fn batch_uses_one_attempt_without_changing_s3_retries() {
        use gt_app::ContextProvider;

        let config = serde_json::from_value(json!({
            "event_bus": "bus", "event_source": "render",
            "staging_bucket": "private", "output_prefix": "renders/",
            "job_queue": "queue", "job_definition": "definition",
            "failure_queue": "dlq"
        }))
        .unwrap();
        let aws = aws_config::SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .retry_config(
                aws_config::retry::RetryConfig::standard()
                    .with_max_attempts(3),
            )
            .build();
        let services = Services::new(config, aws).await;
        let batch = services.batch.config().retry_config().unwrap();
        let s3 = services.s3.config().retry_config().unwrap();
        assert_eq!(batch.max_attempts(), 1);
        assert_eq!(s3.max_attempts(), 3);
    }

    #[derive(Default)]
    struct Fake {
        calls: RefCell<Vec<Value>>,
        stage_fails: bool,
        publication_fails: bool,
    }

    impl Effects for Fake {
        async fn stage(
            &self,
            key: &str,
            manifest: &Value,
        ) -> Result<(), Error> {
            self.calls
                .borrow_mut()
                .push(json!(["stage", key, manifest]));
            if self.stage_fails {
                return Err("staging failed".into());
            }
            Ok(())
        }

        async fn submit(
            &self,
            attempt_id: &str,
            render_id: &str,
        ) -> Result<String, Error> {
            self.calls
                .borrow_mut()
                .push(json!(["submit", attempt_id, render_id]));
            Ok("batch-job".into())
        }

        async fn cancel(&self, batch_job_id: &str) -> Result<(), Error> {
            self.calls
                .borrow_mut()
                .push(json!(["cancel", batch_job_id]));
            Ok(())
        }

        async fn publish_submitted(
            &self,
            detail: &Value,
        ) -> Result<(), Error> {
            self.calls.borrow_mut().push(json!(["publish", detail]));
            if self.publication_fails {
                return Err("publication failed".into());
            }
            Ok(())
        }

        async fn queue_submission_event(
            &self,
            detail: &Value,
        ) -> Result<(), Error> {
            self.calls.borrow_mut().push(json!(["queue", detail]));
            Ok(())
        }
    }

    fn input() -> Value {
        json!({ "renderId": "render-1", "cutList": {
            "version": "1.0.0", "inputMedia": [{}], "outputTrack": [{}],
        } })
    }

    async fn run_start(
        request: &Value,
        effects: &Fake,
    ) -> Result<Value, Error> {
        start(request, effects, "renders/", &[], ATTEMPT.parse().unwrap())
            .await
    }

    #[tokio::test]
    async fn stages_the_worker_manifest_before_submitting_batch() {
        let effects = Fake::default();
        let request = input();
        assert_eq!(
            run_start(&request, &effects).await.unwrap(),
            json!({ "batchJobId": "batch-job" })
        );
        assert_eq!(
            *effects.calls.borrow(),
            vec![
                json!(["stage", "inputs/9382c7f4-28e5-406f-a669-b434e74fe4be.json", {
                    "version": 1,
                    "renderId": "render-1",
                    "cutList": request["cutList"],
                    "outputKey": "renders/9382c7f4-28e5-406f-a669-b434e74fe4be.mp4",
                }]),
                json!(["submit", ATTEMPT, "render-1"]),
                json!(["publish", { "version": 1, "renderId": "render-1", "batchJobId": "batch-job" }]),
            ]
        );
    }

    #[tokio::test]
    async fn checks_every_alias_before_staging_and_preserves_the_selection() {
        let effects = Fake::default();
        let mut request = input();
        let aliases = ["archive".to_owned()];
        for alias in [json!("other"), json!(""), Value::Null, json!(42)] {
            request["cutList"]["inputMedia"] =
                json!([{}, {"bucketAlias": alias}]);
            let response = start(
                &request,
                &effects,
                "renders/",
                &aliases,
                ATTEMPT.parse().unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(
                response,
                json!({"rejected": "Invalid input bucket alias"})
            );
        }
        request["cutList"]["inputMedia"] =
            json!([{}, {"bucketAlias":"archive"}]);
        assert!(
            run_start(&request, &effects)
                .await
                .unwrap()
                .get("rejected")
                .is_some()
        );
        assert!(effects.calls.borrow().is_empty());
        start(
            &request,
            &effects,
            "renders/",
            &aliases,
            ATTEMPT.parse().unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(
            effects.calls.borrow()[0][2]["cutList"],
            request["cutList"]
        );
    }

    #[tokio::test]
    async fn never_submits_if_staging_fails() {
        let effects = Fake {
            stage_fails: true,
            ..Fake::default()
        };
        assert_eq!(
            run_start(&input(), &effects).await.unwrap_err().to_string(),
            "staging failed"
        );
        assert_eq!(effects.calls.borrow().len(), 1);
    }

    #[tokio::test]
    async fn rejects_unsupported_cut_lists_without_touching_aws() {
        let effects = Fake::default();
        for cut_list in [
            json!({ "version": "2.0.0", "inputMedia": [{}], "outputTrack": [{}] }),
            json!({ "version": "1.0.0", "inputMedia": [{}] }),
            json!({ "version": "1.0.0", "outputTrack": [{}] }),
        ] {
            assert_eq!(
                run_start(
                    &json!({ "renderId": "render-1", "cutList": cut_list }),
                    &effects
                )
                .await
                .unwrap(),
                json!({ "rejected": "Invalid render cut list" }),
            );
        }
        assert!(effects.calls.borrow().is_empty());
    }

    #[tokio::test]
    async fn queues_a_failed_submission_event_without_rejecting_the_accepted_job()
     {
        let effects = Fake {
            publication_fails: true,
            ..Fake::default()
        };
        assert_eq!(
            run_start(&input(), &effects).await.unwrap(),
            json!({ "batchJobId": "batch-job" })
        );
        let calls = effects.calls.borrow();
        assert_eq!(calls.len(), 4);
        assert_eq!(
            calls[3],
            json!(["queue", { "version": 1, "renderId": "render-1", "batchJobId": "batch-job" }])
        );
    }

    #[tokio::test]
    async fn cancels_only_for_a_valid_batch_job_id() {
        let effects = Fake::default();
        assert_eq!(
            run_start(
                &json!({ "operation": "cancel", "batchJobId": "batch-job" }),
                &effects
            )
            .await
            .unwrap(),
            json!({}),
        );
        assert!(
            run_start(
                &json!({ "operation": "cancel", "batchJobId": "../job" }),
                &effects
            )
            .await
            .is_err()
        );
        assert_eq!(
            *effects.calls.borrow(),
            vec![json!(["cancel", "batch-job"])]
        );
    }
}
