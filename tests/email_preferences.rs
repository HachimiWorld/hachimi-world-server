mod common;

use crate::common::auth::with_new_random_test_user;
use crate::common::{CommonParse, with_test_environment};
use chrono::Utc;
use hachimi_world_server::db::user::UserId;
use hachimi_world_server::service::email_preferences::{
    build_unsubscribe_links, list_preference_events_by_attribution, list_preference_events_by_user,
    CampaignPref, CommentPref, EmailPreferenceItem, EmailPreferenceItemInput, EmailPreferences,
    EmailPreferencesPatch, EmailPreferencesResp, MentionPref, PreferenceUpdateVia, ReplyPref,
    UnsubscribeScope, UpdateEmailPreferencesReq,
};
use hachimi_world_server::web::routes::email::{
    TokenEmailPreferencesResp, UpdateTokenEmailPreferencesReq,
};
use reqwest::StatusCode;
use std::collections::BTreeMap;

fn items_to_map(items: &[EmailPreferenceItem]) -> BTreeMap<String, bool> {
    items
        .iter()
        .map(|it| (it.category.clone(), it.enabled))
        .collect()
}

fn map_of(pairs: &[(&str, bool)]) -> BTreeMap<String, bool> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), *v))
        .collect()
}

fn inputs_of(pairs: &[(&str, bool)]) -> Vec<EmailPreferenceItemInput> {
    pairs
        .iter()
        .map(|(k, v)| EmailPreferenceItemInput {
            category: (*k).to_string(),
            enabled: *v,
        })
        .collect()
}

#[tokio::test]
async fn test_logged_in_email_preferences_default_opt_in_and_partial_patch() {
    with_test_environment(|mut env| async move {
        // Unauthenticated requests are rejected with 401
        assert_eq!(
            env.api.get("/user/email_preferences").await.status(),
            StatusCode::UNAUTHORIZED
        );

        let user = with_new_random_test_user(&mut env).await;
        env.api.set_token(user.token.access_token.clone());

        // Default opt-in when user has no rows in user_email_preferences, with group metadata
        let initial: EmailPreferencesResp = env
            .api
            .get("/user/email_preferences")
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(initial, EmailPreferences::default().to_resp());
        assert_eq!(
            initial
                .items
                .iter()
                .find(|it| it.category == "comment")
                .and_then(|it| it.group.as_deref()),
            Some("activity_digest")
        );
        assert_eq!(
            initial
                .items
                .iter()
                .find(|it| it.category == "campaign")
                .and_then(|it| it.group.as_deref()),
            None
        );

        // Granular partial update: disabling `comment` and `like` leaves `reply`, `mention`, `follow`, and `campaign` enabled!
        let updated: EmailPreferencesResp = env
            .api
            .post(
                "/user/update_email_preferences",
                &UpdateEmailPreferencesReq {
                    items: inputs_of(&[("comment", false), ("like", false)]),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(
            items_to_map(&updated.items),
            map_of(&[
                ("comment", false),
                ("reply", true),
                ("mention", true),
                ("like", false),
                ("follow", true),
                ("campaign", true),
            ])
        );

        // Subsequent GET reflects persisted state
        let reloaded: EmailPreferencesResp = env
            .api
            .get("/user/email_preferences")
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(reloaded, updated);

        // Append-only event log recorded the 2 real transitions (`in_app`, no attribution)
        let events_after_first = list_preference_events_by_user(&env.pool, user.uid, 20)
            .await
            .unwrap();
        assert_eq!(events_after_first.len(), 2);
        assert!(events_after_first
            .iter()
            .all(|e| !e.enabled && e.via == "in_app" && e.attribution.is_none()));

        // Re-submitting the identical state is idempotent and appends 0 duplicate events
        let _: EmailPreferencesResp = env
            .api
            .post(
                "/user/update_email_preferences",
                &UpdateEmailPreferencesReq {
                    items: inputs_of(&[("comment", false), ("like", false)]),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(
            list_preference_events_by_user(&env.pool, user.uid, 20)
                .await
                .unwrap()
                .len(),
            2
        );

        // Unknown category key is rejected loudly with `invalid_category`
        let bad_err = env
            .api
            .post(
                "/user/update_email_preferences",
                &UpdateEmailPreferencesReq {
                    items: inputs_of(&[("nonexistent_category", false)]),
                },
            )
            .await
            .parse_resp::<EmailPreferencesResp>()
            .await
            .unwrap_err();
        assert_eq!(bad_err.code, "invalid_category");
    })
    .await
}

#[tokio::test]
async fn test_get_unsubscribe_redirects_without_mutating_and_post_executes_rfc8058_one_click() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        let uid = user.uid;
        let links = build_unsubscribe_links(
            &env.app_state.config,
            uid,
            &user.email,
            UnsubscribeScope::ACTIVITY_DIGEST,
            Some("digest:2027-01-02"),
            Utc::now(),
        )
        .unwrap();

        let no_redirect = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let bare_unsub_endpoint = format!("{}/api/email/unsubscribe", env.api.base_url());
        let unsub_endpoint = format!(
            "{bare_unsub_endpoint}?token={}",
            urlencoding::encode(&links.token)
        );

        // 0. GET without token redirects cleanly to the bare static unsubscribe page
        let bare_get_resp = no_redirect.get(&bare_unsub_endpoint).send().await.unwrap();
        assert_eq!(bare_get_resp.status(), StatusCode::FOUND);
        assert_eq!(
            bare_get_resp
                .headers()
                .get(reqwest::header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap(),
            "https://hachimi.world/account/unsubscribe/"
        );

        // 1. Link scanner / prefetcher sends GET -> 302 Found to static page, ZERO DB mutation!
        let get_resp = no_redirect.get(&unsub_endpoint).send().await.unwrap();
        assert_eq!(get_resp.status(), StatusCode::FOUND);
        let location = get_resp
            .headers()
            .get(reqwest::header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(location, links.web_page_url);

        let prefs_after_get =
            hachimi_world_server::service::email_preferences::get_preferences(&env.pool, uid)
                .await
                .unwrap();
        assert_eq!(
            prefs_after_get,
            EmailPreferences::default(),
            "GET /email/unsubscribe must never mutate user preferences"
        );

        // 2. Gmail / Apple Mail sends RFC 8058 POST (`List-Unsubscribe=One-Click`, form-urlencoded, no JWT)
        let post_resp = no_redirect
            .post(&unsub_endpoint)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body("List-Unsubscribe=One-Click")
            .send()
            .await
            .unwrap();
        assert_eq!(post_resp.status(), StatusCode::OK);

        // ActivityDigest group scope turns off all 5 community categories, leaving campaign untouched!
        let prefs_after_post =
            hachimi_world_server::service::email_preferences::get_preferences(&env.pool, uid)
                .await
                .unwrap();
        assert_eq!(
            items_to_map(&prefs_after_post.items()),
            map_of(&[
                ("comment", false),
                ("reply", false),
                ("mention", false),
                ("like", false),
                ("follow", false),
                ("campaign", true),
            ])
        );

        // 3. POST passing token inside `application/x-www-form-urlencoded` body (without query param) also works
        let comment_links = build_unsubscribe_links(
            &env.app_state.config,
            uid,
            &user.email,
            UnsubscribeScope::Category(CommentPref.into()),
            None,
            Utc::now(),
        )
        .unwrap();
        let mut re_enable = EmailPreferencesPatch::default();
        re_enable.set(CommentPref.into(), true);
        re_enable.set(ReplyPref.into(), true);
        re_enable.set(MentionPref.into(), true);
        hachimi_world_server::service::email_preferences::update_preferences(
            &env.pool,
            uid,
            re_enable,
            PreferenceUpdateVia::InApp,
            None,
        )
        .await
        .unwrap();

        let form_body_resp = no_redirect
            .post(&bare_unsub_endpoint)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(format!(
                "List-Unsubscribe=One-Click&token={}",
                urlencoding::encode(&comment_links.token)
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(form_body_resp.status(), StatusCode::OK);
        let prefs_after_form =
            hachimi_world_server::service::email_preferences::get_preferences(&env.pool, uid)
                .await
                .unwrap();
        assert!(!prefs_after_form.get(CommentPref.into()));
        assert!(prefs_after_form.get(ReplyPref.into()));

        // 4. Apple Mail / RFC 8058 §3.2 multipart/form-data POST with opaque attribution envelope
        let campaign_links = build_unsubscribe_links(
            &env.app_state.config,
            uid,
            &user.email,
            UnsubscribeScope::Category(CampaignPref.into()),
            Some("opaque:batch-42"),
            Utc::now(),
        )
        .unwrap();

        let campaign_endpoint = format!(
            "{bare_unsub_endpoint}?token={}",
            urlencoding::encode(&campaign_links.token)
        );
        let mp_resp = no_redirect
            .post(&campaign_endpoint)
            .header(
                reqwest::header::CONTENT_TYPE,
                "multipart/form-data; boundary=------------------------rfc8058",
            )
            .body("--------------------------rfc8058\r\nContent-Disposition: form-data; name=\"List-Unsubscribe\"\r\n\r\nOne-Click\r\n--------------------------rfc8058--\r\n")
            .send()
            .await
            .unwrap();
        assert_eq!(mp_resp.status(), StatusCode::OK);

        let prefs_after_campaign =
            hachimi_world_server::service::email_preferences::get_preferences(&env.pool, uid)
                .await
                .unwrap();
        assert_eq!(
            items_to_map(&prefs_after_campaign.items()),
            map_of(&[
                ("comment", false),
                ("reply", true),
                ("mention", true),
                ("like", false),
                ("follow", false),
                ("campaign", false),
            ])
        );

        // Opaque attribution envelope is queryable by upstream callers and preserved even after
        // the user later changes the preference in-app
        let mut re_enable_campaign = EmailPreferencesPatch::default();
        re_enable_campaign.set(CampaignPref.into(), true);
        hachimi_world_server::service::email_preferences::update_preferences(
            &env.pool,
            uid,
            re_enable_campaign,
            PreferenceUpdateVia::InApp,
            None,
        )
        .await
        .unwrap();

        let attributed = list_preference_events_by_attribution(&env.pool, "opaque:batch-42", 10)
            .await
            .unwrap();
        assert_eq!(attributed.len(), 1);
        assert_eq!(attributed[0].user_id, uid);
        assert_eq!(attributed[0].category, "campaign");
        assert!(!attributed[0].enabled);
        assert_eq!(attributed[0].via, "one_click_post");
        assert_eq!(attributed[0].attribution.as_deref(), Some("opaque:batch-42"));

        // 5. Missing token or tampered token returns HTTP 400 Bad Request
        let missing_resp = no_redirect
            .post(&bare_unsub_endpoint)
            .header(reqwest::header::CONTENT_TYPE, "text/plain")
            .body("List-Unsubscribe=One-Click")
            .send()
            .await
            .unwrap();
        assert_eq!(missing_resp.status(), StatusCode::BAD_REQUEST);

        let missing_form_resp = no_redirect
            .post(&bare_unsub_endpoint)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body("List-Unsubscribe=One-Click")
            .send()
            .await
            .unwrap();
        assert_eq!(missing_form_resp.status(), StatusCode::BAD_REQUEST);

        let bad_resp = no_redirect
            .post(format!("{bare_unsub_endpoint}?token=v1.bad.token"))
            .body("List-Unsubscribe=One-Click")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);
    })
    .await
}

#[tokio::test]
async fn test_web_token_preferences_read_update_and_one_click_resubscribe() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        let uid = user.uid;
        let links = build_unsubscribe_links(
            &env.app_state.config,
            uid,
            &user.email,
            UnsubscribeScope::ACTIVITY_DIGEST,
            Some("digest:2027-01-02"),
            Utc::now(),
        )
        .unwrap();

        // Unauthenticated static page fetches preferences by token (zero PII in response)
        let path = format!(
            "/email/preferences_by_token?token={}",
            urlencoding::encode(&links.token)
        );
        let view: TokenEmailPreferencesResp =
            env.api.get(&path).await.parse_resp().await.unwrap();
        assert_eq!(view.scope, "activity_digest");
        assert_eq!(view.items, EmailPreferences::default().items());

        // User unsubscribes all 5 community categories from web page
        let unsubscribed: TokenEmailPreferencesResp = env
            .api
            .post(
                "/email/update_preferences_by_token",
                &UpdateTokenEmailPreferencesReq {
                    token: links.token.clone(),
                    items: inputs_of(&[
                        ("comment", false),
                        ("reply", false),
                        ("mention", false),
                        ("like", false),
                        ("follow", false),
                    ]),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(
            items_to_map(&unsubscribed.items),
            map_of(&[
                ("comment", false),
                ("reply", false),
                ("mention", false),
                ("like", false),
                ("follow", false),
                ("campaign", true),
            ])
        );

        // User clicks "恢复接收" (resubscribe) or selectively re-enables individual categories
        let resubscribed: TokenEmailPreferencesResp = env
            .api
            .post(
                "/email/update_preferences_by_token",
                &UpdateTokenEmailPreferencesReq {
                    token: links.token.clone(),
                    items: inputs_of(&[
                        ("comment", true),
                        ("reply", true),
                        ("mention", true),
                        ("like", true),
                        ("follow", true),
                    ]),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(resubscribed.items, EmailPreferences::default().items());

        // Both unsubscribe (5 rows) and resubscribe (5 rows) are preserved in append-only event log
        let web_events = list_preference_events_by_attribution(&env.pool, "digest:2027-01-02", 20)
            .await
            .unwrap();
        assert_eq!(web_events.len(), 10);
        assert_eq!(web_events.iter().filter(|e| !e.enabled && e.via == "web_page").count(), 5);
        assert_eq!(web_events.iter().filter(|e| e.enabled && e.via == "web_page").count(), 5);

        // Unknown category key returns business error `invalid_category`
        let bad_cat = env
            .api
            .post(
                "/email/update_preferences_by_token",
                &UpdateTokenEmailPreferencesReq {
                    token: links.token.clone(),
                    items: inputs_of(&[("typo_key", false)]),
                },
            )
            .await
            .parse_resp::<TokenEmailPreferencesResp>()
            .await
            .unwrap_err();
        assert_eq!(bad_cat.code, "invalid_category");

        // Signed token for a non-existent user returns `invalid_token`
        let ghost_links = build_unsubscribe_links(
            &env.app_state.config,
            UserId(999_999_999),
            "ghost@example.com",
            UnsubscribeScope::ACTIVITY_DIGEST,
            None,
            Utc::now(),
        )
        .unwrap();
        let ghost_err = env
            .api
            .get(&format!(
                "/email/preferences_by_token?token={}",
                urlencoding::encode(&ghost_links.token)
            ))
            .await
            .parse_resp::<TokenEmailPreferencesResp>()
            .await
            .unwrap_err();
        assert_eq!(ghost_err.code, "invalid_token");

        // Invalid token returns business error `invalid_token`
        let bad_err = env
            .api
            .get("/email/preferences_by_token?token=invalid")
            .await
            .parse_resp::<TokenEmailPreferencesResp>()
            .await
            .unwrap_err();
        assert_eq!(bad_err.code, "invalid_token");
    })
    .await
}

#[tokio::test]
async fn test_unsubscribe_token_invalidated_after_email_change() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        let uid = user.uid;
        let old_links = build_unsubscribe_links(
            &env.app_state.config,
            uid,
            &user.email,
            UnsubscribeScope::ACTIVITY_DIGEST,
            None,
            Utc::now(),
        )
        .unwrap();

        // Simulate user changing their account email address
        let new_email = format!("new-{}@example.com", uid.0);
        sqlx::query("UPDATE users SET email = $1 WHERE id = $2")
            .bind(&new_email)
            .bind(uid.0)
            .execute(&env.pool)
            .await
            .unwrap();

        // 1. Old-mailbox token is rejected by RFC 8058 POST /api/email/unsubscribe (HTTP 400)
        let no_redirect = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let old_post_resp = no_redirect
            .post(format!(
                "{}/api/email/unsubscribe?token={}",
                env.api.base_url(),
                urlencoding::encode(&old_links.token)
            ))
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body("List-Unsubscribe=One-Click")
            .send()
            .await
            .unwrap();
        assert_eq!(old_post_resp.status(), StatusCode::BAD_REQUEST);

        // 2. Old-mailbox token is rejected by GET /api/email/preferences_by_token
        let get_err = env
            .api
            .get(&format!(
                "/email/preferences_by_token?token={}",
                urlencoding::encode(&old_links.token)
            ))
            .await
            .parse_resp::<TokenEmailPreferencesResp>()
            .await
            .unwrap_err();
        assert_eq!(get_err.code, "invalid_token");

        // 3. Old-mailbox token is rejected by POST /api/email/update_preferences_by_token
        let update_err = env
            .api
            .post(
                "/email/update_preferences_by_token",
                &UpdateTokenEmailPreferencesReq {
                    token: old_links.token.clone(),
                    items: inputs_of(&[("comment", false)]),
                },
            )
            .await
            .parse_resp::<TokenEmailPreferencesResp>()
            .await
            .unwrap_err();
        assert_eq!(update_err.code, "invalid_token");

        // Preferences remain untouched
        assert_eq!(
            hachimi_world_server::service::email_preferences::get_preferences(&env.pool, uid)
                .await
                .unwrap(),
            EmailPreferences::default()
        );

        // 4. Fresh token minted for the new email succeeds
        let new_links = build_unsubscribe_links(
            &env.app_state.config,
            uid,
            &new_email,
            UnsubscribeScope::ACTIVITY_DIGEST,
            None,
            Utc::now(),
        )
        .unwrap();
        let view: TokenEmailPreferencesResp = env
            .api
            .get(&format!(
                "/email/preferences_by_token?token={}",
                urlencoding::encode(&new_links.token)
            ))
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(view.scope, "activity_digest");
        assert_eq!(view.items, EmailPreferences::default().items());
    })
    .await
}
