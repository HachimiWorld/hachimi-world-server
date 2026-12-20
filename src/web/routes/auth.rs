use crate::db::refresh_token::{IRefreshTokenDao, RefreshToken, RefreshTokenDao};
use crate::db::user::{IUserDao, User, UserDao, UserId};
use crate::db::CrudDao;
use crate::search::user::UserDocument;
use crate::service::auth_source::{
    AppAuthSourceExtra, AuthFlow, AuthSourceSpec, ClientAuthSource, RegisterAttribution,
};
use crate::service::captcha::{
    consume_captcha, get_captcha_status, invalidate_captcha, verify_captcha, CaptchaStatus,
};
use crate::service::mailer::EmailConfig;
use crate::service::{email_change, mailer, verification_code};
use crate::util::client_ua::ClientPlatform;
use crate::web::extractors::{ClientUserAgent, RequestClientInfo, XRealIP};
use crate::web::jwt;
use crate::web::jwt::Claims;
use crate::web::result::WebResult;
use crate::web::routes::since;
use crate::web::state::AppState;
use crate::{err, ok, search, service};
use aide::axum::routing::{get, get_with, post};
use aide::axum::ApiRouter;
use axum::extract::Query;
use axum::http::StatusCode;
use axum::response::Html;
use axum::{debug_handler, extract::State, Json};
use chrono::{DateTime, Duration, Utc};
use itertools::Itertools;
use jsonwebtoken::errors::ErrorKind;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tracing::error;

pub const METRIC_AUTH_FUNNEL_EVENTS: &str = "auth_funnel_events_total";

pub fn router() -> ApiRouter<AppState> {
    ApiRouter::new()
        .api_route("/register/email", post(email_register))
        .api_route("/login/email", post(email_login))
        .api_route("/send_email_code", post(send_email_code))
        .api_route("/device/list", get(device_list))
        .api_route("/device/logout", post(device_logout))
        .api_route("/refresh_token", post(refresh_token))
        .api_route("/protected", get(protected))
        .api_route("/reset_password", post(reset_password))
        .api_route("/captcha", get(captcha))
        .api_route("/captcha/generate", get(generate_captcha))
        .api_route("/captcha/status", get_with(captcha_status, since("261217")))
        .api_route("/captcha/submit", post(submit_captcha))
        .nest("/email", super::email_change::router())
}

fn record_auth_event<S: AuthSourceSpec>(
    stage: &'static str,
    flow: AuthFlow,
    source: &S,
    platform: ClientPlatform,
    outcome: &'static str,
) {
    metrics::counter!(
        METRIC_AUTH_FUNNEL_EVENTS,
        "stage" => stage,
        "flow" => flow.as_str(),
        "source" => source.source_type(),
        "platform" => platform.as_str(),
        "outcome" => outcome,
    )
    .increment(1);
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TokenPair {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in: DateTime<Utc>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EmailRegisterReq {
    pub email: String,
    pub password: String,
    pub code: String,
    pub device_info: String,
    pub captcha_key: String,
    /// Optional registration attribution scene (e.g. `song_like`, `topbar`, `website.song_page`).
    /// Omitted or unrecognized values fall back to `app.unknown`.
    /// @since 261217
    #[serde(default)]
    pub source: Option<String>,
    /// Optional bounded attribution context (e.g. `song_id`, `moment_id`, `inviter_uid`).
    /// @since 261217
    #[serde(default)]
    pub source_extra: Option<AppAuthSourceExtra>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EmailRegisterResp {
    pub uid: UserId,
    pub generated_username: String,
    pub token: TokenPair,
}

async fn email_register(
    mut state: State<AppState>,
    XRealIP(ip): XRealIP,
    ClientUserAgent(ua): ClientUserAgent,
    RequestClientInfo(client): RequestClientInfo,
    req: Json<EmailRegisterReq>,
) -> WebResult<EmailRegisterResp> {
    let email = req.email.trim();
    let code = req.code.trim();
    let auth_source =
        ClientAuthSource::from_request(req.source.as_deref(), req.source_extra.clone());

    // Validate cheap format & domain checks before checking or consuming captcha / verification code
    if verification_code::is_disposable_email(email) {
        record_auth_event("register", AuthFlow::Register, &auth_source, client.platform, "fail");
        err!("disposable_email", "Disposable email addresses are not supported")
    }

    if req.password.len() < 8 {
        record_auth_event("register", AuthFlow::Register, &auth_source, client.platform, "fail");
        err!("invalid_password", "Password must be at least 8 characters")
    }

    if !email_change::is_valid_email(email) {
        record_auth_event("register", AuthFlow::Register, &auth_source, client.platform, "fail");
        err!("invalid_email", "Invalid email pattern")
    }

    let captcha = verify_captcha(&mut state.redis_conn, &req.captcha_key).await?;
    if !captcha {
        record_auth_event("register", AuthFlow::Register, &auth_source, client.platform, "fail");
        err!("invalid_captcha", "Invalid captcha")
    }

    let pass = verification_code::verify_code(&mut state.redis_conn, email, code).await?;
    if !pass {
        record_auth_event("register", AuthFlow::Register, &auth_source, client.platform, "fail");
        err!("invalid_verify_code", "Invalid verify code!")
    }

    // 1. Check user existence before consuming the solved captcha
    if UserDao::get_by_email(&state.sql_pool, email).await?.is_some() {
        record_auth_event("register", AuthFlow::Register, &auth_source, client.platform, "fail");
        err!("email_existed", "Email already exists!")
    }

    // 2. Generate unique username and hash password
    let mut username = crate::service::user::generate_username();
    for _ in 0..16 {
        if UserDao::get_by_username(&state.sql_pool, &username).await?.is_none() {
            break;
        }
        username = crate::service::user::generate_username();
    }
    let password_hash = bcrypt::hash(&req.password, bcrypt::DEFAULT_COST)?;
    let attribution = RegisterAttribution::from_spec(&auth_source);

    // 3. Create user
    let mut entity = User {
        id: UserId(0),
        username: username.clone(),
        email: email.to_string(),
        password_hash,
        avatar_url: None,
        bio: None,
        gender: None,
        is_banned: false,
        last_login_time: None,
        create_time: Utc::now(),
        update_time: Utc::now(),
        follower_count: Some(0),
        following_count: Some(0),
        register_source: attribution.register_source,
        register_source_extra: attribution.register_source_extra,
    };
    let uid = UserDao::insert(&state.sql_pool, &mut entity).await?;
    let _ = invalidate_captcha(&mut state.redis_conn, &req.captcha_key).await;

    search::user::update_user_document(
        &state.meilisearch,
        UserDocument {
            id: uid,
            avatar_url: None,
            name: entity.username,
            follower_count: 0,
        },
    )
    .await?;

    // 4. Generate tokens
    let token =
        generate_token_pairs_and_save(ip, uid, ua.to_string(), req.device_info.clone(), &state.sql_pool)
            .await?;

    record_auth_event("register", AuthFlow::Register, &auth_source, client.platform, "ok");
    ok!(EmailRegisterResp {
        uid,
        generated_username: username,
        token,
    })
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LoginReq {
    pub email: String,
    pub password: String,
    pub device_info: String,
    pub code: Option<String>,
    pub captcha_key: String,
    /// Optional entry source scene (e.g. `topbar`, `song_like`, `website.song_page`).
    /// @since 261217
    #[serde(default)]
    pub source: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LoginResp {
    pub uid: UserId,
    pub username: String,
    pub token: TokenPair,
}

#[async_backtrace::framed]
#[debug_handler]
async fn email_login(
    ip: XRealIP,
    ClientUserAgent(ua): ClientUserAgent,
    RequestClientInfo(client): RequestClientInfo,
    mut state: State<AppState>,
    req: Json<LoginReq>,
) -> WebResult<LoginResp> {
    let auth_source = ClientAuthSource::from_request(req.source.as_deref(), None);

    let captcha = consume_captcha(&mut state.redis_conn, &req.captcha_key).await?;
    if !captcha {
        record_auth_event("login", AuthFlow::Login, &auth_source, client.platform, "fail");
        err!("invalid_captcha", "Invalid captcha")
    }

    match &req.code {
        None => {
            // TODO[security](auth): Check if 2fa is required.
            /*let should_2fa = false;
            if should_2fa {
                err!("2fa_required", "2FA is required!")
            }*/

            let email = req.email.trim();
            let user = if let Some(user) = UserDao::get_by_email(&state.sql_pool, email).await? {
                user
            } else {
                record_auth_event("login", AuthFlow::Login, &auth_source, client.platform, "fail");
                err!("password_not_match", "Password not match!")
            };

            if !bcrypt::verify(&req.password, &user.password_hash)? {
                record_auth_event("login", AuthFlow::Login, &auth_source, client.platform, "fail");
                err!("password_not_match", "Password not match!")
            }

            let token = generate_token_pairs_and_save(
                ip.0,
                user.id,
                ua.to_string(),
                req.device_info.clone(),
                &state.sql_pool,
            ).await?;

            record_auth_event("login", AuthFlow::Login, &auth_source, client.platform, "ok");
            let resp = LoginResp {
                uid: user.id,
                username: user.username,
                token,
            };
            ok!(resp)
        }
        Some(_) => {
            // TODO[security](auth): check 2fa code
            record_auth_event("login", AuthFlow::Login, &auth_source, client.platform, "fail");
            err!("invalid_code", "Invalid code")
        }
    }
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RefreshTokenReq {
    pub refresh_token: String,
    pub device_info: String,
}

async fn refresh_token(
    state: State<AppState>,
    XRealIP(ip): XRealIP,
    ClientUserAgent(ua): ClientUserAgent,
    req: Json<RefreshTokenReq>,
) -> WebResult<TokenPair> {
    let claims = jwt::decode_and_validate_refresh_token(&req.refresh_token);
    let claims = match claims {
        Ok(claims) => { claims }
        Err(e) => {
            match e.kind() {
                ErrorKind::InvalidToken => {
                    err!("invalid_token", "Invalid refresh token pattern")
                }
                ErrorKind::InvalidSignature => {
                    err!("invalid_token", "Invalid refresh token signature")
                }
                ErrorKind::ExpiredSignature => {
                    err!("token_expired", "Refresh token expired, please login again")
                }
                _ => { Err(e)? }
            }
        }
    };

    let entry = RefreshTokenDao::get_by_token_id(&state.sql_pool, &claims.jti).await?;

    // Validate
    let entry = if let Some(v) = entry {
        v
    } else {
        err!("token_not_found", "You might using an outdated token")
    };
    if entry.is_revoked {
        err!("token_revoked", "Token revoked")
    }

    // `device_info` is a human-readable display label (like `ip_address` and `user_agent`):
    // accept and update non-empty labels in place so client upgrades (e.g. migrating from legacy
    // "Desktop Client" or older platform strings to real phone/device models) or OS updates never
    // invalidate a valid, non-revoked refresh session.
    let updated_device_info = {
        let trimmed = req.device_info.trim();
        if trimmed.is_empty() {
            entry.device_info.clone()
        } else {
            Some(trimmed.chars().take(128).collect::<String>())
        }
    };

    let uid = entry.user_id;

    let expires_in = Utc::now() + Duration::minutes(5);
    let access_token = jwt::generate_access_token(&uid.to_string(), expires_in.timestamp());

    let token = if entry.expires_time - Utc::now() < Duration::days(7) {
        // When the refresh token is about to expire, generate a new one.
        let (refresh_token, claims) = jwt::generate_refresh_token(&uid.to_string());
        RefreshToken {
            token_id: claims.jti,
            token_value: refresh_token,
            expires_time: DateTime::from_timestamp(claims.exp as i64, 0).unwrap(),
            last_used_time: Some(Utc::now()),
            device_info: updated_device_info,
            ip_address: Some(ip),
            user_agent: Some(ua.to_string()),
            ..entry
        }
    } else {
        // Just use the original token
        RefreshToken {
            last_used_time: Some(Utc::now()),
            device_info: updated_device_info,
            ip_address: Some(ip),
            user_agent: Some(ua.to_string()),
            ..entry
        }
    };

    // Update the token
    RefreshTokenDao::update_by_id(&state.sql_pool, &token).await?;

    ok!(TokenPair {
        access_token,
        refresh_token: token.token_value.clone(),
        expires_in,
    });
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SendVerificationReq {
    pub email: String,
    /// Optional auth flow (`register` | `reset_password`) for server funnel metrics.
    /// @since 261217
    #[serde(default)]
    pub flow: Option<String>,
    /// Optional entry source scene (e.g. `topbar`, `song_like`, `website.song_page`).
    /// @since 261217
    #[serde(default)]
    pub source: Option<String>,
}

#[async_backtrace::framed]
async fn send_email_code(
    State(state): State<AppState>,
    XRealIP(ip): XRealIP,
    RequestClientInfo(client): RequestClientInfo,
    Json(req): Json<SendVerificationReq>,
) -> WebResult<()> {
    let email = req.email.trim();
    let flow = AuthFlow::from_client(req.flow.as_deref());
    let auth_source = ClientAuthSource::from_request(req.source.as_deref(), None);

    if !email_change::is_valid_email(email) {
        record_auth_event("otp_send", flow, &auth_source, client.platform, "fail");
        err!("invalid_email", "Invalid email pattern");
    }
    if verification_code::is_disposable_email(email) {
        record_auth_event("otp_send", flow, &auth_source, client.platform, "fail");
        err!("disposable_email", "Disposable email addresses are not supported");
    }

    let mut redis = state.redis_conn;

    let limit_absent: bool = verification_code::set_limit_nx(&mut redis, email).await?;
    if !limit_absent {
        record_auth_event("otp_send", flow, &auth_source, client.platform, "fail");
        err!("too_many_requests", "Too many requests, please try again later!");
    }

    if !verification_code::check_and_incr_send_quota(&mut redis, email, &ip).await? {
        let _ = verification_code::clear_limit_and_code(&mut redis, email).await;
        record_auth_event("otp_send", flow, &auth_source, client.platform, "fail");
        err!("too_many_requests", "Too many requests, please try again later!");
    }

    let code = verification_code::generate_verify_code();
    let email_cfg: EmailConfig = state.config.get_and_parse("email")?;
    // Persist the code before SMTP delivery so recipients can verify immediately;
    // roll back the cooldown and code if SMTP returns an error.
    verification_code::set_code(&mut redis, email, &code).await?;
    if let Err(e) = mailer::send_verification_code(&email_cfg, email, &code).await {
        let _ = verification_code::clear_limit_and_code(&mut redis, email).await;
        record_auth_event("otp_send", flow, &auth_source, client.platform, "fail");
        return Err(e.into());
    }

    record_auth_event("otp_send", flow, &auth_source, client.platform, "ok");
    ok!(())
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OAuthLoginResp {
    pub first_access: bool,
    pub token: TokenPair,
}

// async fn oauth_github() {
    // https://docs.github.com/en/apps/oauth-apps/building-oauth-apps/authorizing-oauth-apps
    // scopes = read:user, user:email
    // 1. Build authorize url
    // 2. Github callback
    // 3. Pickup code
    // 4. Read user profile(username, email, avatar)
    // 5. Login/register
    // 6. Return tokens
// }

#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DeviceListResp {
    pub devices: Vec<DeviceItem>,
}

#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DeviceItem {
    pub id: i64,
    pub device_info: Option<String>,
    pub ip_address: Option<String>,
    pub last_used_time: Option<DateTime<Utc>>,
    pub create_time: DateTime<Utc>,
    /// @since 260630
    pub token_id: String
}

async fn device_list(
    State(state): State<AppState>,
    claims: Claims,
) -> WebResult<DeviceListResp> {
    let now = Utc::now();
    let devices = RefreshTokenDao::list_by_uid(&state.sql_pool, claims.uid()).await?
        .into_iter()
        .filter(|x| now < x.expires_time)
        .map(|x| DeviceItem {
            id: x.id, // Should we use device id instead?
            device_info: x.device_info,
            ip_address: x.ip_address,
            last_used_time: x.last_used_time,
            create_time: x.create_time,
            token_id: x.token_id,
        })
        .sorted_by(|a, b| b.create_time.cmp(&a.create_time))
        .collect();
    ok!(DeviceListResp {devices})
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DeviceLogoutReq {
    pub device_id: i64,
}

async fn device_logout(
    State(state): State<AppState>,
    claims: Claims,
    req: Json<DeviceLogoutReq>,
) -> WebResult<()> {
    let device = if let Some(x) = RefreshTokenDao::get_by_id(&state.sql_pool, req.device_id).await? {
        x
    } else {
        err!("invalid_device", "Invalid device id");
    };

    if claims.uid() != device.user_id {
        err!("invalid_device", "Invalid device id")
    }

    // TODO[opt](auth): Utilize the `revoked` field?
    RefreshTokenDao::delete_by_id(&state.sql_pool, device.id).await?;
    ok!(())
}

async fn protected(_: Claims) -> WebResult<()> {
    ok!(())
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ResetPasswordReq {
    pub email: String,
    pub code: String,
    pub new_password: String,
    pub logout_all_devices: bool,
    pub captcha_key: String,
}

async fn reset_password(
    mut state: State<AppState>,
    RequestClientInfo(client): RequestClientInfo,
    req: Json<ResetPasswordReq>,
) -> WebResult<()> {
    let email = req.email.trim();
    let code = req.code.trim();
    let auth_source = ClientAuthSource::unknown();

    // Verify captcha BEFORE verification_code so a failed captcha never burns the user's OTP
    let captcha_pass = verify_captcha(&mut state.redis_conn, req.captcha_key.as_str()).await?;
    if !captcha_pass {
        record_auth_event("reset_password", AuthFlow::ResetPassword, &auth_source, client.platform, "fail");
        err!("invalid_captcha", "Invalid captcha")
    }

    if !verification_code::verify_code(&mut state.redis_conn, email, code).await? {
        record_auth_event("reset_password", AuthFlow::ResetPassword, &auth_source, client.platform, "fail");
        err!("invalid_verify_code", "Invalid verify code!")
    }

    let mut tx = state.sql_pool.begin().await?;
    let mut user = if let Some(user) = UserDao::get_by_email(&mut *tx, email).await? {
        user
    } else {
        record_auth_event("reset_password", AuthFlow::ResetPassword, &auth_source, client.platform, "fail");
        err!("invalid_user", "Invalid user")
    };
    user.password_hash = bcrypt::hash(req.new_password.as_str(), bcrypt::DEFAULT_COST)?;
    user.update_time = Utc::now();

    UserDao::update_by_id(&mut *tx, &user).await?;

    if req.logout_all_devices {
        RefreshTokenDao::delete_all_by_uid(&mut *tx, user.id).await?;
    }
    tx.commit().await?;
    let _ = invalidate_captcha(&mut state.redis_conn, req.captcha_key.as_str()).await;
    record_auth_event("reset_password", AuthFlow::ResetPassword, &auth_source, client.platform, "ok");
    ok!(())
}


async fn generate_token_pairs_and_save(
    ip: String,
    uid: UserId,
    ua: String,
    device_info: String,
    sql_pool: &PgPool,
) -> anyhow::Result<TokenPair> {
    let expires_in = Utc::now() + Duration::minutes(5);
    let access_token = jwt::generate_access_token(&uid.to_string(), expires_in.timestamp());
    let (refresh_token, claims) = jwt::generate_refresh_token(&uid.to_string());

    let entity = RefreshToken {
        id: 0,
        user_id: uid,
        token_id: claims.jti,
        token_value: refresh_token.clone(),
        expires_time: DateTime::from_timestamp(claims.exp as i64, 0).unwrap(),
        create_time: chrono::Utc::now(),
        last_used_time: None,
        device_info: Some(device_info),
        ip_address: Some(ip),
        is_revoked: false,
        user_agent: Some(ua),
    };

    RefreshTokenDao::insert(sql_pool, &entity).await?;

    Ok(TokenPair {
        access_token,
        refresh_token,
        expires_in,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CaptchaReq {
    pub captcha_key: String,
}

#[debug_handler]
async fn captcha(
    state: State<AppState>,
    _: Query<CaptchaReq>,
) -> (StatusCode, Html<String>) {
    let cfg = match state.config.get_and_parse::<TurnstileCfg>("turnstile") {
        Ok(v) => { v }
        Err(err) => {
            error!("{:?}", err);
            return (StatusCode::INTERNAL_SERVER_ERROR, Html("Error".to_string()));
        }
    };

    let html = CAPTCHA_HTML.replace("{{API_BASE_URL}}", cfg.api_base_url.as_str())
        .replace("{{SITE_KEY}}", cfg.site_key.as_str());
    (StatusCode::OK, Html(html))
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GenerateCaptchaResp {
    pub captcha_key: String,
    pub url: String,
    /// Cloudflare Turnstile public site key so Web clients can embed Turnstile inline without opening a popup.
    /// @since 261217
    pub site_key: String,
    /// `true` when Turnstile is running in mock mode and the challenge is already satisfied.
    /// @since 261217
    pub already_passed: bool,
}

const CAPTCHA_HTML: &str = include_str!("captcha.html");

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TurnstileCfg {
    pub captcha_page_url: String,
    pub api_base_url: String,
    pub site_key: String,
    pub secret_key: String,
    /// Skip Cloudflare API calls — captcha always passes.  For dev / test environments.
    #[serde(default)]
    pub mock: bool,
}

/// Optional attribution parameters piggybacked on `GET /api/auth/captcha/generate`.
/// @since 261217
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GenerateCaptchaReq {
    /// Auth flow (`login` | `register` | `reset_password`). Omitted or unrecognized values fall back to `unknown`.
    #[serde(default)]
    pub flow: Option<String>,
    /// Namespaced or app entry scene (e.g. `topbar`, `song_like`, `website.song_page`).
    #[serde(default)]
    pub source: Option<String>,
}

#[debug_handler]
async fn generate_captcha(
    mut state: State<AppState>,
    RequestClientInfo(client): RequestClientInfo,
    Query(req): Query<GenerateCaptchaReq>,
) -> WebResult<GenerateCaptchaResp> {
    let cfg = state.config.get_and_parse::<TurnstileCfg>("turnstile")?;
    let key = service::captcha::generate_new_captcha(&mut state.redis_conn, &cfg).await?;
    let flow = AuthFlow::from_client(req.flow.as_deref());
    let auth_source = ClientAuthSource::from_request(req.source.as_deref(), None);

    record_auth_event("captcha_generate", flow, &auth_source, client.platform, "ok");
    ok!(GenerateCaptchaResp {
        captcha_key: key.clone(),
        url: format!("{}?captcha_key={}", cfg.captcha_page_url, key),
        site_key: cfg.site_key,
        already_passed: cfg.mock,
    })
}

/// @since 261217
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CaptchaStatusResp {
    pub status: CaptchaStatus,
}

/// Polls the status of a generated `captcha_key` so desktop / external-browser fallback flows can
/// advance automatically once verification completes.
/// @since 261217
#[debug_handler]
async fn captcha_status(
    mut state: State<AppState>,
    Query(req): Query<CaptchaReq>,
) -> WebResult<CaptchaStatusResp> {
    let status = get_captcha_status(&mut state.redis_conn, req.captcha_key.trim()).await?;
    ok!(CaptchaStatusResp { status })
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SubmitCaptchaReq {
    pub captcha_key: String,
    pub token: String,
}

async fn submit_captcha(
    mut state: State<AppState>,
    RequestClientInfo(client): RequestClientInfo,
    req: Json<SubmitCaptchaReq>,
) -> WebResult<()> {
    let cfg = state.config.get_and_parse::<TurnstileCfg>("turnstile")?;
    let pass = service::captcha::submit_captcha(&cfg, &mut state.redis_conn, &req.captcha_key, &req.token).await?;
    let auth_source = ClientAuthSource::unknown();
    if pass {
        record_auth_event("captcha_submit", AuthFlow::Unknown, &auth_source, client.platform, "ok");
        ok!(())
    } else {
        record_auth_event("captcha_submit", AuthFlow::Unknown, &auth_source, client.platform, "fail");
        err!("captcha_failed", "Captcha verification failed")
    }
}