use serde_json::Value;
use uuid::Uuid;

use crate::{
    contracts::{
        AccessTokenResponse, AuthorizationAttempt, AuthorizationResponse,
        Connection, ConnectionPage, ConnectionRecord, Credentials, Fault,
        Lease, Management, Request, Result, Status, now, timestamp,
        validate_owner, validate_text,
    },
    oauth::{Provider, digest, random_secret, required_scopes, state_matches},
    storage::{Key, Store, Stored},
};

const AUTH_TTL: i64 = 900;
const TOKEN_BUFFER: i64 = 300;
const LEASE_TTL: i64 = 90;

pub struct Service<S, P> {
    pub store: S,
    pub provider: P,
}

fn json(value: impl serde::Serialize) -> Result<Value> {
    serde_json::to_value(value).map_err(|_| Fault::ServiceUnavailable)
}

impl<S: Store, P: Provider> Service<S, P> {
    async fn connection(&self, key: &Key) -> Result<Stored<ConnectionRecord>> {
        self.store.get(key).await?.ok_or(Fault::ConnectionNotFound)
    }

    pub async fn begin(
        &self,
        owner: &str,
        existing_id: Option<Uuid>,
    ) -> Result<AuthorizationResponse> {
        let existing = match existing_id {
            Some(id) => Some(
                self.connection(&Key::new(owner, "CONNECTION", id)).await?,
            ),
            None => None,
        };
        let connection_id = existing_id.unwrap_or_else(Uuid::new_v4);
        let attempt_id = Uuid::new_v4();
        let state = random_secret(32)?;
        let verifier = random_secret(64)?;
        let authorization_url =
            self.provider.authorization_url(&state, &verifier).await?;
        let key = Key::new(owner, "AUTH", attempt_id);
        let expires_at = now() + AUTH_TTL;
        let attempt = AuthorizationAttempt {
            id: attempt_id,
            connection_id,
            expected_revision: existing.map_or(0, |r| r.data.public.revision),
            state_hash: digest(&state),
            verifier: Some(self.store.encrypt(&key, "pkce", &verifier).await?),
            expires_at,
            consumed: false,
        };
        self.store.put(&key, &attempt, None, false).await?;
        Ok(AuthorizationResponse {
            authorization_url,
            attempt_id,
            connection_id,
            expires_at: timestamp(expires_at),
        })
    }

    pub async fn complete(
        &self,
        owner: &str,
        attempt_id: Uuid,
        state: &str,
        code: &str,
    ) -> Result<Connection> {
        validate_text(state)?;
        validate_text(code)?;
        let auth_key = Key::new(owner, "AUTH", attempt_id);
        let previous: Stored<AuthorizationAttempt> = self
            .store
            .get(&auth_key)
            .await?
            .ok_or(Fault::AuthorizationInvalid)?;
        let mut attempt = previous.data;
        if attempt.consumed
            || attempt.expires_at <= now()
            || !state_matches(&attempt.state_hash, state)
        {
            return Err(Fault::AuthorizationInvalid);
        }
        let encrypted_verifier =
            attempt.verifier.take().ok_or(Fault::AuthorizationInvalid)?;
        attempt.consumed = true;
        // Claim the attempt before sending the single-use code to Google.
        self.store
            .put(&auth_key, &attempt, Some(previous.write_version), true)
            .await
            .map_err(|e| {
                if e == Fault::Conflict {
                    Fault::AuthorizationInvalid
                } else {
                    e
                }
            })?;
        let verifier = self
            .store
            .decrypt(&auth_key, "pkce", &encrypted_verifier)
            .await?;
        let tokens = self.provider.exchange(code, &verifier).await?;
        let expires = tokens.expires_at()?;
        let scopes =
            required_scopes(tokens.scope.as_deref().unwrap_or_default())?;
        let refresh = tokens
            .refresh_token
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or(Fault::RefreshTokenMissing)?;
        let channel = self.provider.channel(&tokens.access_token).await?;
        let key = Key::new(owner, "CONNECTION", attempt.connection_id);
        let access = self
            .store
            .encrypt(&key, "access", &tokens.access_token)
            .await?;
        let refresh = self.store.encrypt(&key, "refresh", refresh).await?;
        for _ in 0..4 {
            let old: Option<Stored<ConnectionRecord>> =
                self.store.get(&key).await?;
            if old.as_ref().map_or(0, |r| r.data.public.revision)
                != attempt.expected_revision
            {
                return Err(Fault::Conflict);
            }
            if old
                .as_ref()
                .is_some_and(|r| r.data.public.channel_id != channel.id)
            {
                return Err(Fault::ChannelMismatch);
            }
            let record = ConnectionRecord {
                public: Connection {
                    id: attempt.connection_id,
                    owner_id: owner.to_owned(),
                    channel_id: channel.id.clone(),
                    channel_title: channel.snippet.title.clone(),
                    status: Status::Connected,
                    granted_scopes: scopes.clone(),
                    revision: attempt.expected_revision + 1,
                    connected_at: old.as_ref().map_or_else(
                        || timestamp(now()),
                        |r| r.data.public.connected_at.clone(),
                    ),
                    updated_at: timestamp(now()),
                },
                access_token: Some(access.clone()),
                refresh_token: Some(refresh.clone()),
                token_expires_at: Some(expires),
                refresh_lease: None,
            };
            match self
                .store
                .put(&key, &record, old.map(|r| r.write_version), false)
                .await
            {
                Ok(_) => return Ok(record.public),
                Err(Fault::Conflict) => {}
                Err(error) => return Err(error),
            }
        }
        Err(Fault::Conflict)
    }

    pub async fn disconnect(&self, key: &Key) -> Result<Connection> {
        for _ in 0..4 {
            let mut current = self.connection(key).await?;
            if current.data.public.status == Status::Disconnected {
                // Fence any reconnect attempt begun against this revision.
                // Explicitly disconnecting again is an intentional cancellation.
                current.data.public.revision += 1;
                current.data.public.updated_at = timestamp(now());
            } else {
                current.data.clear_credentials(Status::Disconnected);
            }
            match self
                .store
                .put(key, &current.data, Some(current.write_version), false)
                .await
            {
                Ok(_) => return Ok(current.data.public),
                Err(Fault::Conflict) => {}
                Err(error) => return Err(error),
            }
        }
        Err(Fault::Conflict)
    }

    pub async fn access(
        &self,
        key: &Key,
        force: bool,
    ) -> Result<AccessTokenResponse> {
        let current = self.connection(key).await?;
        let mut record = current.data;
        match record.public.status {
            Status::Disconnected => return Err(Fault::ConnectionDisconnected),
            Status::ReauthorizationRequired => {
                return Err(Fault::ReauthorizationRequired);
            }
            Status::Connected => {}
        }
        if !force
            && record
                .token_expires_at
                .is_some_and(|t| t > now() + TOKEN_BUFFER)
        {
            let token = self
                .store
                .decrypt(
                    key,
                    "access",
                    record
                        .access_token
                        .as_deref()
                        .ok_or(Fault::ServiceUnavailable)?,
                )
                .await?;
            // Do not return cached credentials if disconnect/reconnect won during decryption.
            let latest = self.connection(key).await?;
            if latest.data.public.revision != record.public.revision {
                return Err(Fault::Conflict);
            }
            return Ok(AccessTokenResponse {
                access_token: token,
                expires_at: timestamp(
                    record
                        .token_expires_at
                        .ok_or(Fault::ServiceUnavailable)?,
                ),
                channel_id: record.public.channel_id,
                revision: record.public.revision,
            });
        }
        if record
            .refresh_lease
            .as_ref()
            .is_some_and(|lease| lease.expires_at > now())
        {
            return Err(Fault::RefreshInProgress);
        }
        record.refresh_lease = Some(Lease {
            id: Uuid::new_v4(),
            expires_at: now() + LEASE_TTL,
        });
        let lease_version = self
            .store
            .put(key, &record, Some(current.write_version), false)
            .await?;
        let result = self.refresh(key, &record).await;
        record.refresh_lease = None;
        match result {
            Ok((updated, token)) => {
                self.store
                    .put(key, &updated, Some(lease_version), false)
                    .await?;
                Ok(token)
            }
            Err(error) => {
                if matches!(
                    error,
                    Fault::ReauthorizationRequired | Fault::InsufficientScopes
                ) {
                    record.clear_credentials(Status::ReauthorizationRequired);
                }
                // If reconnect/disconnect changed the version, this write fails and
                // cannot clear or restore the newer credentials.
                self.store
                    .put(key, &record, Some(lease_version), false)
                    .await?;
                Err(error)
            }
        }
    }

    async fn refresh(
        &self,
        key: &Key,
        current: &ConnectionRecord,
    ) -> Result<(ConnectionRecord, AccessTokenResponse)> {
        let refresh = self
            .store
            .decrypt(
                key,
                "refresh",
                current
                    .refresh_token
                    .as_deref()
                    .ok_or(Fault::ReauthorizationRequired)?,
            )
            .await?;
        let tokens = self.provider.refresh(&refresh).await?;
        let expires = tokens.expires_at()?;
        let mut updated = current.clone();
        updated.refresh_lease = None;
        if let Some(scope) = &tokens.scope {
            updated.public.granted_scopes = required_scopes(scope)?;
        }
        if let Some(token) =
            tokens.refresh_token.as_deref().filter(|s| !s.is_empty())
        {
            updated.refresh_token =
                Some(self.store.encrypt(key, "refresh", token).await?);
        }
        updated.access_token = Some(
            self.store
                .encrypt(key, "access", &tokens.access_token)
                .await?,
        );
        updated.token_expires_at = Some(expires);
        let response = AccessTokenResponse {
            access_token: tokens.access_token,
            expires_at: timestamp(expires),
            channel_id: current.public.channel_id.clone(),
            revision: current.public.revision,
        };
        Ok((updated, response))
    }

    pub async fn management(
        &self,
        request: Request<Management>,
    ) -> Result<Value> {
        let owner = &request.owner_id;
        validate_owner(owner)?;
        match request.operation {
            Management::BeginAuthorization { connection_id } => {
                json(self.begin(owner, connection_id).await?)
            }
            Management::CompleteAuthorization {
                attempt_id,
                state,
                code,
            } => json(self.complete(owner, attempt_id, &state, &code).await?),
            // Validate offline access before admitting work without exposing a token.
            Management::CheckConnection { connection_id } => {
                let token = self
                    .access(
                        &Key::new(owner, "CONNECTION", connection_id),
                        true,
                    )
                    .await?;
                Ok(
                    serde_json::json!({ "channelId": token.channel_id, "revision": token.revision }),
                )
            }
            Management::GetConnection { connection_id } => json(
                self.connection(&Key::new(owner, "CONNECTION", connection_id))
                    .await?
                    .data
                    .public,
            ),
            Management::ListConnections { cursor } => {
                let (records, cursor) = self.store.list(owner, cursor).await?;
                json(ConnectionPage {
                    connections: records
                        .into_iter()
                        .map(|r| r.public)
                        .collect(),
                    cursor,
                })
            }
            Management::DisconnectConnection { connection_id } => json(
                self.disconnect(&Key::new(owner, "CONNECTION", connection_id))
                    .await?,
            ),
        }
    }

    pub async fn credentials(
        &self,
        request: Request<Credentials>,
    ) -> Result<Value> {
        let owner = &request.owner_id;
        validate_owner(owner)?;
        match request.operation {
            Credentials::GetAccessToken {
                connection_id,
                force_refresh,
            } => json(
                self.access(
                    &Key::new(owner, "CONNECTION", connection_id),
                    force_refresh,
                )
                .await?,
            ),
        }
    }
}
