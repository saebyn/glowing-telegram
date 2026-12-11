use aws_sdk_eventbridge::{Client, types::PutEventsRequestEntry};
use lambda_runtime::Error;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
pub struct EventConfig {
    pub event_bus: String,
    pub event_source: String,
}

pub struct Publisher {
    pub client: Client,
    pub config: EventConfig,
}

impl Publisher {
    pub async fn publish(
        &self,
        kind: &str,
        detail: &Value,
    ) -> Result<(), Error> {
        let entry = PutEventsRequestEntry::builder()
            .event_bus_name(&self.config.event_bus)
            .source(&self.config.event_source)
            .detail_type(kind)
            .detail(detail.to_string())
            .build();
        let response = self.client.put_events().entries(entry).send().await?;
        if response.failed_entry_count() != 0 {
            let reason = response
                .entries()
                .first()
                .and_then(aws_sdk_eventbridge::types::PutEventsResultEntry::error_message)
                .unwrap_or("Could not publish render event");
            return Err(reason.into());
        }
        Ok(())
    }
}

#[must_use]
pub fn event_detail(render_id: &str, batch_job_id: &str) -> Value {
    json!({ "version": 1, "renderId": render_id, "batchJobId": batch_job_id })
}

#[must_use]
pub fn valid_render_id(value: &str) -> bool {
    !value.trim().is_empty() && value.encode_utf16().count() <= 256
}

#[must_use]
pub fn valid_batch_job_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
        })
}

pub fn init_tracing() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .without_time()
        .init();
}
