use crate::db::user::UserId;
use crate::web::state::AppState;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, RequestPartsExt};
use axum_extra::headers::authorization::Bearer;
use axum_extra::headers::Authorization;
use axum_extra::TypedHeader;
use jsonwebtoken::{encode, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::OnceLock;
use tracing::warn;
use uuid::Uuid;

static JWT_KEYS: OnceLock<Keys> = OnceLock::new();

pub fn initialize_jwt_key(keys: Keys) {
    match JWT_KEYS.set(keys) {
        Ok(_) => {}
        Err(_) => {
            warn!("JWT keys already initialized");
        }
    };
}

pub fn generate_access_token(uid: &str, exp: i64) -> String {
    let claims = Claims {
        sub: uid.to_string(),
        iss: "hachimi-world".to_string(),
        iat: chrono::Utc::now().timestamp(),
        exp,
        jti: Uuid::new_v4().to_string(),
    };
    encode(&Header::default(), &claims, &JWT_KEYS.get().unwrap().encoding).unwrap()
}

pub fn generate_refresh_token(uid: &str) -> (String, RefreshTokenClaims) {
    generate_refresh_token_with_exp(uid, chrono::Utc::now() + chrono::Duration::days(60))
}

pub fn generate_refresh_token_with_exp(uid: &str, exp: chrono::DateTime<chrono::Utc>) -> (String, RefreshTokenClaims) {
    let claims = RefreshTokenClaims {
        r#type: "refresh_token".to_string(),
        uid: uid.to_string(),
        iss: "hachimi-world".to_string(),
        exp: exp.timestamp() as usize,
        jti: Uuid::new_v4().to_string(),
    };
    let encoded = encode(&Header::default(), &claims, &JWT_KEYS.get().unwrap().encoding).unwrap();
    (encoded, claims)
}


#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RefreshTokenClaims {
    pub r#type: String,
    pub uid: String,
    pub iss: String,
    pub exp: usize,
    pub jti: String,
}

pub fn decode_and_validate_access_token(token: &str) -> anyhow::Result<Claims> {
    let r = jsonwebtoken::decode::<Claims>(
        token,
        &JWT_KEYS.get().unwrap().decoding,
        &Validation::default(),
    )?;
    Ok(r.claims)
}

/// Extracts and validates the signed-in [UserId] from an `Authorization: Bearer ...` header value.
/// Returns `None` if keys are not initialized, the header is missing/malformed, or the token is invalid.
/// @since 261216
pub fn try_extract_bearer_uid(auth_header: Option<&str>) -> Option<UserId> {
    let keys = JWT_KEYS.get()?;
    let token = auth_header?.strip_prefix("Bearer ")?;
    let data = jsonwebtoken::decode::<Claims>(token, &keys.decoding, &Validation::default()).ok()?;
    data.claims.sub.parse::<i64>().ok().map(UserId)
}

pub fn decode_and_validate_refresh_token(token: &str) -> jsonwebtoken::errors::Result<RefreshTokenClaims> {
    let r = jsonwebtoken::decode::<RefreshTokenClaims>(
        token,
        &JWT_KEYS.get().unwrap().decoding,
        &Validation::default(),
    )?;
    Ok(r.claims)
}

pub struct Keys {
    encoding: EncodingKey,
    decoding: DecodingKey,
}

impl Keys {
    pub fn new(secret: &[u8]) -> Self {
        Self {
            encoding: EncodingKey::from_secret(secret),
            decoding: DecodingKey::from_secret(secret),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Claims {
    pub sub: String,
    pub iss: String,
    pub iat: i64,
    pub exp: i64,
    pub jti: String,
}

/// An optional JWT claims extractor — None if no auth header is present.
/// In axum 0.8, `Option<Claims>` doesn't work with custom state directly.
#[derive(Debug, Clone)]
pub struct OptionalClaims(pub Option<Claims>);

// The bearer token isn't in the OpenAPI document yet: it doesn't change the shape of requests or
// responses, which is what the compatibility check compares.
impl aide::OperationInput for OptionalClaims {}
impl aide::OperationInput for Claims {}
impl aide::OperationInput for PublishVersionClaims {}

impl FromRequestParts<AppState> for OptionalClaims {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        // Try to extract Claims; if it fails, return None
        let claims = Claims::from_request_parts(parts, state).await.ok();
        Ok(OptionalClaims(claims))
    }
}

impl Claims {
    pub fn uid(&self) -> UserId {
        UserId(self.sub.parse().unwrap())
    }
}

impl FromRequestParts<AppState> for Claims {
    type Rejection = AuthError;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        // Extract the token from the authorization header
        let TypedHeader(Authorization(bearer)) = parts
            .extract::<TypedHeader<Authorization<Bearer>>>()
            .await
            .map_err(|_| AuthError::MissingCredentials)?;
        // Decode the user data
        let token_data = decode_and_validate_access_token(&bearer.token())
            .map_err(|_| AuthError::InvalidToken)?;
        Ok(token_data)
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PublishVersionClaims {

}

static PUBLISH_VERSION_ACCESS_TOKEN: OnceLock<String> = OnceLock::new();

pub fn initialize_version_token(token: String) {
    match PUBLISH_VERSION_ACCESS_TOKEN.set(token) {
        Ok(_) => {}
        Err(_) => {
            warn!("Version token already initialized");
        }
    };
}

impl FromRequestParts<AppState> for PublishVersionClaims {
    type Rejection = AuthError;

    async fn from_request_parts(parts: &mut Parts, _state: &AppState) -> Result<Self, Self::Rejection> {
        let TypedHeader(Authorization(bearer)) = (*parts).extract::<TypedHeader<Authorization<Bearer>>>()
            .await
            .map_err(|_| AuthError::MissingCredentials)?;
        if bearer.token() != PUBLISH_VERSION_ACCESS_TOKEN.get().unwrap() {
            return Err(AuthError::InvalidToken);
        }

        Ok(PublishVersionClaims {})
    }
}
#[derive(Debug)]
pub enum AuthError {
    WrongCredentials,
    MissingCredentials,
    TokenCreation,
    InvalidToken,
}

// 未认证返回 UNAUTHORIZED
impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        let (status, error_message) = match self {
            AuthError::WrongCredentials => (StatusCode::UNAUTHORIZED, "Wrong credentials"),
            AuthError::InvalidToken => (StatusCode::UNAUTHORIZED, "Invalid token"),
            AuthError::MissingCredentials => (StatusCode::UNAUTHORIZED, "Missing credentials"),
            AuthError::TokenCreation => (StatusCode::INTERNAL_SERVER_ERROR, "Token creation error"),
        };
        let body = Json(json!({
            "error": error_message,
        }));
        (status, body).into_response()
    }
}

#[cfg(test)]
mod test {
    use crate::web::jwt;
    use crate::web::jwt::{initialize_jwt_key, Keys};
    use chrono::{DateTime, Utc};
    use jsonwebtoken::errors::ErrorKind::ExpiredSignature;

    #[test]
    fn test_generate_and_validate() {

        initialize_jwt_key(Keys::new(b"test"));
        let expires_in = Utc::now() + chrono::Duration::days(1);
        let access_token = jwt::generate_access_token(&"test", expires_in.timestamp());
        let token = jwt::decode_and_validate_access_token(&access_token).unwrap();
        assert_eq!(token.sub, "test");
    }

    #[test]
    fn test_validate_expired_token() {
        initialize_jwt_key(Keys::new(b"test"));
        let expires_in = DateTime::parse_from_rfc3339("2023-01-01T00:00:00+00:00").unwrap();
        let access_token = jwt::generate_access_token(&"test", expires_in.timestamp());
        let token = jwt::decode_and_validate_access_token(&access_token);
        let token_err = token.unwrap_err();
        let err = token_err.downcast::<jsonwebtoken::errors::Error>().unwrap();
        assert_eq!(err.kind(), &ExpiredSignature);
    }
}
