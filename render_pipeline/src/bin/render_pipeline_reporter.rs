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
}

trait Effects {
    async fn publish(&self, kind: &str, detail: &Value) -> Result<(), Error>;
    async fn read_result(&self, key: &str) -> Result<Value, Error>;
}

struct Services {
    publisher: Publisher,
    s3: aws_sdk_s3::Client,
    staging_bucket: String,
    output_prefix: String,
}

impl gt_app::ContextProvider<Config> for Services {
    fn new(
        config: Config,
        aws_config: aws_config::SdkConfig,
    ) -> impl Future<Output = Self> {
        std::future::ready(Self {
            output_prefix: config.output_prefix,
            publisher: Publisher {
                client: aws_sdk_eventbridge::Client::new(&aws_config),
                config: config.events,
            },
            s3: aws_sdk_s3::Client::new(&aws_config),
            staging_bucket: config.staging_bucket,
        })
    }
}

impl Effects for Services {
    async fn publish(&self, kind: &str, detail: &Value) -> Result<(), Error> {
        self.publisher.publish(kind, detail).await
    }

    async fn read_result(&self, key: &str) -> Result<Value, Error> {
        let response = self
            .s3
            .get_object()
            .bucket(&self.staging_bucket)
            .key(key)
            .send()
            .await?;
        let body = response.body.collect().await?.into_bytes();
        Ok(serde_json::from_slice(&body)?)
    }
}

async fn report(
    event: &Value,
    effects: &impl Effects,
    output_prefix: &str,
) -> Result<(), Error> {
    if event["source"] != "aws.batch" {
        let render_id =
            event["renderId"].as_str().filter(|id| valid_render_id(id));
        let batch_job_id = event["batchJobId"]
            .as_str()
            .filter(|id| valid_batch_job_id(id));
        let percent = event["percent"]
            .as_u64()
            .filter(|percent| (1..=99).contains(percent));
        let (Some(render_id), Some(batch_job_id), Some(percent)) =
            (render_id, batch_job_id, percent)
        else {
            return Err("Invalid render progress".into());
        };
        let mut detail = event_detail(render_id, batch_job_id);
        detail["percent"] = json!(percent);
        return effects.publish("RenderProgress", &detail).await;
    }

    let batch = &event["detail"];
    let Some(status @ ("FAILED" | "SUCCEEDED")) = batch["status"].as_str()
    else {
        return Ok(());
    };
    let batch_job_id =
        batch["jobId"].as_str().filter(|id| valid_batch_job_id(id));
    let render_id = batch["parameters"]["render_id"]
        .as_str()
        .filter(|id| valid_render_id(id));
    let attempt_id = batch["parameters"]["attempt_id"].as_str().filter(|id| {
        Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == *id)
    });
    let (Some(batch_job_id), Some(render_id), Some(attempt_id)) =
        (batch_job_id, render_id, attempt_id)
    else {
        return Err("Batch event is missing render correlation".into());
    };
    let mut detail = event_detail(render_id, batch_job_id);
    if status == "FAILED" {
        let reason: String = batch["statusReason"]
            .as_str()
            .filter(|reason| !reason.is_empty())
            .or_else(|| {
                batch["container"]["reason"]
                    .as_str()
                    .filter(|reason| !reason.is_empty())
            })
            .unwrap_or("AWS Batch render job failed")
            .chars()
            .take(4000)
            .collect();
        detail["reason"] = json!(reason);
        return effects.publish("RenderFailed", &detail).await;
    }
    let result = effects
        .read_result(&format!("results/{attempt_id}/{batch_job_id}.json"))
        .await?;
    let render_seconds = result["renderSeconds"]
        .as_i64()
        .and_then(|duration| i32::try_from(duration).ok())
        .filter(|duration| *duration > 0);
    let Some(render_seconds) =
        render_seconds.filter(|_| result["version"] == 1)
    else {
        return Err("Invalid render result manifest".into());
    };
    detail["renderSeconds"] = json!(render_seconds);
    detail["outputKey"] = json!(format!("{output_prefix}{attempt_id}.mp4"));
    effects.publish("RenderCompleted", &detail).await
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let services: &Services = &gt_app::create_app_context().await?;
    let output_prefix = &services.output_prefix;
    run(service_fn(move |event: LambdaEvent<Value>| async move {
        report(&event.payload, services, output_prefix).await
    }))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[tokio::test]
    async fn reporter_starts_without_submission_settings() {
        use gt_app::ContextProvider;

        let config = serde_json::from_value(json!({
            "event_bus": "bus", "event_source": "render",
            "staging_bucket": "private", "output_prefix": "new/renders/"
        }))
        .unwrap();
        let aws = aws_config::SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .build();
        let services = Services::new(config, aws).await;
        assert_eq!(services.output_prefix, "new/renders/");
        assert_eq!(services.publisher.config.event_source, "render");
    }

    struct Fake {
        calls: RefCell<Vec<Value>>,
        result: Value,
    }

    impl Effects for Fake {
        async fn publish(
            &self,
            kind: &str,
            detail: &Value,
        ) -> Result<(), Error> {
            self.calls.borrow_mut().push(json!([kind, detail]));
            Ok(())
        }

        async fn read_result(&self, key: &str) -> Result<Value, Error> {
            self.calls.borrow_mut().push(json!(["read", key]));
            Ok(self.result.clone())
        }
    }

    fn terminal(status: &str) -> Value {
        json!({ "source": "aws.batch", "detail": {
            "status": status,
            "jobId": "batch-job",
            "statusReason": "Task failed to start",
            "parameters": { "render_id": "render-1", "attempt_id": "9382c7f4-28e5-406f-a669-b434e74fe4be" },
        } })
    }

    #[tokio::test]
    async fn translates_batch_terminal_events_without_postgres() {
        let effects = Fake {
            calls: RefCell::default(),
            result: json!({ "version": 1, "renderSeconds": 45 }),
        };
        report(&terminal("FAILED"), &effects, "renders/")
            .await
            .unwrap();
        report(&terminal("SUCCEEDED"), &effects, "renders/")
            .await
            .unwrap();
        assert_eq!(
            *effects.calls.borrow(),
            vec![
                json!(["RenderFailed", {
                    "version": 1, "renderId": "render-1", "batchJobId": "batch-job", "reason": "Task failed to start",
                }]),
                json!([
                    "read",
                    "results/9382c7f4-28e5-406f-a669-b434e74fe4be/batch-job.json"
                ]),
                json!(["RenderCompleted", {
                    "version": 1, "renderId": "render-1", "batchJobId": "batch-job", "renderSeconds": 45,
                    "outputKey": "renders/9382c7f4-28e5-406f-a669-b434e74fe4be.mp4",
                }]),
            ]
        );
    }

    #[tokio::test]
    async fn progress_cannot_claim_completion() {
        let effects = Fake {
            calls: RefCell::default(),
            result: Value::Null,
        };
        let mut request = json!({ "renderId": "render-1", "batchJobId": "batch-job", "percent": 50 });
        report(&request, &effects, "renders/").await.unwrap();
        request["percent"] = json!(100);
        assert!(report(&request, &effects, "renders/").await.is_err());
        assert_eq!(
            *effects.calls.borrow(),
            vec![json!(["RenderProgress", {
                "version": 1, "renderId": "render-1", "batchJobId": "batch-job", "percent": 50,
            }])]
        );
    }

    #[tokio::test]
    async fn completion_requires_a_current_result_manifest() {
        let effects = Fake {
            calls: RefCell::default(),
            result: json!({ "version": 2, "renderSeconds": 45 }),
        };
        assert!(
            report(&terminal("SUCCEEDED"), &effects, "renders/")
                .await
                .is_err()
        );
        assert_eq!(
            *effects.calls.borrow(),
            vec![json!([
                "read",
                "results/9382c7f4-28e5-406f-a669-b434e74fe4be/batch-job.json"
            ])]
        );
    }
}
