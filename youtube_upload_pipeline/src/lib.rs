//! Shared configuration and event format for the two upload Lambdas.
use aws_sdk_eventbridge::{Client, types::PutEventsRequestEntry};
use lambda_runtime::Error;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Deserialize)]
pub struct Config {
    pub event_bus: String,
    pub event_source: String,
    pub staging_bucket: String,
    pub job_queue: String,
    pub job_definition: String,
}

impl Config {
    /// Publish a single status update.
    ///
    /// # Errors
    /// Returns an error if `EventBridge` rejects the request or the entry.
    pub async fn publish(
        &self,
        client: &Client,
        kind: &str,
        detail: &Value,
    ) -> Result<(), Error> {
        let entry = PutEventsRequestEntry::builder()
            .event_bus_name(&self.event_bus)
            .source(&self.event_source)
            .detail_type(kind)
            .detail(detail.to_string())
            .build();
        let response = client.put_events().entries(entry).send().await?;
        if response.failed_entry_count() != 0 {
            return Err("Upload event delivery failed".into());
        }
        Ok(())
    }
}

#[must_use]
pub fn event_detail(upload_id: &str, job_id: &str) -> Value {
    json!({ "version": 1, "uploadId": upload_id, "batchJobId": job_id })
}

#[must_use]
pub fn canonical_uuid(value: &str) -> bool {
    Uuid::parse_str(value).is_ok_and(|uuid| uuid.to_string() == value)
}

#[must_use]
pub fn identifier(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub fn init_tracing() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .without_time()
        .init();
}
