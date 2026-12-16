mod contracts;
mod oauth;
mod service;
#[cfg(test)]
mod service_tests;
mod storage;

use std::time::Duration;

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

#[derive(Deserialize)]
#[serde(tag = "service_role", rename_all = "lowercase")]
enum Config {
    Management(ConnectionConfig),
    Credentials(ConnectionConfig),
    Events {
        event_bus: String,
        event_source: String,
    },
}

#[derive(Deserialize)]
struct ConnectionConfig {
    table_name: String,
    token_key_id: String,
    oauth_client_secret_arn: String,
    redirect_uri: String,
}

type Connections = Service<AwsStore, Google>;

impl ConnectionConfig {
    fn service(
        self,
        aws: &aws_config::SdkConfig,
    ) -> std::result::Result<Connections, reqwest::Error> {
        Ok(Service {
            store: AwsStore {
                db: aws_sdk_dynamodb::Client::new(aws),
                kms: aws_sdk_kms::Client::new(aws),
                table_name: self.table_name,
                key_id: self.token_key_id,
            },
            provider: Google {
                secrets: aws_sdk_secretsmanager::Client::new(aws),
                secret_id: self.oauth_client_secret_arn,
                redirect_uri: self.redirect_uri,
                http: reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(Duration::from_secs(10))
                    .build()?,
            },
        })
    }
}

enum AppContext {
    Management(Connections),
    Credentials(Connections),
    Events {
        client: EventClient,
        bus: String,
        source: String,
    },
}

type Startup = std::result::Result<AppContext, reqwest::Error>;

impl gt_app::ContextProvider<Config> for Startup {
    fn new(
        config: Config,
        aws: aws_config::SdkConfig,
    ) -> impl Future<Output = Self> {
        std::future::ready(match config {
            Config::Management(api) => {
                api.service(&aws).map(AppContext::Management)
            }
            Config::Credentials(api) => {
                api.service(&aws).map(AppContext::Credentials)
            }
            Config::Events {
                event_bus,
                event_source,
            } => Ok(AppContext::Events {
                client: EventClient::new(&aws),
                bus: event_bus,
                source: event_source,
            }),
        })
    }
}

#[tokio::main]
async fn main() -> std::result::Result<(), Error> {
    // Never log payloads, authorization URLs, provider response bodies or credentials.
    let context = &gt_app::create_app_context::<Startup, Config>().await??;
    let (service, management) = match context {
        AppContext::Management(service) => (service, true),
        AppContext::Credentials(service) => (service, false),
        AppContext::Events {
            client,
            bus,
            source,
        } => {
            return run(service_fn(move |event: LambdaEvent<StreamEvent>| async move {
                for record in event.payload.records {
                    if publish(client, bus, source, &record).await.is_err() {
                        tracing::error!("Connection event delivery failed");
                        return Ok::<_, Error>(json!({"batchItemFailures": [
                            {"itemIdentifier": record.dynamodb.sequence_number}
                        ]}));
                    }
                }
                Ok::<_, Error>(json!({"batchItemFailures": []}))
            })).await;
        }
    };
    run(service_fn(move |event: LambdaEvent<Value>| async move {
        let result = if management {
            match serde_json::from_value::<Request<Management>>(event.payload)
            {
                Ok(request) => service.management(request).await,
                Err(_) => Err(Fault::InvalidRequest),
            }
        } else {
            match serde_json::from_value::<Request<Credentials>>(event.payload)
            {
                Ok(request) => service.credentials(request).await,
                Err(_) => Err(Fault::InvalidRequest),
            }
        };
        if matches!(result, Err(Fault::ServiceUnavailable)) {
            tracing::error!("Connection operation failed");
        }
        Ok::<_, Error>(envelope(result))
    }))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn each_role_starts_with_only_its_own_settings() {
        use gt_app::ContextProvider;

        let aws = aws_config::SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .build();
        let config = serde_json::from_value(json!({
            "service_role": "events", "event_bus": "bus", "event_source": "connections"
        })).unwrap();
        let publisher = Startup::new(config, aws.clone()).await.unwrap();
        assert!(matches!(publisher, AppContext::Events { bus, source, .. }
            if bus == "bus" && source == "connections"));

        for role in ["management", "credentials"] {
            let config = serde_json::from_value(json!({
                "service_role": role, "table_name": "connections",
                "token_key_id": "key", "oauth_client_secret_arn": "secret",
                "redirect_uri": "https://example.test/callback"
            }))
            .unwrap();
            let context = Startup::new(config, aws.clone()).await.unwrap();
            assert!(matches!(
                (role, context),
                ("management", AppContext::Management(_))
                    | ("credentials", AppContext::Credentials(_))
            ));
        }
    }

    #[test]
    fn missing_settings_and_unknown_roles_fail_at_startup() {
        for config in [
            json!({"service_role": "other"}),
            json!({"service_role": "events", "event_bus": "bus"}),
            json!({"service_role": "credentials", "table_name": "connections"}),
            json!({"service_role": "management", "event_bus": "bus", "event_source": "events"}),
        ] {
            assert!(serde_json::from_value::<Config>(config).is_err());
        }
    }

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
