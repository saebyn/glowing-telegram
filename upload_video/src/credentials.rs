use aws_sdk_lambda::primitives::Blob;
use serde_json::{Value, json};
use types::Episode;

const RECONNECT: &str =
    "Reconnect YouTube in your profile and queue the upload again";
const UNAVAILABLE: &str =
    "YouTube credentials temporarily unavailable. Retry later";
const INVALID_TARGET: &str =
    "Missing or mismatched YouTube connection. Check the upload target";

#[derive(Debug, PartialEq, Eq)]
pub enum CredentialError {
    Reconnect,
    InvalidTarget,
    Unavailable,
}

pub struct Target<'a> {
    pub owner: &'a str,
    pub connection: &'a str,
    pub channel: &'a str,
}

impl<'a> Target<'a> {
    pub fn from_episode(episode: &'a Episode) -> Result<Self, &'static str> {
        let field = |value: &'a Option<String>| {
            value
                .as_deref()
                .filter(|s| !s.is_empty())
                .ok_or(INVALID_TARGET)
        };
        Ok(Self {
            owner: field(&episode.user_id)?,
            connection: field(&episode.youtube_connection_id)?,
            channel: field(&episode.youtube_channel_id)?,
        })
    }

    fn request(&self, force_refresh: bool) -> Value {
        let mut request = json!({ "operation":"getAccessToken", "ownerId":self.owner, "connectionId":self.connection });
        if force_refresh {
            request["forceRefresh"] = json!(true);
        }
        request
    }

    fn decode(&self, payload: &[u8]) -> Result<String, CredentialError> {
        let body: Value = serde_json::from_slice(payload)
            .map_err(|_| CredentialError::Unavailable)?;
        if body["ok"] != true {
            return Err(match body["error"]["code"].as_str() {
                Some(
                    "REAUTHORIZATION_REQUIRED"
                    | "INSUFFICIENT_SCOPES"
                    | "CONNECTION_DISCONNECTED",
                ) => CredentialError::Reconnect,
                Some("CONNECTION_NOT_FOUND" | "CHANNEL_MISMATCH") => {
                    CredentialError::InvalidTarget
                }
                _ => CredentialError::Unavailable,
            });
        }
        if body["result"]["channelId"] != self.channel {
            return Err(CredentialError::InvalidTarget);
        }
        body["result"]["accessToken"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or(CredentialError::Unavailable)
    }

    pub async fn token(
        &self,
        context: &crate::AppContext,
    ) -> Result<String, &'static str> {
        self.fetch(
            &context.lambda_client,
            &context.config.youtube_credentials_function,
            false,
        )
        .await
        .map_err(|reason| match reason {
            CredentialError::Reconnect => RECONNECT,
            CredentialError::InvalidTarget => INVALID_TARGET,
            CredentialError::Unavailable => UNAVAILABLE,
        })
    }

    pub async fn fetch(
        &self,
        client: &aws_sdk_lambda::Client,
        function: &str,
        force_refresh: bool,
    ) -> Result<String, CredentialError> {
        let response = client
            .invoke()
            .function_name(function)
            .payload(Blob::new(self.request(force_refresh).to_string()))
            .send()
            .await
            .map_err(|_| CredentialError::Unavailable)?;
        if response.function_error().is_some() {
            return Err(CredentialError::Unavailable);
        }
        self.decode(
            response
                .payload()
                .ok_or(CredentialError::Unavailable)?
                .as_ref(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_only_the_admitted_owner_connection_and_channel() {
        let mut episode: Episode = serde_json::from_value(json!({
            "user_id":"owner",
            "youtube_connection_id":"connection",
            "youtube_channel_id":"channel"
        }))
        .unwrap();
        let target = Target::from_episode(&episode).unwrap();
        assert_eq!(
            target.request(false),
            json!({"operation":"getAccessToken","ownerId":"owner","connectionId":"connection"})
        );
        assert_eq!(target.request(true)["forceRefresh"], true);
        let response = |channel| {
            json!({"ok":true,"result":{"accessToken":"token","channelId":channel}}).to_string()
        };
        assert_eq!(
            target.decode(response("channel").as_bytes()).unwrap(),
            "token"
        );
        assert_eq!(
            target.decode(response("different").as_bytes()),
            Err(CredentialError::InvalidTarget)
        );
        assert_eq!(
            target.decode(
                br#"{"ok":false,"error":{"code":"REAUTHORIZATION_REQUIRED"}}"#
            ),
            Err(CredentialError::Reconnect)
        );
        assert_eq!(
            target.decode(
                br#"{"ok":false,"error":{"code":"PROVIDER_UNAVAILABLE"}}"#
            ),
            Err(CredentialError::Unavailable)
        );
        episode.youtube_connection_id = None;
        assert!(Target::from_episode(&episode).is_err());
    }
}
