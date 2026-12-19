use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Fault {
    InvalidRequest,
    ConnectionNotFound,
    ConnectionDisconnected,
    ReauthorizationRequired,
    InsufficientScopes,
    AuthorizationInvalid,
    RefreshTokenMissing,
    ChannelMismatch,
    ChannelUnavailable,
    RefreshInProgress,
    Conflict,
    ProviderUnavailable,
    ServiceUnavailable,
    #[serde(rename = "OAUTH_CONFIGURATION_ERROR")]
    OAuthConfigurationError,
    CredentialTooLarge,
}

pub type Result<T> = std::result::Result<T, Fault>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request<T> {
    pub owner_id: String,
    #[serde(flatten)]
    pub operation: T,
}

#[derive(Deserialize)]
#[serde(
    tag = "operation",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Management {
    BeginAuthorization {
        connection_id: Option<Uuid>,
    },
    CompleteAuthorization {
        attempt_id: Uuid,
        state: String,
        code: String,
    },
    CheckConnection {
        connection_id: Uuid,
    },
    GetConnection {
        connection_id: Uuid,
    },
    ListConnections {
        cursor: Option<Uuid>,
    },
    DisconnectConnection {
        connection_id: Uuid,
    },
}

#[derive(Deserialize)]
#[serde(
    tag = "operation",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Credentials {
    GetAccessToken {
        connection_id: Uuid,
        #[serde(default)]
        force_refresh: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Connected,
    ReauthorizationRequired,
    Disconnected,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    pub id: Uuid,
    pub owner_id: String,
    pub channel_id: String,
    pub channel_title: String,
    pub status: Status,
    pub granted_scopes: Vec<String>,
    pub revision: u64,
    pub connected_at: String,
    pub updated_at: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthorizationAttempt {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub expected_revision: u64,
    pub state_hash: String,
    pub verifier: Option<String>,
    pub expires_at: i64,
    pub consumed: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lease {
    pub id: Uuid,
    pub expires_at: i64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionRecord {
    #[serde(flatten)]
    pub public: Connection,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_expires_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_lease: Option<Lease>,
}

impl ConnectionRecord {
    pub fn clear_credentials(&mut self, status: Status) {
        self.public.status = status;
        self.public.revision += 1;
        self.public.updated_at = timestamp(now());
        self.access_token = None;
        self.refresh_token = None;
        self.token_expires_at = None;
        self.refresh_lease = None;
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthorizationResponse {
    pub authorization_url: String,
    pub attempt_id: Uuid,
    pub connection_id: Uuid,
    pub expires_at: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionPage {
    pub connections: Vec<Connection>,
    pub cursor: Option<Uuid>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessTokenResponse {
    pub access_token: String,
    pub expires_at: String,
    pub channel_id: String,
    pub revision: u64,
}

pub fn now() -> i64 {
    Utc::now().timestamp()
}

pub fn timestamp(epoch: i64) -> String {
    DateTime::from_timestamp(epoch, 0)
        .expect("validated epoch")
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn validate_owner(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(Fault::InvalidRequest);
    }
    Ok(())
}

pub const fn validate_text(value: &str) -> Result<()> {
    if value.is_empty() || value.len() > 8192 {
        return Err(Fault::InvalidRequest);
    }
    Ok(())
}
