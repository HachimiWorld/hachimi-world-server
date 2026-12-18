pub mod common;

use crate::common::auth::{generate_pass_captcha_key, generate_pass_verification_code, with_new_random_test_user};
use crate::common::{assert_is_err, assert_is_ok, CommonParse};
use chrono::{Duration, Utc};
use common::with_test_environment;
use hachimi_world_server::web::jwt::{generate_access_token, generate_refresh_token_with_exp};
use hachimi_world_server::web::routes::auth::{DeviceListResp, DeviceLogoutReq, EmailRegisterReq, LoginReq, LoginResp, RefreshTokenReq, ResetPasswordReq, TokenPair};
use hachimi_world_server::{service, web};
use reqwest::StatusCode;
use web::routes::auth::SendVerificationReq;

#[tokio::test]
async fn test_send_verification_code() {
    with_test_environment(|env| async move {
        let resp = env
            .api
            .post(
                "/auth/send_email_code",
                &SendVerificationReq {
                    email: "test@example.com".to_string(),
                    flow: None,
                    source: None,
                },
            ).await;
        assert_is_ok(resp).await;
    }).await;
}

#[tokio::test]
async fn test_register_and_login() {
    with_test_environment(|mut env| async move {
        let random_email = format!("test_{}@example.com", uuid::Uuid::new_v4());

        // Put a fake email code for test
        let code = generate_pass_verification_code(&mut env.redis, &random_email).await;

        let captcha_key = generate_pass_captcha_key(&env.api).await;
        // Test register with code
        let resp = env.api.post(
            "/auth/register/email",
            &EmailRegisterReq {
                email: random_email.clone(),
                password: "test12345678".to_string(),
                code,
                device_info: "test".to_string(),
                captcha_key,
                source: None,
                source_extra: None,
            },
        ).await;
        assert_is_ok(resp).await;

        // Test login with a wrong password
        let captcha_key = generate_pass_captcha_key(&env.api).await;
        let resp = env.api.post(
            "/auth/login/email",
            &LoginReq {
                email: random_email.clone(),
                password: "1234".to_string(),
                device_info: "test".to_string(),
                code: None,
                captcha_key,
                source: None,
            },
        ).await;
        assert_is_err(resp).await;

        // Test login with the correct password
        let captcha_key = generate_pass_captcha_key(&env.api).await;
        let resp: LoginResp = env.api.post(
            "/auth/login/email",
            &LoginReq {
                email: random_email.clone(),
                password: "test12345678".to_string(),
                device_info: "test".to_string(),
                code: None,
                captcha_key,
                source: Some("topbar".to_string()),
            },
        ).await.parse_resp::<LoginResp>().await.unwrap();
        assert!(!resp.token.access_token.is_empty());
        assert!(!resp.token.refresh_token.is_empty());
    }).await;
}

#[tokio::test]
async fn test_refresh_token() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;

        let new_token: TokenPair = env.api.post("/auth/refresh_token", &RefreshTokenReq {
            refresh_token: user.token.refresh_token.clone(),
            device_info: "test".to_string(),
        }).await.parse_resp::<TokenPair>().await.unwrap();

        assert!(!new_token.access_token.is_empty());
        assert!(!new_token.refresh_token.is_empty());
    }).await;
}

#[tokio::test]
async fn test_refresh_token_should_reject_expired_token() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        // Generate an expired refresh token for test
        let expired_refresh_token = generate_refresh_token_with_exp(
            &user.uid.to_string(),
            chrono::Utc::now() - Duration::days(1)
        );
        let resp = env.api.post("/auth/refresh_token", &RefreshTokenReq {
            refresh_token: expired_refresh_token.0,
            device_info: "test".to_string(),
        }).await.parse_resp::<TokenPair>().await.unwrap_err();
        assert_eq!("token_expired", resp.code);
    }).await;
}

#[tokio::test]
async fn test_device_management() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;

        let captcha_key = generate_pass_captcha_key(&env.api).await;
        let second_login: LoginResp = env.api.post(
            "/auth/login/email",
            &LoginReq {
                email: user.email.clone(),
                password: "test12345678".to_string(),
                device_info: "test-device-2".to_string(),
                code: None,
                captcha_key,
                source: None,
            },
        ).await.parse_resp::<LoginResp>().await.unwrap();

        env.api.set_token(second_login.token.access_token.clone());
        let resp: DeviceListResp = env.api.get("/auth/device/list").await.parse_resp().await.unwrap();
        assert_eq!(2, resp.devices.len());

        let second_device = resp
            .devices
            .iter()
            .find(|d| d.device_info.as_deref() == Some("test-device-2"))
            .expect("second device should exist");

        let resp = env.api.post("/auth/device/logout", &DeviceLogoutReq {
            device_id: second_device.id,
        }).await;
        assert_is_ok(resp).await;

        let resp = env.api.post("/auth/refresh_token", &RefreshTokenReq {
            refresh_token: second_login.token.refresh_token,
            device_info: "test-device-2".to_string(),
        }).await;
        assert_is_err(resp).await;
    }).await;
}

#[tokio::test]
async fn test_reset_password() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;

        let captcha_key = generate_pass_captcha_key(&env.api).await;
        service::verification_code::set_code(&mut env.redis, &user.email, "12345678").await.unwrap();
        let resp = env.api.post("/auth/reset_password", &ResetPasswordReq {
            email: user.email.clone(),
            code: "12345678".to_string(),
            new_password: "test-changed".to_string(),
            logout_all_devices: true,
            captcha_key,
        }).await;
        assert_is_ok(resp).await;

        let resp = env.api.post("/auth/refresh_token", &RefreshTokenReq {
            refresh_token: user.token.refresh_token,
            device_info: "test".to_string(),
        }).await;
        assert_is_err(resp).await;

        let captcha_key = generate_pass_captcha_key(&env.api).await;
        let resp = env.api.post("/auth/login/email", &LoginReq {
            email: user.email.clone(),
            password: "test12345678".to_string(),
            device_info: "test".to_string(),
            code: None,
            captcha_key,
            source: None,
        }).await;
        assert_is_err(resp).await;

        let captcha_key = generate_pass_captcha_key(&env.api).await;
        let resp = env.api.post("/auth/login/email", &LoginReq {
            email: user.email,
            password: "test-changed".to_string(),
            device_info: "test".to_string(),
            code: None,
            captcha_key,
            source: None,
        }).await;
        assert_is_ok(resp).await;
    }).await;
}

#[tokio::test]
async fn test_max_verification_code_retries() {
    with_test_environment(|mut env| async move {
        let random_email = format!("test_{}@example.com", uuid::Uuid::new_v4());

        // Set a known verification code
        service::verification_code::set_code(&mut env.redis, &random_email, "12345678")
            .await
            .unwrap();

        // Submit wrong code 4 times — on the 4th attempt the retry counter exceeds 3
        // and the code is automatically invalidated
        for _ in 0..4 {
            let captcha_key = generate_pass_captcha_key(&env.api).await;
            let resp = env.api.post(
                "/auth/register/email",
                &EmailRegisterReq {
                    email: random_email.clone(),
                    password: "test12345678".to_string(),
                    code: "000000".to_string(),
                    device_info: "test".to_string(),
                    captcha_key,
                    source: None,
                    source_extra: None,
                },
            ).await;
            assert_is_err(resp).await;
        }

        // Now the correct code should also be rejected because it was invalidated
        let captcha_key = generate_pass_captcha_key(&env.api).await;
        let resp = env.api.post(
            "/auth/register/email",
            &EmailRegisterReq {
                email: random_email.clone(),
                password: "test12345678".to_string(),
                code: "12345678".to_string(),
                device_info: "test".to_string(),
                captcha_key,
                source: None,
                source_extra: None,
            },
        ).await;
        assert_is_err(resp).await;
    }).await;
}


#[tokio::test]
async fn test_access_protected_url_without_token() {
    with_test_environment(|env| async move {
        let resp = env.api.get("/auth/protected").await;
        assert_eq!(StatusCode::UNAUTHORIZED, resp.status());
    }).await;
}

#[tokio::test]
async fn test_access_with_expired_token() {
    with_test_environment(|mut env| async move {
        let expires_in = Utc::now() - chrono::Duration::days(1);
        let token = generate_access_token("0", expires_in.timestamp());
        env.api.set_token(token);

        let resp = env.api.get("/auth/protected").await;
        assert_eq!(StatusCode::UNAUTHORIZED, resp.status());
    }).await;
}

#[tokio::test]
async fn test_captcha_generate_and_status_polling() {
    use hachimi_world_server::service::captcha::CaptchaStatus;
    use hachimi_world_server::web::routes::auth::{CaptchaStatusResp, GenerateCaptchaResp};

    with_test_environment(|env| async move {
        let generated: GenerateCaptchaResp = env
            .api
            .get("/auth/captcha/generate?flow=register&source=song_like")
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(!generated.captcha_key.is_empty());
        assert!(!generated.site_key.is_empty());
        assert!(generated.already_passed);

        let status: CaptchaStatusResp = env
            .api
            .get(&format!("/auth/captcha/status?captcha_key={}", generated.captcha_key))
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(CaptchaStatus::Passed, status.status);

        let unknown: CaptchaStatusResp = env
            .api
            .get("/auth/captcha/status?captcha_key=missing-key")
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(CaptchaStatus::Expired, unknown.status);
    })
    .await;
}

#[tokio::test]
async fn test_send_email_code_validates_email_and_blocks_disposable_domains() {
    with_test_environment(|env| async move {
        let invalid = env
            .api
            .post(
                "/auth/send_email_code",
                &SendVerificationReq {
                    email: "not-an-email".to_string(),
                    flow: Some("register".to_string()),
                    source: Some("topbar".to_string()),
                },
            )
            .await
            .parse_resp::<()>()
            .await
            .unwrap_err();
        assert_eq!("invalid_email", invalid.code);

        let disposable = env
            .api
            .post(
                "/auth/send_email_code",
                &SendVerificationReq {
                    email: "bot@mailinator.com".to_string(),
                    flow: Some("register".to_string()),
                    source: Some("need_login".to_string()),
                },
            )
            .await
            .parse_resp::<()>()
            .await
            .unwrap_err();
        assert_eq!("disposable_email", disposable.code);

        let trimmed_ok = env
            .api
            .post(
                "/auth/send_email_code",
                &SendVerificationReq {
                    email: "  trimmed_ok@example.com  ".to_string(),
                    flow: Some("register".to_string()),
                    source: Some("song_like".to_string()),
                },
            )
            .await;
        assert_is_ok(trimmed_ok).await;
    })
    .await;
}

#[tokio::test]
async fn test_register_and_reset_do_not_burn_otp_on_short_password_or_bad_captcha() {
    use hachimi_world_server::web::routes::auth::EmailRegisterResp;

    with_test_environment(|mut env| async move {
        let email = format!("p0_reg_{}@example.com", uuid::Uuid::new_v4());
        let code = generate_pass_verification_code(&mut env.redis, &email).await;
        let captcha_key = generate_pass_captcha_key(&env.api).await;

        // 6-char password fails format check BEFORE consuming OTP or captcha
        let short_err = env
            .api
            .post(
                "/auth/register/email",
                &EmailRegisterReq {
                    email: format!("  {email}  "),
                    password: "123456".to_string(),
                    code: code.clone(),
                    device_info: "Android (release-android)".to_string(),
                    captcha_key: captcha_key.clone(),
                    source: Some("song_like".to_string()),
                    source_extra: None,
                },
            )
            .await
            .parse_resp::<EmailRegisterResp>()
            .await
            .unwrap_err();
        assert_eq!("invalid_password", short_err.code);

        // Retrying immediately with an 8+ char password and the SAME OTP + captcha succeeds
        let reg_ok: EmailRegisterResp = env
            .api
            .post(
                "/auth/register/email",
                &EmailRegisterReq {
                    email: format!("  {email}  "),
                    password: "12345678".to_string(),
                    code,
                    device_info: "Android (release-android)".to_string(),
                    captcha_key,
                    source: Some("song_like".to_string()),
                    source_extra: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(reg_ok.generated_username.starts_with("神人"));

        // Reset password with invalid captcha must NOT destroy the OTP in Redis
        let reset_code = generate_pass_verification_code(&mut env.redis, &email).await;
        let bad_captcha_err = env
            .api
            .post(
                "/auth/reset_password",
                &ResetPasswordReq {
                    email: email.clone(),
                    code: reset_code.clone(),
                    new_password: "new-password-123".to_string(),
                    logout_all_devices: false,
                    captcha_key: "non-existent-captcha".to_string(),
                },
            )
            .await
            .parse_resp::<()>()
            .await
            .unwrap_err();
        assert_eq!("invalid_captcha", bad_captcha_err.code);

        // Now retry reset_password with a valid captcha and the SAME reset_code
        let good_captcha = generate_pass_captcha_key(&env.api).await;
        let reset_ok = env
            .api
            .post(
                "/auth/reset_password",
                &ResetPasswordReq {
                    email: email.clone(),
                    code: reset_code,
                    new_password: "new-password-123".to_string(),
                    logout_all_devices: false,
                    captcha_key: good_captcha,
                },
            )
            .await;
        assert_is_ok(reset_ok).await;
    })
    .await;
}

#[tokio::test]
async fn test_login_consumes_captcha_and_legacy_desktop_client_device_upgrades_on_refresh() {
    use hachimi_world_server::db::moment::MomentId;
    use hachimi_world_server::db::song::SongId;
    use hachimi_world_server::db::user::{UserDao, UserId};
    use hachimi_world_server::db::CrudDao;
    use hachimi_world_server::service::auth_source::AppAuthSourceExtra;
    use hachimi_world_server::web::routes::auth::EmailRegisterResp;
    use serde_json::json;

    with_test_environment(|mut env| async move {
        let email = format!("p0_login_{}@example.com", uuid::Uuid::new_v4());
        let code = generate_pass_verification_code(&mut env.redis, &email).await;
        let captcha_key = generate_pass_captcha_key(&env.api).await;

        let reg: EmailRegisterResp = env
            .api
            .post(
                "/auth/register/email",
                &EmailRegisterReq {
                    email: email.clone(),
                    password: "test12345678".to_string(),
                    code,
                    device_info: "Desktop Client".to_string(),
                    captcha_key,
                    source: Some("song_like".to_string()),
                    source_extra: Some(AppAuthSourceExtra {
                        song_id: Some(SongId(42)),
                        moment_id: Some(MomentId(999)), // unrelated to song_like -> pruned
                        inviter_uid: Some(UserId(7)),
                        ..Default::default()
                    }),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        let saved_user = UserDao::get_by_id(&env.pool, reg.uid)
            .await
            .unwrap()
            .expect("registered user row must exist");
        assert_eq!(saved_user.register_source.as_deref(), Some("app.song_like"));
        assert_eq!(
            saved_user.register_source_extra,
            Some(json!({ "song_id": 42, "inviter_uid": 7 }))
        );

        // Website referral source + invalid negative inviter_uid prunes cleanly without blocking signup
        let web_email = format!("p0_web_{}@example.com", uuid::Uuid::new_v4());
        let web_code = generate_pass_verification_code(&mut env.redis, &web_email).await;
        let web_captcha = generate_pass_captcha_key(&env.api).await;
        let web_reg: EmailRegisterResp = env
            .api
            .post(
                "/auth/register/email",
                &EmailRegisterReq {
                    email: web_email,
                    password: "test12345678".to_string(),
                    code: web_code,
                    device_info: "Web (release-web)".to_string(),
                    captcha_key: web_captcha,
                    source: Some("website.song_page".to_string()),
                    source_extra: Some(AppAuthSourceExtra {
                        song_id: Some(SongId(108)),
                        inviter_uid: Some(UserId(-5)),
                        ..Default::default()
                    }),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let web_user = UserDao::get_by_id(&env.pool, web_reg.uid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(web_user.register_source.as_deref(), Some("website.song_page"));
        assert_eq!(web_user.register_source_extra, Some(json!({ "song_id": 108 })));

        // Login consumes captcha_key on the first attempt so it cannot be replayed
        let login_captcha = generate_pass_captcha_key(&env.api).await;
        let wrong_pw = env
            .api
            .post(
                "/auth/login/email",
                &LoginReq {
                    email: email.clone(),
                    password: "wrong-password".to_string(),
                    device_info: "Desktop Client".to_string(),
                    code: None,
                    captcha_key: login_captcha.clone(),
                    source: Some("song_like".to_string()),
                },
            )
            .await
            .parse_resp::<LoginResp>()
            .await
            .unwrap_err();
        assert_eq!("password_not_match", wrong_pw.code);

        let replay_err = env
            .api
            .post(
                "/auth/login/email",
                &LoginReq {
                    email: email.clone(),
                    password: "test12345678".to_string(),
                    device_info: "Desktop Client".to_string(),
                    code: None,
                    captcha_key: login_captcha,
                    source: Some("song_like".to_string()),
                },
            )
            .await
            .parse_resp::<LoginResp>()
            .await
            .unwrap_err();
        assert_eq!("invalid_captcha", replay_err.code);

        // Pre-upgrade session with "Desktop Client" seamlessly upgrades to real phone model on refresh
        let upgraded: TokenPair = env
            .api
            .post(
                "/auth/refresh_token",
                &RefreshTokenReq {
                    refresh_token: reg.token.refresh_token,
                    device_info: "Xiaomi 23127PN0CC".to_string(),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        // Future client upgrade refining device model label (e.g. model code -> marketing name)
        // must also keep the refresh session alive and update the device list in place
        let refined: TokenPair = env
            .api
            .post(
                "/auth/refresh_token",
                &RefreshTokenReq {
                    refresh_token: upgraded.refresh_token,
                    device_info: "Xiaomi 14".to_string(),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        env.api.set_token(refined.access_token);
        let devices: hachimi_world_server::web::routes::auth::DeviceListResp = env
            .api
            .get("/auth/device/list")
            .await
            .parse_resp()
            .await
            .unwrap();
        env.api.clear_token();
        assert!(
            devices
                .devices
                .iter()
                .any(|d| d.device_info.as_deref() == Some("Xiaomi 14")),
            "expected device_info to upgrade in-place to 'Xiaomi 14', got: {:?}",
            devices.devices
        );

        // Removed client funnel endpoint must no longer exist
        let removed = env.api.post("/auth/funnel", &json!({"stage": "auth_open"})).await;
        assert_eq!(StatusCode::NOT_FOUND, removed.status());
    })
    .await;
}


