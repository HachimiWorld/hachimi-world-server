pub mod common;

use crate::common::auth::{generate_pass_captcha_key, generate_pass_verification_code, with_new_random_test_user};
use crate::common::{assert_is_err, assert_is_ok, CommonParse};
use chrono::{Duration, Utc};
use common::with_test_environment;
use hachimi_world_server::db::moment::MomentId;
use hachimi_world_server::db::song::SongId;
use hachimi_world_server::db::user::{UserDao, UserId};
use hachimi_world_server::db::CrudDao;
use hachimi_world_server::service::auth_source::AppAuthSourceExtra;
use hachimi_world_server::web::jwt::{generate_access_token, generate_refresh_token_with_exp};
use hachimi_world_server::web::routes::auth::{DeviceListResp, DeviceLogoutReq, EmailRegisterReq, EmailRegisterResp, GenerateCaptchaResp, LoginReq, LoginResp, RefreshTokenReq, ResetPasswordReq, TokenPair};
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
                source: None,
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
            .get("/auth/captcha/generate")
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
async fn test_login_consumes_captcha_once_and_reset_preserves_otp_on_bad_captcha() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;

        // First login attempt consumes captcha_key even if password fails
        let login_captcha = generate_pass_captcha_key(&env.api).await;
        let wrong_pw = env
            .api
            .post(
                "/auth/login/email",
                &LoginReq {
                    email: user.email.clone(),
                    password: "wrong-password".to_string(),
                    device_info: "test".to_string(),
                    code: None,
                    captcha_key: login_captcha.clone(),
                    source: None,
                },
            )
            .await
            .parse_resp::<LoginResp>()
            .await
            .unwrap_err();
        assert_eq!("password_not_match", wrong_pw.code);

        let second_attempt = env
            .api
            .post(
                "/auth/login/email",
                &LoginReq {
                    email: user.email.clone(),
                    password: "test12345678".to_string(),
                    device_info: "test".to_string(),
                    code: None,
                    captcha_key: login_captcha,
                    source: None,
                },
            )
            .await
            .parse_resp::<LoginResp>()
            .await
            .unwrap_err();
        assert_eq!("invalid_captcha", second_attempt.code);

        // Reset password with an invalid captcha must NOT destroy the user's OTP
        let reset_code = generate_pass_verification_code(&mut env.redis, &user.email).await;
        let bad_captcha = env
            .api
            .post(
                "/auth/reset_password",
                &ResetPasswordReq {
                    email: user.email.clone(),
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
        assert_eq!("invalid_captcha", bad_captcha.code);

        let good_captcha = generate_pass_captcha_key(&env.api).await;
        let reset_ok = env
            .api
            .post(
                "/auth/reset_password",
                &ResetPasswordReq {
                    email: user.email.clone(),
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
async fn test_refresh_token_updates_device_info_in_place() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;

        // Upgrading a client from a legacy label (e.g. "Desktop Client") to a real device model
        // must succeed and update the stored device label in place.
        let refreshed: TokenPair = env
            .api
            .post(
                "/auth/refresh_token",
                &RefreshTokenReq {
                    refresh_token: user.token.refresh_token.clone(),
                    device_info: "  Xiaomi 14  ".to_string(),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(!refreshed.access_token.is_empty());

        env.api.set_token(refreshed.access_token.clone());
        let devices: DeviceListResp = env
            .api
            .get("/auth/device/list")
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(1, devices.devices.len());
        assert_eq!(Some("Xiaomi 14"), devices.devices[0].device_info.as_deref());

        // Blank device_info preserves the existing stored label.
        let refreshed_blank: TokenPair = env
            .api
            .post(
                "/auth/refresh_token",
                &RefreshTokenReq {
                    refresh_token: refreshed.refresh_token.clone(),
                    device_info: "   ".to_string(),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        env.api.set_token(refreshed_blank.access_token);
        let devices_after_blank: DeviceListResp = env
            .api
            .get("/auth/device/list")
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(
            Some("Xiaomi 14"),
            devices_after_blank.devices[0].device_info.as_deref()
        );
    })
    .await;
}

#[tokio::test]
async fn test_disposable_email_blocked_on_send_code_and_register() {
    with_test_environment(|mut env| async move {
        let email = format!("spam_{}@mailinator.com", uuid::Uuid::new_v4());

        let send_err = env
            .api
            .post(
                "/auth/send_email_code",
                &SendVerificationReq {
                    email: email.clone(),
                    flow: None,
                    source: None,
                },
            )
            .await
            .parse_resp::<()>()
            .await
            .unwrap_err();
        assert_eq!("disposable_email", send_err.code);

        let code = generate_pass_verification_code(&mut env.redis, &email).await;
        let captcha_key = generate_pass_captcha_key(&env.api).await;
        let reg_err = env
            .api
            .post(
                "/auth/register/email",
                &EmailRegisterReq {
                    email,
                    password: "valid-password-123".to_string(),
                    code,
                    device_info: "test".to_string(),
                    captcha_key,
                    source: None,
                    source_extra: None,
                },
            )
            .await
            .parse_resp::<hachimi_world_server::web::routes::auth::EmailRegisterResp>()
            .await
            .unwrap_err();
        assert_eq!("disposable_email", reg_err.code);
    })
    .await;
}

#[tokio::test]
async fn test_send_email_code_validates_format_and_enforces_cooldown_and_clear() {
    with_test_environment(|mut env| async move {
        // Invalid format rejected before touching cooldown
        let bad_fmt = env
            .api
            .post(
                "/auth/send_email_code",
                &SendVerificationReq {
                    email: "not-an-email".to_string(),
                    flow: None,
                    source: None,
                },
            )
            .await
            .parse_resp::<()>()
            .await
            .unwrap_err();
        assert_eq!("invalid_email", bad_fmt.code);

        // Trimmed normal email succeeds and triggers 60s cooldown on immediate resend
        let email = format!("otp_{}@example.com", uuid::Uuid::new_v4());
        let first = env
            .api
            .post(
                "/auth/send_email_code",
                &SendVerificationReq {
                    email: format!("  {email}  "),
                    flow: None,
                    source: None,
                },
            )
            .await;
        assert_is_ok(first).await;

        let second = env
            .api
            .post(
                "/auth/send_email_code",
                &SendVerificationReq {
                    email: email.clone(),
                    flow: None,
                    source: None,
                },
            )
            .await
            .parse_resp::<()>()
            .await
            .unwrap_err();
        assert_eq!("too_many_requests", second.code);

        // Clear cooldown & code helper works cleanly
        service::verification_code::clear_limit_and_code(&mut env.redis, &email)
            .await
            .unwrap();
        let after_clear = env
            .api
            .post(
                "/auth/send_email_code",
                &SendVerificationReq {
                    email,
                    flow: None,
                    source: None,
                },
            )
            .await;
        assert_is_ok(after_clear).await;
    })
    .await;
}

#[tokio::test]
async fn test_register_prevalidates_format_and_preserves_captcha_on_bad_code() {
    with_test_environment(|mut env| async move {
        let email = format!("reg_preval_{}@example.com", uuid::Uuid::new_v4());
        let captcha_key = generate_pass_captcha_key(&env.api).await;

        // Short password fails before consuming captcha
        let short_pw = env
            .api
            .post(
                "/auth/register/email",
                &EmailRegisterReq {
                    email: email.clone(),
                    password: "short".to_string(),
                    code: "000000".to_string(),
                    device_info: "test".to_string(),
                    captcha_key: captcha_key.clone(),
                    source: None,
                    source_extra: None,
                },
            )
            .await
            .parse_resp::<hachimi_world_server::web::routes::auth::EmailRegisterResp>()
            .await
            .unwrap_err();
        assert_eq!("invalid_password", short_pw.code);

        // Wrong verification code preserves solved captcha for retry
        let real_code = generate_pass_verification_code(&mut env.redis, &email).await;
        let bad_code = env
            .api
            .post(
                "/auth/register/email",
                &EmailRegisterReq {
                    email: format!("  {email}  "),
                    password: "valid-password-123".to_string(),
                    code: "999999".to_string(),
                    device_info: "test".to_string(),
                    captcha_key: captcha_key.clone(),
                    source: None,
                    source_extra: None,
                },
            )
            .await
            .parse_resp::<hachimi_world_server::web::routes::auth::EmailRegisterResp>()
            .await
            .unwrap_err();
        assert_eq!("invalid_verify_code", bad_code.code);

        // Same captcha_key still succeeds once the right code (with spaces) is supplied
        let ok_resp = env
            .api
            .post(
                "/auth/register/email",
                &EmailRegisterReq {
                    email: format!("  {email}  "),
                    password: "valid-password-123".to_string(),
                    code: format!("  {real_code}  "),
                    device_info: "test".to_string(),
                    captcha_key,
                    source: None,
                    source_extra: None,
                },
            )
            .await;
        assert_is_ok(ok_resp).await;
    })
    .await;
}

#[tokio::test]
async fn test_register_persists_typed_source_and_prunes_extra() {
    with_test_environment(|mut env| async move {
        // 1. App scene with whitelisted song_id + inviter_uid (unrelated moment_id must be pruned)
        let email_app = format!("src_app_{}@example.com", uuid::Uuid::new_v4());
        let code_app = generate_pass_verification_code(&mut env.redis, &email_app).await;
        let captcha_app: GenerateCaptchaResp = env
            .api
            .get("/auth/captcha/generate?flow=register&source=song_like")
            .await
            .parse_resp()
            .await
            .unwrap();
        let resp_app: EmailRegisterResp = env
            .api
            .post(
                "/auth/register/email",
                &EmailRegisterReq {
                    email: email_app,
                    password: "valid-password-123".to_string(),
                    code: code_app,
                    device_info: "Xiaomi 14".to_string(),
                    captcha_key: captcha_app.captcha_key,
                    source: Some("song_like".to_string()),
                    source_extra: Some(AppAuthSourceExtra {
                        song_id: Some(SongId(42)),
                        moment_id: Some(MomentId(99)), // unrelated to song_like -> pruned
                        inviter_uid: Some(UserId(7)),
                        ..Default::default()
                    }),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        let user_app = UserDao::get_by_id(&env.pool, resp_app.uid)
            .await
            .unwrap()
            .expect("registered user should exist");
        assert_eq!(user_app.register_source.as_deref(), Some("app.song_like"));
        assert_eq!(
            user_app.register_source_extra,
            Some(serde_json::json!({ "song_id": 42, "inviter_uid": 7 }))
        );

        // 2. Website channel + unknown scene gracefully falls back without rejecting signup
        let email_web = format!("src_web_{}@example.com", uuid::Uuid::new_v4());
        let code_web = generate_pass_verification_code(&mut env.redis, &email_web).await;
        let captcha_web = generate_pass_captcha_key(&env.api).await;
        let resp_web: EmailRegisterResp = env
            .api
            .post(
                "/auth/register/email",
                &EmailRegisterReq {
                    email: email_web,
                    password: "valid-password-123".to_string(),
                    code: code_web,
                    device_info: "Chrome on macOS".to_string(),
                    captcha_key: captcha_web,
                    source: Some("website.song_page".to_string()),
                    source_extra: Some(AppAuthSourceExtra {
                        song_id: Some(SongId(0)), // non-positive -> dropped -> SQL NULL
                        ..Default::default()
                    }),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        let user_web = UserDao::get_by_id(&env.pool, resp_web.uid)
            .await
            .unwrap()
            .expect("website user should exist");
        assert_eq!(user_web.register_source.as_deref(), Some("website.song_page"));
        assert_eq!(user_web.register_source_extra, None);

        // 3. Unrecognized client source falls back to app.unknown without blocking signup
        let email_unk = format!("src_unk_{}@example.com", uuid::Uuid::new_v4());
        let code_unk = generate_pass_verification_code(&mut env.redis, &email_unk).await;
        let captcha_unk = generate_pass_captcha_key(&env.api).await;
        let resp_unk: EmailRegisterResp = env
            .api
            .post(
                "/auth/register/email",
                &EmailRegisterReq {
                    email: email_unk,
                    password: "valid-password-123".to_string(),
                    code: code_unk,
                    device_info: "test".to_string(),
                    captcha_key: captcha_unk,
                    source: Some("arbitrary_untrusted_input".to_string()),
                    source_extra: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        let user_unk = UserDao::get_by_id(&env.pool, resp_unk.uid)
            .await
            .unwrap()
            .expect("fallback user should exist");
        assert_eq!(user_unk.register_source.as_deref(), Some("app.unknown"));
        assert_eq!(user_unk.register_source_extra, None);
    })
    .await;
}

