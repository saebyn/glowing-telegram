//! Glowing Telegram uses one channel per authenticated owner.
use super::structs::AppContext;
use aws_sdk_lambda::primitives::Blob;
use axum::{Json, http::StatusCode};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

pub type Error = (StatusCode, Json<Value>);
pub type Result<T> = std::result::Result<T, Error>;

pub fn failure(code: &str) -> Error {
    let status = match code {
        "AUTHORIZATION_INVALID"
        | "CHANNEL_UNAVAILABLE"
        | "REFRESH_TOKEN_MISSING"
        | "INSUFFICIENT_SCOPES"
        | "INVALID_REQUEST" => StatusCode::BAD_REQUEST,
        "CHANNEL_MISMATCH" | "CONFLICT" | "MULTIPLE_CONNECTIONS" => {
            StatusCode::CONFLICT
        }
        _ => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error":"YOUTUBE_UNAVAILABLE"})),
            );
        }
    };
    (status, Json(json!({ "error": code })))
}

// Return only the documented, public response fields to the browser.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    pub id: String,
    pub channel_id: String,
    pub channel_title: String,
    pub status: String,
}

#[derive(Deserialize)]
struct Page {
    connections: Vec<Connection>,
    cursor: Option<String>,
}

impl Page {
    fn single(mut self) -> Result<Option<Connection>> {
        if self.cursor.is_some() || self.connections.len() > 1 {
            return Err(failure("MULTIPLE_CONNECTIONS"));
        }
        Ok(self.connections.pop())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Authorization {
    pub attempt_id: String,
    pub authorization_url: String,
}

fn decode<T: DeserializeOwned>(payload: &[u8]) -> Result<T> {
    let body: Value = serde_json::from_slice(payload)
        .map_err(|_| failure("SERVICE_UNAVAILABLE"))?;
    if body["ok"] != true {
        return Err(failure(
            body["error"]["code"].as_str().unwrap_or_default(),
        ));
    }
    serde_json::from_value(body["result"].clone())
        .map_err(|_| failure("SERVICE_UNAVAILABLE"))
}

impl AppContext {
    pub async fn invoke<T: DeserializeOwned>(
        &self,
        request: Value,
    ) -> Result<T> {
        let response = self
            .lambda
            .invoke()
            .function_name(&self.management)
            .payload(Blob::new(request.to_string()))
            .send()
            .await
            .map_err(|_| failure("SERVICE_UNAVAILABLE"))?;
        if response.function_error().is_some() {
            return Err(failure("SERVICE_UNAVAILABLE"));
        }
        decode(
            response
                .payload()
                .ok_or_else(|| failure("SERVICE_UNAVAILABLE"))?
                .as_ref(),
        )
    }

    pub async fn connection(&self, owner: &str) -> Result<Option<Connection>> {
        self.invoke::<Page>(
            json!({"operation":"listConnections", "ownerId":owner}),
        )
        .await?
        .single()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_is_public_and_ambiguous_channels_are_rejected() {
        let row = json!({
            "id":"c", "ownerId":"owner", "channelId":"channel", "channelTitle":"Title",
            "status":"connected", "accessToken":"secret", "refreshToken":"secret"
        });
        let page = |rows: Value| {
            decode::<Page>(
                json!({"ok":true,"result":{
                    "connections":rows, "cursor":null
                }})
                .to_string()
                .as_bytes(),
            )
            .unwrap()
            .single()
        };
        assert!(page(json!([])).unwrap().is_none());
        let public = page(json!([row])).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(public).unwrap(),
            json!({
                "id":"c", "channelId":"channel", "channelTitle":"Title", "status":"connected"
            })
        );
        assert!(page(json!([row, row])).is_err());
    }

    #[test]
    fn errors_do_not_echo_provider_responses() {
        let (status, Json(body)) = decode::<Value>(
            br#"{"ok":false,"error":{"code":"provider text"}}"#,
        )
        .unwrap_err();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, json!({"error":"YOUTUBE_UNAVAILABLE"}));
        assert_eq!(failure("CHANNEL_MISMATCH").0, StatusCode::CONFLICT);
    }
}
