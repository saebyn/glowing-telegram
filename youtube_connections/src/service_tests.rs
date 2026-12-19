use std::{
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    contracts::{ConnectionRecord, Fault, Result, Status, now},
    oauth::{Channel, ChannelSnippet, Provider, Tokens},
    service::Service,
    storage::{Key, Store, Stored},
};

#[derive(Default)]
struct Memory {
    items: Mutex<HashMap<(String, String, Uuid), Value>>,
}

fn key_id(key: &Key) -> (String, String, Uuid) {
    (key.owner.clone(), key.kind.to_owned(), key.id)
}

#[async_trait]
impl Store for Memory {
    async fn get<T: DeserializeOwned + Send>(
        &self,
        key: &Key,
    ) -> Result<Option<Stored<T>>> {
        Ok(self
            .items
            .lock()
            .unwrap()
            .get(&key_id(key))
            .cloned()
            .map(|value| serde_json::from_value(value).unwrap()))
    }

    async fn put<T: Serialize + Sync>(
        &self,
        key: &Key,
        data: &T,
        previous: Option<u64>,
        check_expiry: bool,
    ) -> Result<u64> {
        let mut items = self.items.lock().unwrap();
        let old = items.get(&key_id(key));
        let version = old.and_then(|v| v["writeVersion"].as_u64());
        if version != previous
            || (check_expiry
                && old
                    .and_then(|v| v["expiresAt"].as_i64())
                    .is_none_or(|expiry| expiry <= now()))
        {
            return Err(Fault::Conflict);
        }
        let next = previous.unwrap_or(0) + 1;
        items.insert(
            key_id(key),
            serde_json::to_value(Stored {
                write_version: next,
                data,
            })
            .unwrap(),
        );
        drop(items);
        Ok(next)
    }

    async fn list(
        &self,
        owner: &str,
        _: Option<Uuid>,
    ) -> Result<(Vec<ConnectionRecord>, Option<Uuid>)> {
        let items = self.items.lock().unwrap();
        Ok((
            items
                .iter()
                .filter(|((record_owner, kind, _), _)| {
                    record_owner == owner && kind == "CONNECTION"
                })
                .map(|(_, value)| {
                    serde_json::from_value::<Stored<ConnectionRecord>>(
                        value.clone(),
                    )
                    .unwrap()
                    .data
                })
                .collect(),
            None,
        ))
    }

    async fn encrypt(
        &self,
        key: &Key,
        purpose: &str,
        plaintext: &str,
    ) -> Result<String> {
        Ok(json!([key.owner, key.id, purpose, plaintext]).to_string())
    }
    async fn decrypt(
        &self,
        key: &Key,
        purpose: &str,
        ciphertext: &str,
    ) -> Result<String> {
        let parts: Value = serde_json::from_str(ciphertext).unwrap();
        assert_eq!(parts[0], json!(key.owner));
        assert_eq!(parts[1], json!(key.id));
        assert_eq!(parts[2], json!(purpose));
        Ok(parts[3].as_str().unwrap().to_owned())
    }
}

struct Google {
    channel: Mutex<String>,
    scopes: Mutex<String>,
    failure: Mutex<Option<Fault>>,
    refreshes: AtomicUsize,
}

impl Default for Google {
    fn default() -> Self {
        Self {
            channel: Mutex::new("UC-original".to_owned()),
            scopes: Mutex::new("https://www.googleapis.com/auth/youtube.upload https://www.googleapis.com/auth/youtube.readonly".to_owned()),
            failure: Mutex::new(None),
            refreshes: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl Provider for Google {
    async fn authorization_url(&self, state: &str, _: &str) -> Result<String> {
        Ok(state.to_owned())
    }
    async fn exchange(&self, _: &str, _: &str) -> Result<Tokens> {
        Ok(Tokens {
            access_token: "original".to_owned(),
            refresh_token: Some("refresh".to_owned()),
            expires_in: 3600,
            scope: Some(self.scopes.lock().unwrap().clone()),
        })
    }
    async fn refresh(&self, _: &str) -> Result<Tokens> {
        self.refreshes.fetch_add(1, Ordering::SeqCst);
        let failure = *self.failure.lock().unwrap();
        if let Some(failure) = failure {
            return Err(failure);
        }
        Ok(Tokens {
            access_token: "updated".to_owned(),
            refresh_token: None,
            expires_in: 3600,
            scope: None,
        })
    }
    async fn channel(&self, _: &str) -> Result<Channel> {
        Ok(Channel {
            id: self.channel.lock().unwrap().clone(),
            snippet: ChannelSnippet {
                title: "Test".to_owned(),
            },
        })
    }
}

type TestService = Service<Memory, Google>;

fn service() -> TestService {
    Service {
        store: Memory::default(),
        provider: Google::default(),
    }
}

async fn connect(service: &TestService) -> Key {
    let attempt = service.begin("owner-a", None).await.unwrap();
    service
        .complete(
            "owner-a",
            attempt.attempt_id,
            &attempt.authorization_url,
            "code",
        )
        .await
        .unwrap();
    Key::new("owner-a", "CONNECTION", attempt.connection_id)
}

async fn record(service: &TestService, key: &Key) -> Stored<ConnectionRecord> {
    service.store.get(key).await.unwrap().unwrap()
}

async fn expire(service: &TestService, key: &Key) {
    let mut current = record(service, key).await;
    current.data.token_expires_at = Some(now() - 1);
    service
        .store
        .put(key, &current.data, Some(current.write_version), false)
        .await
        .unwrap();
}

#[tokio::test]
async fn callback_is_owner_bound_and_single_use() {
    let service = service();
    let a = service.begin("owner-a", None).await.unwrap();
    assert_eq!(
        service
            .complete("owner-b", a.attempt_id, &a.authorization_url, "code")
            .await
            .err(),
        Some(Fault::AuthorizationInvalid)
    );
    assert_eq!(
        service
            .complete("owner-a", a.attempt_id, "wrong", "code")
            .await
            .err(),
        Some(Fault::AuthorizationInvalid)
    );
    service
        .complete("owner-a", a.attempt_id, &a.authorization_url, "code")
        .await
        .unwrap();
    assert_eq!(
        service
            .complete("owner-a", a.attempt_id, &a.authorization_url, "code")
            .await
            .err(),
        Some(Fault::AuthorizationInvalid)
    );
    let foreign = Key::new("owner-b", "CONNECTION", a.connection_id);
    assert_eq!(
        service.access(&foreign, false).await.err(),
        Some(Fault::ConnectionNotFound)
    );
    assert_eq!(
        service.disconnect(&foreign).await.err(),
        Some(Fault::ConnectionNotFound)
    );
    assert!(
        service
            .store
            .list("owner-b", None)
            .await
            .unwrap()
            .0
            .is_empty()
    );
}

#[tokio::test]
async fn abandoned_and_mismatched_reconnect_preserve_credentials() {
    let service = service();
    let key = connect(&service).await;
    let before = record(&service, &key).await;
    let a = service.begin("owner-a", Some(key.id)).await.unwrap();
    assert_eq!(
        record(&service, &key).await.write_version,
        before.write_version
    );
    *service.provider.channel.lock().unwrap() = "different".to_owned();
    assert_eq!(
        service
            .complete("owner-a", a.attempt_id, &a.authorization_url, "code")
            .await
            .err(),
        Some(Fault::ChannelMismatch)
    );
    assert_eq!(
        record(&service, &key).await.write_version,
        before.write_version
    );
}

#[tokio::test]
async fn expired_token_refreshes_and_caches() {
    let service = service();
    let key = connect(&service).await;
    expire(&service, &key).await;
    assert_eq!(
        service.access(&key, false).await.unwrap().access_token,
        "updated"
    );
    assert_eq!(
        service.access(&key, false).await.unwrap().access_token,
        "updated"
    );
    assert_eq!(service.provider.refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(record(&service, &key).await.data.public.revision, 1);
}

#[tokio::test]
async fn transient_failure_and_revoked_grant_are_distinct() {
    let service = service();
    let key = connect(&service).await;
    expire(&service, &key).await;
    *service.provider.failure.lock().unwrap() =
        Some(Fault::ProviderUnavailable);
    assert_eq!(
        service.access(&key, false).await.err(),
        Some(Fault::ProviderUnavailable)
    );
    assert_eq!(
        record(&service, &key).await.data.public.status,
        Status::Connected
    );
    *service.provider.failure.lock().unwrap() =
        Some(Fault::ReauthorizationRequired);
    assert_eq!(
        service.access(&key, false).await.err(),
        Some(Fault::ReauthorizationRequired)
    );
    assert_eq!(
        record(&service, &key).await.data.public.status,
        Status::ReauthorizationRequired
    );
    let a = service.begin("owner-a", Some(key.id)).await.unwrap();
    let restored = service
        .complete("owner-a", a.attempt_id, &a.authorization_url, "code")
        .await
        .unwrap();
    assert_eq!(restored.id, key.id);
    assert_eq!(restored.revision, 3);
}

#[tokio::test]
async fn stale_reconnect_and_refresh_writes_cannot_undo_disconnect() {
    let service = service();
    let key = connect(&service).await;
    let old = record(&service, &key).await;
    let a = service.begin("owner-a", Some(key.id)).await.unwrap();
    service.disconnect(&key).await.unwrap();
    assert_eq!(
        service
            .store
            .put(&key, &old.data, Some(old.write_version), false)
            .await,
        Err(Fault::Conflict)
    );
    assert_eq!(
        service
            .complete("owner-a", a.attempt_id, &a.authorization_url, "code")
            .await
            .err(),
        Some(Fault::Conflict)
    );
    assert_eq!(
        service.access(&key, false).await.err(),
        Some(Fault::ConnectionDisconnected)
    );
}

#[tokio::test]
async fn preflight_checks_offline_access_without_returning_secrets() {
    let service = service();
    let key = connect(&service).await;
    let check = |owner| {
        serde_json::from_value(json!({
        "operation": "checkConnection", "ownerId": owner, "connectionId": key.id,
    })).unwrap()
    };
    assert_eq!(
        service.management(check("owner-b")).await,
        Err(Fault::ConnectionNotFound)
    );
    assert_eq!(
        service.management(check("owner-a")).await.unwrap(),
        json!({"channelId": "UC-original", "revision": 1})
    );
    assert_eq!(service.provider.refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(
        service.access(&key, false).await.unwrap().access_token,
        "updated"
    );
    assert_eq!(service.provider.refreshes.load(Ordering::SeqCst), 1);
    *service.provider.failure.lock().unwrap() =
        Some(Fault::ReauthorizationRequired);
    assert_eq!(
        service.management(check("owner-a")).await,
        Err(Fault::ReauthorizationRequired)
    );
}

#[tokio::test]
async fn different_connections_and_refresh_leases_are_independent() {
    let service = service();
    let first = connect(&service).await;
    let second = connect(&service).await;
    let mut leased = record(&service, &first).await;
    leased.data.refresh_lease = Some(crate::contracts::Lease {
        id: Uuid::new_v4(),
        expires_at: now() + 90,
    });
    service
        .store
        .put(&first, &leased.data, Some(leased.write_version), false)
        .await
        .unwrap();
    assert_eq!(
        service.access(&first, true).await.err(),
        Some(Fault::RefreshInProgress)
    );
    assert!(service.access(&second, true).await.is_ok());
    let list = service
        .management(
            serde_json::from_value(json!({
                "operation": "listConnections", "ownerId": first.owner,
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list["connections"].as_array().unwrap().len(), 2);
    for public in list["connections"].as_array().unwrap() {
        assert_eq!(public["ownerId"], first.owner);
        for private in ["accessToken", "refreshToken", "refreshLease"] {
            assert!(public.get(private).is_none());
        }
    }
}

#[tokio::test]
async fn dynamodb_round_trip_matches_stream_types_and_conditional_keys() {
    use aws_sdk_dynamodb::types::AttributeValue;
    use serde_dynamo::aws_sdk_dynamodb_1::{from_item, to_item};

    let service = service();
    let key = connect(&service).await;
    let mut item: HashMap<String, AttributeValue> =
        to_item(record(&service, &key).await).unwrap();
    assert_eq!(item["ownerId"], AttributeValue::S(key.owner.clone()));
    assert_eq!(item["id"], AttributeValue::S(key.id.to_string()));
    assert_eq!(item["writeVersion"], AttributeValue::N("1".into()));
    assert_eq!(item["revision"], AttributeValue::N("1".into()));
    assert_eq!(item["status"], AttributeValue::S("connected".into()));
    item.insert(
        "sk".into(),
        AttributeValue::S(format!("CONNECTION#{}", key.id)),
    );
    let decoded: Stored<ConnectionRecord> = from_item(item).unwrap();
    assert_eq!(decoded.data.public.id, key.id);
    assert!(decoded.data.refresh_token.is_some());
}
