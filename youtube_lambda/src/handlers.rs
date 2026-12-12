use crate::{
    structs::AppContext,
    youtube::{Authorization, Connection, Result, failure},
};
use aws_sdk_dynamodb::types::AttributeValue as Attr;
use axum::{
    Json,
    extract::{FromRequestParts, State},
    http::{StatusCode, request::Parts},
};
use chrono::Utc;
use lambda_http::RequestExt;
use serde::Deserialize;
use serde_json::{Value, json};

// API Gateway verifies the JWT. origin_jti identifies a Cognito refresh-token
// family and stays stable if the browser refreshes its ID token during consent.
pub struct Session {
    owner: String,
    id: String,
}

impl<S: Send + Sync> FromRequestParts<S> for Session {
    type Rejection = StatusCode;

    async fn from_request_parts(
        parts: &mut Parts,
        _: &S,
    ) -> std::result::Result<Self, StatusCode> {
        let claims = parts
            .request_context_ref()
            .and_then(|ctx| ctx.authorizer())
            .and_then(|auth| auth.jwt.as_ref())
            .map(|jwt| &jwt.claims)
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let claim = |name: &str| {
            claims
                .get(name)
                .filter(|s| !s.is_empty())
                .cloned()
                .ok_or(StatusCode::UNAUTHORIZED)
        };
        Ok(Self {
            owner: claim("sub")?,
            id: claim("origin_jti")?,
        })
    }
}

pub async fn status(
    State(app): State<AppContext>,
    session: Session,
) -> Result<Json<Value>> {
    let connection = app.connection(&session.owner).await?;
    Ok(Json(json!({"connection":connection})))
}

pub async fn authorize(
    State(app): State<AppContext>,
    session: Session,
) -> Result<Json<Value>> {
    let current = app.connection(&session.owner).await?;
    let attempt: Authorization = app
        .invoke(json!({
            "operation":"beginAuthorization", "ownerId":session.owner,
            "connectionId": current.map(|connection| connection.id),
        }))
        .await?;
    // Only the latest initiated attempt can be completed. Never persist the
    // authorization URL, plaintext state, verifier or Google code here.
    app.db
        .put_item()
        .table_name(&app.attempts)
        .item("ownerId", Attr::S(session.owner))
        .item("sessionId", Attr::S(session.id))
        .item("attemptId", Attr::S(attempt.attempt_id))
        .item(
            "expiresAt",
            Attr::N((Utc::now().timestamp() + 900).to_string()),
        )
        .send()
        .await
        .map_err(|_| failure("SERVICE_UNAVAILABLE"))?;
    Ok(Json(json!({"url":attempt.authorization_url})))
}

#[derive(Deserialize)]
pub struct Callback {
    code: String,
    state: String,
}

fn complete_request(
    session: &Session,
    attempt: &std::collections::HashMap<String, Attr>,
    callback: &Callback,
) -> Result<Value> {
    let invalid = || failure("AUTHORIZATION_INVALID");
    if attempt.get("ownerId") != Some(&Attr::S(session.owner.clone()))
        || attempt.get("sessionId") != Some(&Attr::S(session.id.clone()))
    {
        return Err(invalid());
    }
    let attempt_id = attempt
        .get("attemptId")
        .and_then(|a| a.as_s().ok())
        .ok_or_else(invalid)?;
    Ok(json!({
        "operation":"completeAuthorization", "ownerId":session.owner, "attemptId":attempt_id,
        "code":callback.code, "state":callback.state
    }))
}

pub async fn callback(
    State(app): State<AppContext>,
    session: Session,
    Json(body): Json<Callback>,
) -> Result<Json<Value>> {
    let result = app
        .db
        .get_item()
        .table_name(&app.attempts)
        .key("ownerId", Attr::S(session.owner.clone()))
        .consistent_read(true)
        .send()
        .await
        .map_err(|_| failure("SERVICE_UNAVAILABLE"))?;
    let attempt = result
        .item()
        .ok_or_else(|| failure("AUTHORIZATION_INVALID"))?;
    // The service enforces expiry and consumes the attempt conditionally.
    let _: Connection = app
        .invoke(complete_request(&session, attempt, &body)?)
        .await?;
    Ok(Json(json!({"url":"/profile"})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_cannot_choose_the_owner_session_or_attempt() {
        let mut session = Session {
            owner: "user".into(),
            id: "first".into(),
        };
        let row = std::collections::HashMap::from([
            ("ownerId".into(), Attr::S("user".into())),
            ("sessionId".into(), Attr::S("first".into())),
            ("attemptId".into(), Attr::S("stored".into())),
        ]);
        let body = serde_json::from_value(json!({
            "code":"code", "state":"state", "ownerId":"foreign", "attemptId":"forged"
        })).unwrap();
        let request = complete_request(&session, &row, &body).unwrap();
        assert_eq!(request["ownerId"], "user");
        assert_eq!(request["attemptId"], "stored");
        session.id = "second".into();
        assert!(complete_request(&session, &row, &body).is_err());
        session.id = "first".into();
        session.owner = "other".into();
        assert!(complete_request(&session, &row, &body).is_err());
    }
}
