use aws_sdk_s3::{error::ProvideErrorMetadata, primitives::ByteStream};
use lambda_runtime::{Error, LambdaEvent, run, service_fn};
use serde::Deserialize;
use serde_json::{Value, json};
use youtube_upload_pipeline::{
    Config, canonical_uuid, event_detail, identifier,
};

const SUBMITTED: &str = "YouTubeUploadSubmitted";

#[derive(Deserialize)]
struct StartConfig {
    #[serde(flatten)]
    pipeline: Config,
    input_prefix: String,
    failure_queue: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    upload_id: String,
    owner_id: String,
    channel_id: String,
    connection_id: String,
    input_key: String,
    metadata: Metadata,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Metadata {
    title: String,
    category_id: String,
    privacy_status: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default, rename = "notifySubscribers")]
    _notify_subscribers: bool,
}

fn valid_text(text: &str) -> bool {
    !text.contains(['<', '>', '\0'])
}

impl Metadata {
    fn valid(&self) -> bool {
        // YouTube counts separators and quotes around tags containing spaces.
        let tag_len = self
            .tags
            .iter()
            .map(|t| t.chars().count() + if t.contains(' ') { 2 } else { 0 })
            .sum::<usize>()
            + self.tags.len().saturating_sub(1);
        valid_text(&self.title)
            && !self.title.trim().is_empty()
            && self.title.chars().count() <= 100
            && valid_text(&self.description)
            && self.description.len() <= 5000
            && (1..=9).contains(&self.category_id.len())
            && !self.category_id.starts_with('0')
            && self.category_id.bytes().all(|b| b.is_ascii_digit())
            && matches!(
                self.privacy_status.as_str(),
                "private" | "unlisted" | "public"
            )
            && self
                .tags
                .iter()
                .all(|tag| valid_text(tag) && !tag.trim().is_empty())
            && tag_len <= 500
    }
}

fn valid_key(key: &str, prefix: &str) -> bool {
    !prefix.is_empty()
        && prefix.ends_with('/')
        && key.starts_with(prefix)
        && key.len() <= 1024
        && key.strip_suffix(".mp4").is_some_and(|path| {
            path.split('/').all(|part| {
                !part.is_empty()
                    && !part.starts_with('.')
                    && part.bytes().all(|b| {
                        b.is_ascii_alphanumeric()
                            || matches!(b, b'_' | b'-' | b'.')
                    })
            })
        })
}

fn validate(request: &Value, prefix: &str) -> Option<String> {
    // Serde also accepts positional sequences for structs. Require JSON objects.
    if !request.is_object() || !request["metadata"].is_object() {
        return None;
    }
    let input = Request::deserialize(request).ok()?;
    (canonical_uuid(&input.upload_id)
        && canonical_uuid(&input.connection_id)
        && identifier(&input.owner_id)
        && identifier(&input.channel_id)
        && valid_key(&input.input_key, prefix)
        && input.metadata.valid())
    .then_some(input.upload_id)
}

enum Reservation {
    Created,
    AlreadyUsed,
}

trait Effects: Sync {
    fn reserve(
        &self,
        key: &str,
        manifest: &Value,
    ) -> impl Future<Output = Result<Reservation, Error>> + Send;
    fn submit(
        &self,
        upload_id: &str,
    ) -> impl Future<Output = Result<String, Error>> + Send;
    fn publish_submitted(
        &self,
        detail: &Value,
    ) -> impl Future<Output = Result<(), Error>> + Send;
    fn queue_submission_event(
        &self,
        detail: &Value,
    ) -> impl Future<Output = Result<(), Error>> + Send;
}

struct Services {
    config: StartConfig,
    batch: aws_sdk_batch::Client,
    s3: aws_sdk_s3::Client,
    sqs: aws_sdk_sqs::Client,
    events: aws_sdk_eventbridge::Client,
}

impl gt_app::ContextProvider<StartConfig> for Services {
    fn new(
        config: StartConfig,
        aws: aws_config::SdkConfig,
    ) -> impl Future<Output = Self> {
        std::future::ready(Self {
            config,
            // SubmitJob has no idempotency token.
            batch: aws_sdk_batch::Client::from_conf(
                aws_sdk_batch::config::Builder::from(&aws)
                    .retry_config(
                        aws_sdk_batch::config::retry::RetryConfig::standard()
                            .with_max_attempts(1),
                    )
                    .build(),
            ),
            s3: aws_sdk_s3::Client::new(&aws),
            sqs: aws_sdk_sqs::Client::new(&aws),
            events: aws_sdk_eventbridge::Client::new(&aws),
        })
    }
}

impl Effects for Services {
    async fn reserve(
        &self,
        key: &str,
        manifest: &Value,
    ) -> Result<Reservation, Error> {
        let result = self
            .s3
            .put_object()
            .bucket(&self.config.pipeline.staging_bucket)
            .key(key)
            .if_none_match("*")
            .content_type("application/json")
            .body(ByteStream::from(serde_json::to_vec(manifest)?))
            .send()
            .await;
        match result {
            Ok(_) => Ok(Reservation::Created),
            Err(error)
                if error
                    .as_service_error()
                    .and_then(ProvideErrorMetadata::code)
                    == Some("PreconditionFailed") =>
            {
                Ok(Reservation::AlreadyUsed)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn submit(&self, upload_id: &str) -> Result<String, Error> {
        let response = self
            .batch
            .submit_job()
            .job_name(format!("youtube-{upload_id}"))
            .job_queue(&self.config.pipeline.job_queue)
            .job_definition(&self.config.pipeline.job_definition)
            .parameters("upload_id", upload_id)
            .send()
            .await?;
        Ok(response.job_id().unwrap_or_default().to_owned())
    }

    async fn publish_submitted(&self, detail: &Value) -> Result<(), Error> {
        self.config
            .pipeline
            .publish(&self.events, SUBMITTED, detail)
            .await
    }

    async fn queue_submission_event(
        &self,
        detail: &Value,
    ) -> Result<(), Error> {
        self.sqs
            .send_message()
            .queue_url(&self.config.failure_queue)
            .message_body(
                json!({
                    "source": self.config.pipeline.event_source,
                    "detail-type": SUBMITTED, "detail": detail,
                })
                .to_string(),
            )
            .send()
            .await?;
        Ok(())
    }
}

async fn start(
    mut request: Value,
    effects: &impl Effects,
    prefix: &str,
) -> Result<Value, Error> {
    let Some(upload_id) = validate(&request, prefix) else {
        return Ok(json!({"rejected": "INVALID_REQUEST"}));
    };
    // Reserve before submitting. A lost Batch response must never cause a second upload.
    request["version"] = json!(1);
    let key = format!("inputs/{upload_id}.json");
    if matches!(
        effects.reserve(&key, &request).await?,
        Reservation::AlreadyUsed
    ) {
        return Ok(json!({"unconfirmed": "UPLOAD_ID_ALREADY_USED"}));
    }

    let batch_job_id = effects.submit(&upload_id).await?;
    if !identifier(&batch_job_id) {
        return Err("Batch did not return a valid job ID".into());
    }
    let detail = event_detail(&upload_id, &batch_job_id);
    // Delivery errors cannot undo an accepted job. Always return its ID.
    if effects.publish_submitted(&detail).await.is_err() {
        tracing::error!(%batch_job_id, "Failed to publish YouTubeUploadSubmitted");
        if effects.queue_submission_event(&detail).await.is_err() {
            tracing::error!(%batch_job_id, "Failed to queue YouTubeUploadSubmitted");
        }
    }
    Ok(json!({"batchJobId": batch_job_id}))
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let services: &Services = &gt_app::create_app_context().await?;
    run(service_fn(move |event: LambdaEvent<Value>| async move {
        start(event.payload, services, &services.config.input_prefix).await
    }))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Mutex;

    const UPLOAD: &str = "9382c7f4-28e5-406f-a669-b434e74fe4be";

    #[tokio::test]
    async fn starter_disables_batch_retries_even_when_the_sdk_enables_them() {
        use gt_app::ContextProvider;

        let config = serde_json::from_value(json!({
            "event_bus": "bus", "event_source": "pipeline",
            "job_queue": "queue", "job_definition": "definition",
            "staging_bucket": "private", "input_prefix": "renders/",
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
        assert_eq!(
            services
                .batch
                .config()
                .retry_config()
                .unwrap()
                .max_attempts(),
            1
        );
        assert_eq!(
            services.s3.config().retry_config().unwrap().max_attempts(),
            3
        );
    }

    fn request() -> Value {
        json!({
            "uploadId": UPLOAD, "ownerId": "owner", "channelId": "expected-channel",
            "connectionId": "678d4829-9b2a-4af2-b760-f91b1f048fb0",
            "inputKey": "renders/episode.mp4",
            "metadata": {"title": "Demo", "categoryId": "20", "privacyStatus": "private"},
        })
    }

    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<Value>>,
        submit_timeout: bool,
        delivery_fails: bool,
    }

    impl Effects for Fake {
        async fn reserve(
            &self,
            key: &str,
            manifest: &Value,
        ) -> Result<Reservation, Error> {
            let mut calls = self.calls.lock().await;
            let used = calls
                .iter()
                .any(|call| call[0] == "reserve" && call[1] == key);
            calls.push(json!(["reserve", key, manifest]));
            Ok(if used {
                Reservation::AlreadyUsed
            } else {
                Reservation::Created
            })
        }

        async fn submit(&self, upload_id: &str) -> Result<String, Error> {
            self.calls.lock().await.push(json!(["submit", upload_id]));
            if self.submit_timeout {
                return Err("timeout".into());
            }
            Ok("batch-1".into())
        }

        async fn publish_submitted(
            &self,
            detail: &Value,
        ) -> Result<(), Error> {
            self.calls.lock().await.push(json!(["publish", detail]));
            if self.delivery_fails {
                return Err("delivery failed".into());
            }
            Ok(())
        }

        async fn queue_submission_event(
            &self,
            detail: &Value,
        ) -> Result<(), Error> {
            self.calls.lock().await.push(json!(["queue", detail]));
            Ok(())
        }
    }

    #[tokio::test]
    async fn only_correlation_leaves_staging() {
        for privacy in ["private", "unlisted", "public"] {
            let effects = Fake::default();
            let mut input = request();
            input["metadata"]["privacyStatus"] = json!(privacy);
            input["metadata"]["tags"] = json!(["two words"]);
            input["metadata"]["notifySubscribers"] = json!(true);
            let response =
                start(input.clone(), &effects, "renders/").await.unwrap();
            assert_eq!(response, json!({"batchJobId": "batch-1"}));
            input["version"] = json!(1);
            assert_eq!(
                effects.calls.into_inner(),
                [
                    json!(["reserve", format!("inputs/{UPLOAD}.json"), input]),
                    json!(["submit", UPLOAD]),
                    json!(["publish", {"version": 1, "uploadId": UPLOAD, "batchJobId": "batch-1"}]),
                ]
            );
        }
    }

    #[tokio::test]
    async fn reject_unsafe_requests_before_reserving_an_id() {
        let effects = Fake::default();
        for (key, value) in [
            ("ownerId", json!("")),
            ("channelId", Value::Null),
            ("connectionId", json!("bad")),
            ("uploadId", json!(UPLOAD.to_uppercase())),
            ("uploadId", json!("../")),
            ("accessToken", json!("unsafe")),
            ("inputBucket", json!("other")),
            ("version", json!(1)),
            (
                "metadata",
                json!({"title": "Missing privacy", "categoryId": "20"}),
            ),
            ("inputKey", json!("other/a.mp4")),
            ("inputKey", json!("renders/../a.mp4")),
            ("inputKey", json!("renders/a.m3u8")),
            ("inputKey", json!("renders/a.mp4?key=x")),
            ("inputKey", json!("s3://renders/a.mp4")),
            ("inputKey", json!("renders/.mp4")),
        ] {
            let mut input = request();
            input[key] = value;
            assert_eq!(
                start(input, &effects, "renders/").await.unwrap(),
                json!({"rejected": "INVALID_REQUEST"}),
                "{key}"
            );
        }
        assert_eq!(effects.calls.into_inner(), Vec::<Value>::new());
    }

    #[test]
    fn check_metadata_types_and_youtube_limits() {
        let mut input = request();
        input["metadata"]["title"] = json!("é".repeat(100));
        input["metadata"]["description"] = json!("é".repeat(2500));
        input["metadata"]["tags"] = json!(["a b", "x".repeat(494)]);
        assert!(validate(&input, "renders/").is_some());
        for (key, value) in [
            ("privacyStatus", json!("PUBLIC")),
            ("title", json!(" ")),
            ("title", json!("x".repeat(101))),
            ("title", json!("<unsafe>")),
            ("description", json!("é".repeat(2501))),
            ("tags", json!(["a b", "x".repeat(495)])),
            ("tags", json!([" "])),
            ("notifySubscribers", json!("false")),
            ("categoryId", json!("0")),
            ("categoryId", json!("01")),
            ("unexpected", json!("field")),
        ] {
            let mut invalid = input.clone();
            invalid["metadata"][key] = value;
            assert!(validate(&invalid, "renders/").is_none(), "{key}");
        }
    }

    #[tokio::test]
    async fn lost_response_cannot_trigger_a_second_submission() {
        let effects = Fake {
            submit_timeout: true,
            ..Fake::default()
        };
        assert!(start(request(), &effects, "renders/").await.is_err());
        assert_eq!(
            start(request(), &effects, "renders/").await.unwrap(),
            json!({"unconfirmed": "UPLOAD_ID_ALREADY_USED"})
        );
        let calls = effects.calls.into_inner();
        let operations: Vec<_> =
            calls.iter().map(|call| call[0].as_str().unwrap()).collect();
        assert_eq!(operations, ["reserve", "submit", "reserve"]);
    }

    #[tokio::test]
    async fn failed_submission_event_is_queued_without_losing_the_job_id() {
        let effects = Fake {
            delivery_fails: true,
            ..Fake::default()
        };
        assert_eq!(
            start(request(), &effects, "renders/").await.unwrap(),
            json!({"batchJobId": "batch-1"})
        );
        let detail = event_detail(UPLOAD, "batch-1");
        assert_eq!(
            effects.calls.into_inner()[2..],
            [json!(["publish", detail]), json!(["queue", detail])]
        );
    }
}
