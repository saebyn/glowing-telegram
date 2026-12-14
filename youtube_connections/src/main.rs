mod contracts;
mod oauth;
mod service;
#[cfg(test)]
mod service_tests;
mod storage;

use std::{env, sync::Arc, time::Duration};

use aws_config::BehaviorVersion;
use aws_sdk_eventbridge::{
    Client as EventClient, types::PutEventsRequestEntry,
};
use lambda_runtime::{Error, LambdaEvent, run, service_fn};
use serde::Deserialize;
use serde_json::{Value, json};

use contracts::{Credentials, Fault, Management, Request, Result};
use oauth::Google;
use service::Service;
use storage::AwsStore;

#[derive(Deserialize)]
struct StreamEvent {
    #[serde(rename = "Records")]
    records: Vec<StreamRecord>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StreamRecord {
    event_name: String,
    dynamodb: StreamData,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StreamData {
    sequence_number: String,
    new_image: Option<Image>,
    old_image: Option<Image>,
}

#[derive(Deserialize)]
struct Image {
    sk: StringAttribute,
    revision: Option<NumberAttribute>,
    #[serde(rename = "ownerId")]
    owner_id: Option<StringAttribute>,
    id: Option<StringAttribute>,
    #[serde(rename = "channelId")]
    channel_id: Option<StringAttribute>,
    status: Option<StringAttribute>,
}

#[derive(Deserialize)]
struct StringAttribute {
    #[serde(rename = "S")]
    value: String,
}

#[derive(Deserialize)]
struct NumberAttribute {
    #[serde(rename = "N")]
    value: String,
}

fn event_detail(record: &StreamRecord) -> Result<Option<Value>> {
    if !matches!(record.event_name.as_str(), "INSERT" | "MODIFY") {
        return Ok(None);
    }
    let image = record
        .dynamodb
        .new_image
        .as_ref()
        .ok_or(Fault::ServiceUnavailable)?;
    if !image.sk.value.starts_with("CONNECTION#") {
        return Ok(None);
    }
    let revision = image.revision.as_ref().ok_or(Fault::ServiceUnavailable)?;
    if record
        .dynamodb
        .old_image
        .as_ref()
        .and_then(|i| i.revision.as_ref())
        .is_some_and(|old| old.value == revision.value)
    {
        return Ok(None);
    }
    let number = revision
        .value
        .parse::<u64>()
        .map_err(|_| Fault::ServiceUnavailable)?;
    let owner = image.owner_id.as_ref().ok_or(Fault::ServiceUnavailable)?;
    let id = image.id.as_ref().ok_or(Fault::ServiceUnavailable)?;
    let channel =
        image.channel_id.as_ref().ok_or(Fault::ServiceUnavailable)?;
    let status = image.status.as_ref().ok_or(Fault::ServiceUnavailable)?;
    Ok(Some(json!({
        "version": 1, "ownerId": owner.value, "connectionId": id.value, "channelId": channel.value,
        "revision": number, "status": status.value,
    })))
}

async fn publish(
    client: &EventClient,
    bus: &str,
    source: &str,
    record: &StreamRecord,
) -> Result<()> {
    if let Some(detail) = event_detail(record)? {
        let entry = PutEventsRequestEntry::builder()
            .event_bus_name(bus)
            .source(source)
            .detail_type("YouTubeConnectionChanged")
            .detail(detail.to_string())
            .build();
        let response = client
            .put_events()
            .entries(entry)
            .send()
            .await
            .map_err(|_| Fault::ServiceUnavailable)?;
        if response.failed_entry_count() != 0 {
            return Err(Fault::ServiceUnavailable);
        }
    }
    Ok(())
}

fn envelope(result: Result<Value>) -> Value {
    match result {
        Ok(value) => json!({"ok": true, "result": value}),
        Err(error) => json!({"ok": false, "error": {"code": error}}),
    }
}

#[tokio::main]
async fn main() -> std::result::Result<(), Error> {
    // Never log payloads, authorization URLs, provider response bodies or credentials.
    tracing_subscriber::fmt()
        .with_target(false)
        .without_time()
        .init();
    let config = aws_config::defaults(BehaviorVersion::latest()).load().await;
    let role = env::var("SERVICE_ROLE")?;
    if role == "events" {
        let client = Arc::new(EventClient::new(&config));
        let bus = Arc::new(env::var("EVENT_BUS")?);
        let source = Arc::new(env::var("EVENT_SOURCE")?);
        return run(service_fn(move |event: LambdaEvent<StreamEvent>| {
            let client = Arc::clone(&client);
            let bus = Arc::clone(&bus);
            let source = Arc::clone(&source);
            async move {
                for record in event.payload.records {
                    if publish(&client, &bus, &source, &record).await.is_err()
                    {
                        tracing::error!("Connection event delivery failed");
                        return Ok::<_, Error>(json!({"batchItemFailures": [
                            {"itemIdentifier": record.dynamodb.sequence_number}
                        ]}));
                    }
                }
                Ok::<_, Error>(json!({"batchItemFailures": []}))
            }
        }))
        .await;
    }

    if !matches!(role.as_str(), "management" | "credentials") {
        return Err("Unknown connection service role".into());
    }
    let service = Arc::new(Service {
        store: AwsStore {
            db: aws_sdk_dynamodb::Client::new(&config),
            kms: aws_sdk_kms::Client::new(&config),
            table_name: env::var("TABLE_NAME")?,
            key_id: env::var("TOKEN_KEY_ID")?,
        },
        provider: Google {
            secrets: aws_sdk_secretsmanager::Client::new(&config),
            secret_id: env::var("OAUTH_CLIENT_SECRET_ARN")?,
            redirect_uri: env::var("REDIRECT_URI")?,
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .build()?,
        },
    });
    run(service_fn(move |event: LambdaEvent<Value>| {
        let service = Arc::clone(&service);
        let management = role == "management";
        async move {
            let result = if management {
                match serde_json::from_value::<Request<Management>>(
                    event.payload,
                ) {
                    Ok(request) => service.management(request).await,
                    Err(_) => Err(Fault::InvalidRequest),
                }
            } else {
                match serde_json::from_value::<Request<Credentials>>(
                    event.payload,
                ) {
                    Ok(request) => service.credentials(request).await,
                    Err(_) => Err(Fault::InvalidRequest),
                }
            };
            if matches!(result, Err(Fault::ServiceUnavailable)) {
                tracing::error!("Connection operation failed");
            }
            Ok::<_, Error>(envelope(result))
        }
    }))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_contracts_are_separate() {
        let request = json!({
            "operation": "getAccessToken", "ownerId": "owner-a",
            "connectionId": "a69d835e-5f76-4dfa-9a51-89aa6b54fe36"
        });
        assert!(
            serde_json::from_value::<Request<Credentials>>(request.clone())
                .is_ok()
        );
        assert!(
            serde_json::from_value::<Request<Management>>(request).is_err()
        );
        let request = json!({
            "operation": "beginAuthorization", "ownerId": "owner-a"
        });
        assert!(
            serde_json::from_value::<Request<Management>>(request.clone())
                .is_ok()
        );
        assert!(
            serde_json::from_value::<Request<Credentials>>(request).is_err()
        );
    }

    #[test]
    fn only_public_lifecycle_fields_are_emitted() {
        let record = json!({
            "eventName": "MODIFY",
            "dynamodb": {
                "SequenceNumber": "1",
                "OldImage": {"sk": {"S": "CONNECTION#x"}, "revision": {"N": "1"}},
                "NewImage": {
                    "sk": {"S": "CONNECTION#x"}, "revision": {"N": "2"},
                    "ownerId": {"S": "owner-a"}, "id": {"S": "x"},
                    "channelId": {"S": "channel"}, "status": {"S": "connected"},
                    "accessToken": {"S": "private"}, "refreshToken": {"S": "private"}
                }
            }
        });
        let parsed = serde_json::from_value(record.clone()).unwrap();
        assert_eq!(
            event_detail(&parsed).unwrap().unwrap(),
            json!({
                "version": 1, "ownerId": "owner-a", "connectionId": "x", "channelId": "channel",
                "revision": 2, "status": "connected",
            })
        );
        let mut record = record;
        record["dynamodb"]["OldImage"]["revision"]["N"] = json!("2");
        assert!(
            event_detail(&serde_json::from_value(record).unwrap())
                .unwrap()
                .is_none()
        );
    }
}
