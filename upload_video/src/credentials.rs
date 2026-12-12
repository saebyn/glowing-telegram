use aws_sdk_lambda::primitives::Blob;
use serde_json::{Value, json};
use types::Episode;

const RECONNECT: &str =
    "Reconnect YouTube in your profile and queue the upload again";
const UNAVAILABLE: &str =
    "YouTube credentials temporarily unavailable. Retry later";
const INVALID_TARGET: &str =
    "Missing or mismatched YouTube connection. Check the upload target";

pub struct Target<'a> {
    owner: &'a str,
    connection: &'a str,
    channel: &'a str,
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

    fn request(&self) -> Value {
        json!({ "operation":"getAccessToken", "ownerId":self.owner, "connectionId":self.connection })
    }

    fn decode(&self, payload: &[u8]) -> Result<String, &'static str> {
        let body: Value =
            serde_json::from_slice(payload).map_err(|_| UNAVAILABLE)?;
        if body["ok"] != true {
            return Err(match body["error"]["code"].as_str() {
                Some(
                    "REAUTHORIZATION_REQUIRED"
                    | "INSUFFICIENT_SCOPES"
                    | "CONNECTION_DISCONNECTED",
                ) => RECONNECT,
                Some("CONNECTION_NOT_FOUND") => INVALID_TARGET,
                _ => UNAVAILABLE,
            });
        }
        if body["result"]["channelId"] != self.channel {
            return Err(INVALID_TARGET);
        }
        body["result"]["accessToken"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or(UNAVAILABLE)
    }

    pub async fn token(
        &self,
        context: &crate::AppContext,
    ) -> Result<String, &'static str> {
        let response = context
            .lambda_client
            .invoke()
            .function_name(&context.config.youtube_credentials_function)
            .payload(Blob::new(self.request().to_string()))
            .send()
            .await
            .map_err(|_| UNAVAILABLE)?;
        if response.function_error().is_some() {
            return Err(UNAVAILABLE);
        }
        self.decode(response.payload().ok_or(UNAVAILABLE)?.as_ref())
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
            target.request(),
            json!({"operation":"getAccessToken","ownerId":"owner","connectionId":"connection"})
        );
        let response = |channel| {
            json!({"ok":true,"result":{"accessToken":"token","channelId":channel}}).to_string()
        };
        assert_eq!(
            target.decode(response("channel").as_bytes()).unwrap(),
            "token"
        );
        assert_eq!(
            target.decode(response("different").as_bytes()),
            Err(INVALID_TARGET)
        );
        assert_eq!(
            target.decode(
                br#"{"ok":false,"error":{"code":"REAUTHORIZATION_REQUIRED"}}"#
            ),
            Err(RECONNECT)
        );
        assert_eq!(
            target.decode(
                br#"{"ok":false,"error":{"code":"PROVIDER_UNAVAILABLE"}}"#
            ),
            Err(UNAVAILABLE)
        );
        episode.youtube_connection_id = None;
        assert!(Target::from_episode(&episode).is_err());
    }
}
