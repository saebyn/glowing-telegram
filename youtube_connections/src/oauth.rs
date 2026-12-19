use async_trait::async_trait;
use aws_sdk_secretsmanager::Client as SecretsClient;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::{TryRng, rngs::SysRng};
use reqwest::{Client, Url};
use serde::{Deserialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::contracts::{Fault, Result, now};

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const CHANNEL_URL: &str = "https://www.googleapis.com/youtube/v3/channels";
const SCOPES: [&str; 2] = [
    "https://www.googleapis.com/auth/youtube.upload",
    "https://www.googleapis.com/auth/youtube.readonly",
];

pub fn random_secret(length: usize) -> Result<String> {
    let mut bytes = vec![0; length];
    SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| Fault::ServiceUnavailable)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub fn digest(value: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(value.as_bytes()))
}

pub fn state_matches(expected: &str, actual: &str) -> bool {
    bool::from(expected.as_bytes().ct_eq(digest(actual).as_bytes()))
}

pub fn required_scopes(value: &str) -> Result<Vec<String>> {
    let mut scopes: Vec<_> =
        value.split_whitespace().map(str::to_owned).collect();
    if !SCOPES
        .iter()
        .all(|required| scopes.iter().any(|s| s == required))
    {
        return Err(Fault::InsufficientScopes);
    }
    scopes.sort();
    scopes.dedup();
    Ok(scopes)
}

#[derive(Deserialize)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: i64,
    pub scope: Option<String>,
}

impl Tokens {
    pub fn expires_at(&self) -> Result<i64> {
        if self.access_token.is_empty()
            || !(1..=86_400).contains(&self.expires_in)
        {
            return Err(Fault::ProviderUnavailable);
        }
        Ok(now() + self.expires_in)
    }
}

#[derive(Deserialize)]
pub struct Channel {
    pub id: String,
    pub snippet: ChannelSnippet,
}

#[derive(Deserialize)]
pub struct ChannelSnippet {
    pub title: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Channels {
    items: Vec<Channel>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct ClientConfig {
    client_id: String,
    client_secret: String,
}

#[derive(Deserialize)]
struct ProviderError {
    error: Option<String>,
}

#[async_trait]
pub trait Provider: Send + Sync {
    async fn authorization_url(
        &self,
        state: &str,
        verifier: &str,
    ) -> Result<String>;
    async fn exchange(&self, code: &str, verifier: &str) -> Result<Tokens>;
    async fn refresh(&self, refresh_token: &str) -> Result<Tokens>;
    async fn channel(&self, access_token: &str) -> Result<Channel>;
}

pub struct Google {
    pub secrets: SecretsClient,
    pub secret_id: String,
    pub redirect_uri: String,
    pub http: Client,
}

impl Google {
    async fn config(&self) -> Result<ClientConfig> {
        let secret = self
            .secrets
            .get_secret_value()
            .secret_id(&self.secret_id)
            .send()
            .await
            .map_err(|_| Fault::ServiceUnavailable)?;
        let config: ClientConfig = serde_json::from_str(
            secret
                .secret_string()
                .ok_or(Fault::OAuthConfigurationError)?,
        )
        .map_err(|_| Fault::OAuthConfigurationError)?;
        if config.client_id.is_empty() || config.client_secret.is_empty() {
            return Err(Fault::OAuthConfigurationError);
        }
        Ok(config)
    }

    async fn response<T: DeserializeOwned>(
        response: reqwest::Response,
        refresh: bool,
        channel: bool,
    ) -> Result<T> {
        let status = response.status();
        if status.is_success() {
            return response
                .json()
                .await
                .map_err(|_| Fault::ProviderUnavailable);
        }
        let provider_error = response
            .json::<ProviderError>()
            .await
            .ok()
            .and_then(|e| e.error);
        Err(match provider_error.as_deref() {
            Some(
                "invalid_client"
                | "unauthorized_client"
                | "redirect_uri_mismatch"
                | "invalid_scope",
            ) => Fault::OAuthConfigurationError,
            Some("invalid_grant") if refresh => Fault::ReauthorizationRequired,
            Some("invalid_grant") => Fault::AuthorizationInvalid,
            _ if channel && status.as_u16() == 401 => {
                Fault::AuthorizationInvalid
            }
            _ => Fault::ProviderUnavailable,
        })
    }
}

#[async_trait]
impl Provider for Google {
    async fn authorization_url(
        &self,
        state: &str,
        verifier: &str,
    ) -> Result<String> {
        let config = self.config().await?;
        let mut url = Url::parse(AUTH_URL)
            .map_err(|_| Fault::OAuthConfigurationError)?;
        url.query_pairs_mut()
            .append_pair("client_id", &config.client_id)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("scope", &SCOPES.join(" "))
            .append_pair("state", state)
            .append_pair("access_type", "offline")
            .append_pair("prompt", "consent")
            .append_pair("code_challenge", &digest(verifier))
            .append_pair("code_challenge_method", "S256");
        Ok(url.to_string())
    }

    async fn exchange(&self, code: &str, verifier: &str) -> Result<Tokens> {
        let config = self.config().await?;
        let response = self
            .http
            .post(TOKEN_URL)
            .form(&[
                ("client_id", config.client_id.as_str()),
                ("client_secret", config.client_secret.as_str()),
                ("grant_type", "authorization_code"),
                ("code", code),
                ("code_verifier", verifier),
                ("redirect_uri", self.redirect_uri.as_str()),
            ])
            .send()
            .await
            .map_err(|_| Fault::ProviderUnavailable)?;
        Self::response(response, false, false).await
    }

    async fn refresh(&self, refresh_token: &str) -> Result<Tokens> {
        let config = self.config().await?;
        let response = self
            .http
            .post(TOKEN_URL)
            .form(&[
                ("client_id", config.client_id.as_str()),
                ("client_secret", config.client_secret.as_str()),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
            ])
            .send()
            .await
            .map_err(|_| Fault::ProviderUnavailable)?;
        Self::response(response, true, false).await
    }

    async fn channel(&self, access_token: &str) -> Result<Channel> {
        let response = self
            .http
            .get(CHANNEL_URL)
            .bearer_auth(access_token)
            .query(&[
                ("part", "id,snippet"),
                ("mine", "true"),
                ("maxResults", "50"),
            ])
            .send()
            .await
            .map_err(|_| Fault::ProviderUnavailable)?;
        let mut channels: Channels =
            Self::response(response, false, true).await?;
        if channels.items.len() != 1 || channels.next_page_token.is_some() {
            return Err(Fault::ChannelUnavailable);
        }
        let channel = channels.items.pop().ok_or(Fault::ChannelUnavailable)?;
        if channel.id.is_empty() || channel.snippet.title.is_empty() {
            return Err(Fault::ChannelUnavailable);
        }
        Ok(channel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_rfc_example() {
        assert_eq!(
            digest("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn secrets_are_unpadded_url_safe_base64() -> Result<()> {
        for length in [32, 64] {
            let secret = random_secret(length)?;
            assert_eq!(URL_SAFE_NO_PAD.decode(secret).unwrap().len(), length);
        }
        Ok(())
    }

    #[test]
    fn scope_and_state_validation() -> Result<()> {
        assert!(required_scopes(&SCOPES.join(" ")).is_ok());
        assert_eq!(required_scopes(SCOPES[0]), Err(Fault::InsufficientScopes));
        let state = random_secret(32)?;
        assert!(state_matches(&digest(&state), &state));
        assert!(!state_matches(&digest(&state), "incorrect"));
        Ok(())
    }
}
