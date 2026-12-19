use std::collections::HashMap;

use async_trait::async_trait;
use aws_sdk_dynamodb::{
    Client, operation::put_item::PutItemError, types::AttributeValue,
};
use aws_sdk_kms::{Client as KmsClient, primitives::Blob};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_dynamo::aws_sdk_dynamodb_1::{from_item, to_item};
use uuid::Uuid;

use crate::contracts::{ConnectionRecord, Fault, Result, now};

#[derive(Clone)]
pub struct Key {
    pub owner: String,
    pub kind: &'static str,
    pub id: Uuid,
}

impl Key {
    pub fn new(owner: &str, kind: &'static str, id: Uuid) -> Self {
        Self {
            owner: owner.to_owned(),
            kind,
            id,
        }
    }
    fn pk(&self) -> String {
        format!("OWNER#{}", self.owner)
    }
    fn sk(&self) -> String {
        format!("{}#{}", self.kind, self.id)
    }
    fn attributes(&self) -> HashMap<String, AttributeValue> {
        HashMap::from([
            ("pk".to_owned(), AttributeValue::S(self.pk())),
            ("sk".to_owned(), AttributeValue::S(self.sk())),
        ])
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Stored<T> {
    pub write_version: u64,
    #[serde(flatten)]
    pub data: T,
}

// One production store; the interface allows deterministic local race tests.
#[async_trait]
pub trait Store: Send + Sync {
    async fn get<T: DeserializeOwned + Send>(
        &self,
        key: &Key,
    ) -> Result<Option<Stored<T>>>;
    async fn put<T: Serialize + Sync>(
        &self,
        key: &Key,
        data: &T,
        previous: Option<u64>,
        check_expiry: bool,
    ) -> Result<u64>;
    async fn list(
        &self,
        owner: &str,
        cursor: Option<Uuid>,
    ) -> Result<(Vec<ConnectionRecord>, Option<Uuid>)>;
    async fn encrypt(
        &self,
        key: &Key,
        purpose: &str,
        plaintext: &str,
    ) -> Result<String>;
    async fn decrypt(
        &self,
        key: &Key,
        purpose: &str,
        ciphertext: &str,
    ) -> Result<String>;
}

pub struct AwsStore {
    pub db: Client,
    pub kms: KmsClient,
    pub table_name: String,
    pub key_id: String,
}

fn context(key: &Key, purpose: &str) -> HashMap<String, String> {
    HashMap::from([
        ("ownerId".to_owned(), key.owner.clone()),
        ("recordId".to_owned(), key.id.to_string()),
        ("purpose".to_owned(), purpose.to_owned()),
        ("service".to_owned(), "youtube-connections".to_owned()),
    ])
}

#[async_trait]
impl Store for AwsStore {
    async fn get<T: DeserializeOwned + Send>(
        &self,
        key: &Key,
    ) -> Result<Option<Stored<T>>> {
        let output = self
            .db
            .get_item()
            .table_name(&self.table_name)
            .set_key(Some(key.attributes()))
            .consistent_read(true)
            .send()
            .await
            .map_err(|_| Fault::ServiceUnavailable)?;
        output
            .item
            .map(|item| from_item(item).map_err(|_| Fault::ServiceUnavailable))
            .transpose()
    }

    async fn put<T: Serialize + Sync>(
        &self,
        key: &Key,
        data: &T,
        previous: Option<u64>,
        check_expiry: bool,
    ) -> Result<u64> {
        let version = previous.unwrap_or(0) + 1;
        let mut item: HashMap<String, AttributeValue> = to_item(Stored {
            write_version: version,
            data,
        })
        .map_err(|_| Fault::ServiceUnavailable)?;
        item.extend(key.attributes());
        let mut request = self
            .db
            .put_item()
            .table_name(&self.table_name)
            .set_item(Some(item));
        if let Some(old) = previous {
            request = request
                .expression_attribute_names("#v", "writeVersion")
                .expression_attribute_values(
                    ":old",
                    AttributeValue::N(old.to_string()),
                );
            if check_expiry {
                request = request
                    .condition_expression("#v = :old AND #expiry > :now")
                    .expression_attribute_names("#expiry", "expiresAt")
                    .expression_attribute_values(
                        ":now",
                        AttributeValue::N(now().to_string()),
                    );
            } else {
                request = request.condition_expression("#v = :old");
            }
        } else {
            request = request.condition_expression("attribute_not_exists(pk)");
        }
        request.send().await.map_err(|error| {
            if error.as_service_error().is_some_and(
                PutItemError::is_conditional_check_failed_exception,
            ) {
                Fault::Conflict
            } else {
                Fault::ServiceUnavailable
            }
        })?;
        Ok(version)
    }

    async fn list(
        &self,
        owner: &str,
        cursor: Option<Uuid>,
    ) -> Result<(Vec<ConnectionRecord>, Option<Uuid>)> {
        let response = self
            .db
            .query()
            .table_name(&self.table_name)
            .key_condition_expression(
                "#pk = :pk AND begins_with(#sk, :prefix)",
            )
            .expression_attribute_names("#pk", "pk")
            .expression_attribute_names("#sk", "sk")
            .expression_attribute_values(
                ":pk",
                AttributeValue::S(format!("OWNER#{owner}")),
            )
            .expression_attribute_values(
                ":prefix",
                AttributeValue::S("CONNECTION#".to_owned()),
            )
            .set_exclusive_start_key(
                cursor
                    .map(|id| Key::new(owner, "CONNECTION", id).attributes()),
            )
            .limit(50)
            .consistent_read(true)
            .send()
            .await
            .map_err(|_| Fault::ServiceUnavailable)?;
        let records = response
            .items
            .unwrap_or_default()
            .into_iter()
            .map(|item| {
                let stored: Stored<ConnectionRecord> =
                    from_item(item).map_err(|_| Fault::ServiceUnavailable)?;
                Ok(stored.data)
            })
            .collect::<Result<Vec<_>>>()?;
        let cursor = response
            .last_evaluated_key
            .as_ref()
            .and_then(|key| key.get("sk"))
            .and_then(|attr| attr.as_s().ok())
            .and_then(|sk| sk.strip_prefix("CONNECTION#"))
            .and_then(|id| Uuid::parse_str(id).ok());
        Ok((records, cursor))
    }

    async fn encrypt(
        &self,
        key: &Key,
        purpose: &str,
        plaintext: &str,
    ) -> Result<String> {
        if plaintext.len() > 4096 {
            return Err(Fault::CredentialTooLarge);
        }
        let result = self
            .kms
            .encrypt()
            .key_id(&self.key_id)
            .plaintext(Blob::new(plaintext.as_bytes()))
            .set_encryption_context(Some(context(key, purpose)))
            .send()
            .await
            .map_err(|_| Fault::ServiceUnavailable)?;
        result
            .ciphertext_blob()
            .map(|blob| STANDARD.encode(blob.as_ref()))
            .ok_or(Fault::ServiceUnavailable)
    }

    async fn decrypt(
        &self,
        key: &Key,
        purpose: &str,
        ciphertext: &str,
    ) -> Result<String> {
        let bytes = STANDARD
            .decode(ciphertext)
            .map_err(|_| Fault::ServiceUnavailable)?;
        let result = self
            .kms
            .decrypt()
            .key_id(&self.key_id)
            .ciphertext_blob(Blob::new(bytes))
            .set_encryption_context(Some(context(key, purpose)))
            .send()
            .await
            .map_err(|_| Fault::ServiceUnavailable)?;
        String::from_utf8(
            result
                .plaintext()
                .ok_or(Fault::ServiceUnavailable)?
                .as_ref()
                .to_vec(),
        )
        .map_err(|_| Fault::ServiceUnavailable)
    }
}
