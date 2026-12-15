use aws_sdk_s3::operation::get_object::GetObjectError;
use lambda_runtime::{Error, LambdaEvent, run, service_fn};
use serde_json::{Value, json};
use youtube_upload_pipeline::{
    Config, canonical_uuid, event_detail, identifier,
};

trait Effects: Sync {
    fn read_result(
        &self,
        key: &str,
    ) -> impl Future<Output = Result<Option<Value>, Error>> + Send;
    fn publish(
        &self,
        kind: &str,
        detail: &Value,
    ) -> impl Future<Output = Result<(), Error>> + Send;
}

struct Services {
    config: Config,
    s3: aws_sdk_s3::Client,
    events: aws_sdk_eventbridge::Client,
}

impl gt_app::ContextProvider<Config> for Services {
    fn new(
        config: Config,
        aws: aws_config::SdkConfig,
    ) -> impl Future<Output = Self> {
        std::future::ready(Self {
            config,
            s3: aws_sdk_s3::Client::new(&aws),
            events: aws_sdk_eventbridge::Client::new(&aws),
        })
    }
}

impl Effects for Services {
    async fn read_result(&self, key: &str) -> Result<Option<Value>, Error> {
        let result = self
            .s3
            .get_object()
            .bucket(&self.config.staging_bucket)
            .key(key)
            .send()
            .await;
        match result {
            Ok(response) => {
                let body = response.body.collect().await?.into_bytes();
                Ok(Some(serde_json::from_slice(&body)?))
            }
            Err(error)
                if error
                    .as_service_error()
                    .is_some_and(GetObjectError::is_no_such_key) =>
            {
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn publish(&self, kind: &str, detail: &Value) -> Result<(), Error> {
        self.config.publish(&self.events, kind, detail).await
    }
}

async fn report(
    event: &Value,
    effects: &impl Effects,
    config: &Config,
) -> Result<(), Error> {
    let job = &event["detail"];
    if event["source"] != "aws.batch"
        || job["jobDefinition"] != config.job_definition
        || job["jobQueue"] != config.job_queue
        || !matches!(job["status"].as_str(), Some("SUCCEEDED" | "FAILED"))
    {
        return Ok(());
    }
    let upload_id = job["parameters"]["upload_id"]
        .as_str()
        .filter(|id| canonical_uuid(id))
        .ok_or("Invalid upload ID")?;
    let job_id = job["jobId"]
        .as_str()
        .filter(|id| identifier(id))
        .ok_or("Invalid Batch job ID")?;

    // The worker may have recorded a confirmed video before exiting with an error.
    // Never include raw Batch reasons or provider responses in host events.
    let mut detail = event_detail(upload_id, job_id);
    let key = format!("results/{upload_id}/{job_id}.json");
    let result = effects.read_result(&key).await?.unwrap_or_else(
        || json!({"version": 1, "failureCode": "OUTCOME_UNKNOWN"}),
    );
    if result["version"] != 1 {
        return Err("Invalid upload result version".into());
    }
    let kind = match (result.get("videoId"), result.get("failureCode")) {
        (Some(Value::String(id)), None) if identifier(id) => {
            detail["videoId"] = json!(id);
            "YouTubeUploadCompleted"
        }
        (None, Some(Value::String(code)))
            if matches!(
                code.as_str(),
                "REAUTHORIZATION_REQUIRED"
                    | "CHANNEL_MISMATCH"
                    | "CREDENTIALS_UNAVAILABLE"
                    | "MEDIA_UNAVAILABLE"
                    | "UPLOAD_REJECTED"
                    | "OUTCOME_UNKNOWN"
            ) =>
        {
            detail["failureCode"] = json!(code);
            "YouTubeUploadFailed"
        }
        _ => return Err("Invalid upload result".into()),
    };
    effects.publish(kind, &detail).await
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let services: &Services = &gt_app::create_app_context().await?;
    run(service_fn(move |event: LambdaEvent<Value>| async move {
        report(&event.payload, services, &services.config).await
    }))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Mutex;

    const UPLOAD: &str = "9382c7f4-28e5-406f-a669-b434e74fe4be";

    #[derive(Default)]
    struct Fake {
        result: Option<Value>,
        calls: Mutex<Vec<Value>>,
        read_fails: bool,
        delivery_fails: bool,
    }

    impl Effects for Fake {
        async fn read_result(
            &self,
            key: &str,
        ) -> Result<Option<Value>, Error> {
            self.calls.lock().await.push(json!(["read", key]));
            if self.read_fails {
                return Err("storage unavailable".into());
            }
            Ok(self.result.clone())
        }

        async fn publish(
            &self,
            kind: &str,
            detail: &Value,
        ) -> Result<(), Error> {
            self.calls.lock().await.push(json!([kind, detail]));
            if self.delivery_fails {
                return Err("delivery failed".into());
            }
            Ok(())
        }
    }

    fn terminal(status: &str) -> Value {
        json!({"source": "aws.batch", "detail": {
            "jobQueue": "queue", "jobDefinition": "definition", "jobId": "batch-1",
            "parameters": {"upload_id": UPLOAD}, "status": status,
            "statusReason": "sensitive data",
        }})
    }

    fn config() -> Config {
        Config {
            event_bus: "bus".into(),
            event_source: "pipeline".into(),
            staging_bucket: "private".into(),
            job_queue: "queue".into(),
            job_definition: "definition".into(),
        }
    }

    #[tokio::test]
    async fn confirmed_video_survives_a_later_worker_failure() {
        let effects = Fake {
            result: Some(
                json!({"version": 1, "videoId": "real-id", "raw": "sensitive"}),
            ),
            ..Fake::default()
        };
        report(&terminal("FAILED"), &effects, &config())
            .await
            .unwrap();
        assert_eq!(
            effects.calls.into_inner(),
            [
                json!(["read", format!("results/{UPLOAD}/batch-1.json")]),
                json!(["YouTubeUploadCompleted", {
                    "version": 1, "uploadId": UPLOAD, "batchJobId": "batch-1", "videoId": "real-id",
                }]),
            ]
        );
    }

    #[tokio::test]
    async fn batch_success_alone_never_confirms_a_video() {
        for (result, code) in [
            (
                Some(
                    json!({"version": 1, "failureCode": "REAUTHORIZATION_REQUIRED"}),
                ),
                "REAUTHORIZATION_REQUIRED",
            ),
            (None, "OUTCOME_UNKNOWN"),
        ] {
            let effects = Fake {
                result,
                ..Fake::default()
            };
            report(&terminal("SUCCEEDED"), &effects, &config())
                .await
                .unwrap();
            assert_eq!(
                effects.calls.into_inner()[1],
                json!(["YouTubeUploadFailed", {
                    "version": 1, "uploadId": UPLOAD, "batchJobId": "batch-1", "failureCode": code,
                }])
            );
        }
    }

    #[tokio::test]
    async fn ignore_unrelated_jobs_and_reject_bad_ids_before_reading_s3() {
        let effects = Fake::default();
        for field in ["jobDefinition", "jobQueue", "status"] {
            let mut event = terminal("SUCCEEDED");
            event["detail"][field] = json!("other");
            report(&event, &effects, &config()).await.unwrap();
        }
        let mut event = terminal("FAILED");
        event["source"] = json!("other");
        report(&event, &effects, &config()).await.unwrap();
        for path in ["/detail/jobId", "/detail/parameters/upload_id"] {
            let mut event = terminal("FAILED");
            *event.pointer_mut(path).unwrap() = json!("../");
            assert!(report(&event, &effects, &config()).await.is_err());
        }
        assert_eq!(effects.calls.into_inner(), Vec::<Value>::new());
    }

    #[tokio::test]
    async fn malformed_results_are_never_published() {
        for result in [
            json!({"version": 1}),
            json!({"version": 2, "videoId": "id"}),
            json!({"version": 1, "videoId": ""}),
            json!({"version": 1, "failureCode": "secret"}),
            json!({"version": 1, "videoId": "id", "failureCode": "OUTCOME_UNKNOWN"}),
        ] {
            let effects = Fake {
                result: Some(result),
                ..Fake::default()
            };
            assert!(
                report(&terminal("SUCCEEDED"), &effects, &config())
                    .await
                    .is_err()
            );
            assert_eq!(effects.calls.into_inner().len(), 1);
        }
    }

    #[tokio::test]
    async fn storage_and_delivery_errors_propagate_for_retry() {
        let effects = Fake {
            read_fails: true,
            ..Fake::default()
        };
        assert!(
            report(&terminal("FAILED"), &effects, &config())
                .await
                .is_err()
        );
        assert_eq!(effects.calls.into_inner().len(), 1);
        let effects = Fake {
            delivery_fails: true,
            ..Fake::default()
        };
        assert!(
            report(&terminal("FAILED"), &effects, &config())
                .await
                .is_err()
        );
        assert_eq!(effects.calls.into_inner().len(), 2);
    }
}
