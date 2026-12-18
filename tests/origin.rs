mod common;

use crate::common::auth::{with_new_random_test_user, with_test_contributor_user};
use crate::common::publish::{publish_template, unique_jmid};
use crate::common::res_utils::generate_test_image;
use crate::common::{assert_is_err, assert_is_ok, with_test_environment, with_test_environment_with, CommonParse, TestOptions};
use axum::extract::{Path as AxumPath, Query};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use hachimi_world_server::db::origin::{OriginArtistId, OriginWorkId, STATUS_UNVERIFIED, STATUS_VERIFIED};
use hachimi_world_server::db::song::{ISongDao, SongDao, SongId};
use hachimi_world_server::db::CrudDao;
use hachimi_world_server::mig::origin_backfill::{apply_backfill, plan_backfill, BackfillSkipReason};
use hachimi_world_server::service::origin::config::OriginCfg;
use hachimi_world_server::service::origin::external::OriginExternalEndpoints;
use hachimi_world_server::service::origin::{
    ExternalArtistPreview, ExternalWorkPreview, ExternalWorkPreviewResult, FreeTextResolution, NameInput,
    OriginArtistDetail, OriginWorkDetail, WorkImportResult,
};
use hachimi_world_server::service::song::{CreationTypeInfo, PublicSongDetail};
use hachimi_world_server::web::routes::origin::{
    ArtistCreateReq, ArtistCursorListResp, ArtistIdReq, ArtistLinkExternalReq, ArtistMergeReq, ArtistSearchResp, ArtistUpdateReq,
    ByArtistCursorReq, ByWorkCursorReq, ContributorListReq, ExternalArtistSearchResp, ExternalPreviewReq, ExternalProvidersResp, ExternalSearchReq,
    ExternalSearchResp, SearchReq, SongCursorListResp, WorkCreateReq, WorkCursorListResp, WorkIdReq,
    WorkImportReq, WorkLinkExternalReq, WorkMergeReq, WorkSearchResp, WorkUpdateReq,
};
use hachimi_world_server::web::routes::publish::review::{
    ApproveReviewReq, DetailReq as ReviewDetailReq, DetailResp as ReviewDetailResp,
};
use hachimi_world_server::web::routes::publish::{CreationInfo, ModifyReq, ModifyResp, PublishResp};
use hachimi_world_server::web::routes::song::{DetailReq as SongDetailReq, SearchReq as SongSearchReq, SearchResp as SongSearchResp};
use image::ImageFormat;
use serde_json::json;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

trait Imported {
    fn imported(self) -> OriginWorkDetail;
}

impl Imported for WorkImportResult {
    fn imported(self) -> OriginWorkDetail {
        match self {
            WorkImportResult::Imported { work } => work,
            WorkImportResult::ChooseWorks { choices } => panic!("expected an imported work, got choices {choices:?}"),
        }
    }
}

async fn spawn_mock_external_server() -> (String, tokio::task::JoinHandle<()>) {
    let png_bytes = generate_test_image(300, 300, ImageFormat::Png);

    let app = Router::new()
        // MusicBrainz mock endpoints
        .route(
            "/mb/recording",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                // Browse by work (`?work=<mbid>&inc=url-rels`): recordings with their URL relations
                if let Some(work) = q.get("work") {
                    return Json(match work.as_str() {
                        "work-reclinks" => json!({
                            "recordings": [
                                {
                                    "id": "rec-rl-orig",
                                    "title": "RecLinks Song",
                                    "relations": [
                                        { "target-type": "url", "url": { "resource": "https://vocadb.net/S/4001" } },
                                        { "target-type": "url", "url": { "resource": "https://www.nicovideo.jp/watch/sm4001" } }
                                    ]
                                },
                                {
                                    "id": "rec-rl-cover",
                                    "title": "RecLinks Song (Cover)",
                                    "relations": [
                                        { "target-type": "url", "url": { "resource": "https://vocadb.net/S/4002" } }
                                    ]
                                }
                            ]
                        }),
                        _ => json!({ "recordings": [] }),
                    });
                }
                // Search: the free text goes in the website's dismax mode, and the same song
                // comes back once per release so the server has to fold them.
                let query = q.get("query").cloned().unwrap_or_default();
                if q.get("dismax").map(String::as_str) != Some("true") || query != "千本桜" {
                    return Json(json!({ "recordings": [] }));
                }
                let credit = json!([{
                    "name": "黒うさP",
                    "artist": { "id": "art-mb-1", "name": "黒うさP" }
                }]);
                Json(json!({
                    "recordings": [
                        {
                            "id": "rec-mb-1-live",
                            "title": "千本桜",
                            "disambiguation": "live",
                            "first-release-date": "2010-01-01",
                            "artist-credit": credit
                        },
                        {
                            "id": "rec-mb-1",
                            "title": "千本桜",
                            "first-release-date": "2011-09-17",
                            "isrcs": ["JPVI01100001"],
                            "artist-credit": credit,
                            "relations": [{
                                "target-type": "work",
                                "type": "performance",
                                "work": { "id": "work-mb-1", "title": "千本桜" }
                            }]
                        },
                        {
                            "id": "rec-mb-1-album",
                            "title": "千本桜",
                            "first-release-date": "2012-03-01",
                            "artist-credit": credit
                        },
                        {
                            "id": "rec-mb-1-remix",
                            "title": "千本桜 (Remix)",
                            "first-release-date": "2013-01-01",
                            "artist-credit": credit
                        }
                    ]
                }))
            }),
        )
        .route(
            "/mb/recording/{id}",
            get(|AxumPath(id): AxumPath<String>| async move {
                match id.as_str() {
                    "rec-mb-1" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "rec-mb-1",
                            "title": "千本桜",
                            "first-release-date": "2011-09-17",
                            "isrcs": ["JPVI01100001"],
                            "artist-credit": [{
                                "name": "黒うさP",
                                "artist": { "id": "art-mb-1", "name": "黒うさP" }
                            }],
                            "relations": [{
                                "target-type": "work",
                                "type": "performance",
                                "work": { "id": "work-mb-1", "title": "千本桜" }
                            }]
                        })),
                    ),
                    // #1 merge external ID preservation
                    "rec-merge-a" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "rec-merge-a",
                            "title": "Merge Source Work",
                            "artist-credit": [{ "name": "Merge Src Art", "artist": { "id": "art-merge-a", "name": "Merge Src Art" } }],
                            "relations": [{ "target-type": "work", "type": "performance", "work": { "id": "work-merge-a", "title": "Merge Source Work" } }]
                        })),
                    ),
                    "rec-merge-b" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "rec-merge-b",
                            "title": "Merge Target Work",
                            "artist-credit": [{ "name": "Merge Dst Art", "artist": { "id": "art-merge-b", "name": "Merge Dst Art" } }],
                            "relations": [{ "target-type": "work", "type": "performance", "work": { "id": "work-merge-b", "title": "Merge Target Work" } }]
                        })),
                    ),
                    // #4 concurrent recordings pointing to same MB work + conflict cases
                    "rec-shared-1" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "rec-shared-1",
                            "title": "Shared Work Ver 1",
                            "artist-credit": [{ "name": "Shared Composer", "artist": { "id": "art-shared", "name": "Shared Composer" } }],
                            "relations": [{ "target-type": "work", "type": "performance", "work": { "id": "work-mb-shared", "title": "Shared Canonical Work" } }]
                        })),
                    ),
                    "rec-shared-2" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "rec-shared-2",
                            "title": "Shared Work Ver 2",
                            "artist-credit": [{ "name": "Shared Composer", "artist": { "id": "art-shared", "name": "Shared Composer" } }],
                            "relations": [{ "target-type": "work", "type": "performance", "work": { "id": "work-mb-shared", "title": "Shared Canonical Work" } }]
                        })),
                    ),
                    "rec-conflict-1" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "rec-conflict-1",
                            "title": "Conflict One",
                            "relations": [{ "target-type": "url", "url": { "resource": "https://www.nicovideo.jp/watch/sm999" } }]
                        })),
                    ),
                    "rec-conflict-2" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "rec-conflict-2",
                            "title": "Conflict Two",
                            "relations": [{ "target-type": "url", "url": { "resource": "https://www.bilibili.com/video/BV1999999999" } }]
                        })),
                    ),
                    "rec-conflict-both" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "rec-conflict-both",
                            "title": "Conflict Bridge",
                            "relations": [
                                { "target-type": "url", "url": { "resource": "https://www.nicovideo.jp/watch/sm999" } },
                                { "target-type": "url", "url": { "resource": "https://www.bilibili.com/video/BV1999999999" } }
                            ]
                        })),
                    ),
                    // #5 cross-provider fixtures (MB <-> VocaDB) and same-title non-match
                    "rec-cross-1" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "rec-cross-1",
                            "title": "Cross Origin One",
                            "relations": [{ "target-type": "work", "type": "performance", "work": { "id": "11111111-1111-1111-1111-111111111111", "title": "Cross Origin One" } }]
                        })),
                    ),
                    "rec-cross-2" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "rec-cross-2",
                            "title": "Cross Origin Two",
                            "relations": [{ "target-type": "work", "type": "performance", "work": { "id": "22222222-2222-2222-2222-222222222222", "title": "Cross Origin Two" } }]
                        })),
                    ),
                    "rec-collision-mb" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "rec-collision-mb",
                            "title": "Collision Title",
                            "relations": [{ "target-type": "work", "type": "performance", "work": { "id": "work-collision-mb", "title": "Collision Title" } }]
                        })),
                    ),
                    "rec-broken-work" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "rec-broken-work",
                            "title": "Broken Work Recording",
                            "relations": [{ "target-type": "work", "type": "performance", "work": { "id": "work-broken-500", "title": "Broken Work" } }]
                        })),
                    ),
                    // #6 cover vs original order + medley multi-work
                    "rec-cover-2024" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "rec-cover-2024",
                            "title": "Canon Song (2024 Cover)",
                            "first-release-date": "2024-05-01",
                            "artist-credit": [{ "name": "CoverSinger", "artist": { "id": "art-cover-singer", "name": "CoverSinger" } }],
                            "relations": [{ "target-type": "work", "type": "performance", "attributes": ["cover"], "work": { "id": "work-canon-a", "title": "Canon Song" } }]
                        })),
                    ),
                    "rec-orig-2011" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "rec-orig-2011",
                            "title": "Canon Song (2011 Original)",
                            "first-release-date": "2011-03-09",
                            "artist-credit": [{ "name": "OriginalComposer", "artist": { "id": "art-orig-composer", "name": "OriginalComposer" } }],
                            "relations": [{ "target-type": "work", "type": "performance", "attributes": [], "work": { "id": "work-canon-a", "title": "Canon Song" } }]
                        })),
                    ),
                    "rec-cover-2024-b" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "rec-cover-2024-b",
                            "title": "Canon Song B (2024 Cover)",
                            "first-release-date": "2024-05-01",
                            "artist-credit": [{ "name": "CoverSinger", "artist": { "id": "art-cover-singer", "name": "CoverSinger" } }],
                            "relations": [{ "target-type": "work", "type": "performance", "attributes": ["cover"], "work": { "id": "work-canon-b", "title": "Canon Song B" } }]
                        })),
                    ),
                    "rec-orig-2011-b" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "rec-orig-2011-b",
                            "title": "Canon Song B (2011 Original)",
                            "first-release-date": "2011-03-09",
                            "artist-credit": [{ "name": "OriginalComposer", "artist": { "id": "art-orig-composer", "name": "OriginalComposer" } }],
                            "relations": [{ "target-type": "work", "type": "performance", "attributes": [], "work": { "id": "work-canon-b", "title": "Canon Song B" } }]
                        })),
                    ),
                    "rec-medley" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "rec-medley",
                            "title": "Vocaloid Medley",
                            "relations": [
                                { "target-type": "work", "type": "performance", "work": { "id": "work-medley-1", "title": "Medley Part 1", "relations": [
                                    { "target-type": "artist", "type": "composer", "artist": { "id": "art-medley-composer", "name": "MedleyComposer" } }
                                ] } },
                                { "target-type": "work", "type": "performance", "work": { "id": "work-medley-2", "title": "Medley Part 2" } }
                            ]
                        })),
                    ),
                    _ => (StatusCode::NOT_FOUND, Json(json!({}))),
                }
            }),
        )
        .route(
            "/mb/work/{id}",
            get(|AxumPath(id): AxumPath<String>| async move {
                match id.as_str() {
                    "work-mb-1" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "work-mb-1",
                            "title": "千本桜",
                            "language": "jpn",
                            "iswcs": ["T-999999999-1"],
                            "aliases": [
                                { "name": "千本樱", "locale": "zh_CN", "primary": true },
                                { "name": "Senbonzakura", "locale": "en", "primary": true }
                            ],
                            "relations": []
                        })),
                    ),
                    "11111111-1111-1111-1111-111111111111" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "11111111-1111-1111-1111-111111111111",
                            "title": "Cross Origin One",
                            "relations": [
                                { "target-type": "artist", "type": "composer", "artist": { "id": "aaaaaaaa-1111-1111-1111-aaaaaaaaaaaa", "name": "Cross Artist 1" } },
                                { "target-type": "url", "url": { "resource": "https://vocadb.net/S/3001" } }
                            ]
                        })),
                    ),
                    "22222222-2222-2222-2222-222222222222" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "22222222-2222-2222-2222-222222222222",
                            "title": "Cross Origin Two",
                            "relations": [
                                { "target-type": "artist", "type": "composer", "artist": { "id": "bbbbbbbb-2222-2222-2222-bbbbbbbbbbbb", "name": "Cross Artist 2" } },
                                { "target-type": "url", "url": { "resource": "https://vocadb.net/S/3002" } }
                            ]
                        })),
                    ),
                    "work-canon-a" | "work-canon-b" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": id,
                            "title": "Canon Song",
                            "relations": [
                                { "target-type": "artist", "type": "composer", "artist": { "id": "art-orig-composer", "name": "OriginalComposer" } },
                                { "target-type": "recording", "type": "performance", "attributes": [], "recording": { "id": "rec-orig-2011", "title": "Canon Song (2011 Original)", "first-release-date": "2011-03-09" } },
                                { "target-type": "recording", "type": "performance", "attributes": ["cover"], "recording": { "id": "rec-cover-2024", "title": "Canon Song (2024 Cover)", "first-release-date": "2024-05-01" } }
                            ]
                        })),
                    ),
                    "work-medley-1" | "work-medley-2" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": id.clone(),
                            "title": if id == "work-medley-1" { "Medley Part 1" } else { "Medley Part 2" },
                            "relations": []
                        })),
                    ),
                    "work-reclinks" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "work-reclinks",
                            "title": "RecLinks Song",
                            "relations": [
                                { "target-type": "artist", "type": "composer", "artist": { "id": "art-rl", "name": "RL Composer" } },
                                { "target-type": "recording", "type": "performance", "attributes": [], "recording": { "id": "rec-rl-orig", "title": "RecLinks Song" } },
                                { "target-type": "recording", "type": "performance", "attributes": ["cover"], "recording": { "id": "rec-rl-cover", "title": "RecLinks Song (Cover)" } }
                            ]
                        })),
                    ),
                    "work-broken-500" => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": "upstream 500" })),
                    ),
                    other => (
                        StatusCode::OK,
                        Json(json!({
                            "id": other,
                            "title": match other {
                                "work-merge-a" => "Merge Source Work",
                                "work-merge-b" => "Merge Target Work",
                                "work-mb-shared" => "Shared Canonical Work",
                                "work-collision-mb" => "Collision Title",
                                _ => other,
                            },
                            "relations": []
                        })),
                    ),
                }
            }),
        )
        .route(
            "/mb/artist",
            get(|| async {
                Json(json!({
                    "artists": [
                        { "id": "art-mb-1", "name": "黒うさP", "type": "Person", "country": "JP", "disambiguation": "VOCALOID producer" },
                        { "id": "art-mb-namesake", "name": "黒うさ", "type": "Group", "disambiguation": "" }
                    ]
                }))
            }),
        )
        .route(
            "/mb/artist/{id}",
            get(|AxumPath(id): AxumPath<String>| async move {
                match id.as_str() {
                    "art-mb-1" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "art-mb-1",
                            "name": "黒うさP",
                            "aliases": [
                                { "name": "黑兔P", "locale": "zh_Hans", "primary": true },
                                { "name": "Kurousa-P", "locale": "en", "primary": true }
                            ],
                            "relations": [{
                                "target-type": "url",
                                "type": "wikidata",
                                "url": { "resource": "https://www.wikidata.org/wiki/Q42001" }
                            }]
                        })),
                    ),
                    "work-broken-500" => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": "upstream 500" })),
                    ),
                    other => (
                        StatusCode::OK,
                        Json(json!({
                            "id": other,
                            "name": other,
                            "aliases": [],
                            "relations": []
                        })),
                    ),
                }
            }),
        )
        // VocaDB mock endpoints
        .route(
            "/vocadb/songs",
            get(|| async {
                Json(json!({
                    "items": [{
                        "id": 1001,
                        "name": "Melt",
                        "defaultName": "メルト",
                        "artistString": "ryo",
                        "publishDate": "2007-12-07T00:00:00Z",
                        "names": [
                            { "language": "Japanese", "value": "メルト" },
                            { "language": "English", "value": "Melt" }
                        ],
                        "artists": [{
                            "categories": "Producer",
                            "isSupport": false,
                            "name": "ryo",
                            "artist": { "id": 2001, "name": "ryo" }
                        }],
                        "pvs": [{
                            "service": "NicoNicoDouga",
                            "pvId": "sm1715919",
                            "pvType": "Original",
                            "url": "https://www.nicovideo.jp/watch/sm1715919",
                            "disabled": false
                        }]
                    }]
                }))
            }),
        )
        .route(
            "/vocadb/songs/{id}",
            get(|AxumPath(id): AxumPath<i64>| async move {
                match id {
                    1001 => (
                        StatusCode::OK,
                        Json(json!({
                            "id": 1001,
                            "name": "Melt",
                            "defaultName": "メルト",
                            "publishDate": "2007-12-07T00:00:00Z",
                            "names": [
                                { "language": "Japanese", "value": "メルト" },
                                { "language": "English", "value": "Melt" }
                            ],
                            "artists": [{
                                "categories": "Producer",
                                "isSupport": false,
                                "name": "ryo",
                                "artist": { "id": 2001, "name": "ryo" }
                            }],
                            "pvs": [
                                {
                                    "service": "NicoNicoDouga",
                                    "pvId": "sm1715919",
                                    "pvType": "Original",
                                    "url": "https://www.nicovideo.jp/watch/sm1715919",
                                    "disabled": false
                                },
                                {
                                    "service": "Bilibili",
                                    "pvId": "BV1xx411c7mD",
                                    "pvType": "Reprint",
                                    "url": "https://www.bilibili.com/video/BV1xx411c7mD",
                                    "disabled": false
                                }
                            ]
                        })),
                    ),
                    // Second VocaDB entry sharing the exact same BV ID -> should deduplicate on import
                    1002 => (
                        StatusCode::OK,
                        Json(json!({
                            "id": 1002,
                            "name": "Melt Duplicate",
                            "defaultName": "メルト (Alt)",
                            "publishDate": "2007-12-07T00:00:00Z",
                            "names": [{ "language": "English", "value": "Melt Duplicate" }],
                            "artists": [{
                                "categories": "Producer",
                                "isSupport": false,
                                "name": "ryo",
                                "artist": { "id": 2001, "name": "ryo" }
                            }],
                            "pvs": [{
                                "service": "Bilibili",
                                "pvId": "BV1xx411c7mD",
                                "pvType": "Original",
                                "url": "https://www.bilibili.com/video/BV1xx411c7mD",
                                "disabled": false
                            }]
                        })),
                    ),
                    // #5 cross-linked with MusicBrainz work-cross-1
                    3001 => (
                        StatusCode::OK,
                        Json(json!({
                            "id": 3001,
                            "name": "Cross Origin One (VDB)",
                            "artists": [{ "categories": "Producer", "isSupport": false, "name": "Cross Artist 1", "artist": { "id": 2002, "name": "Cross Artist 1" } }],
                            "pvs": [],
                            "webLinks": [{ "url": "https://musicbrainz.org/work/11111111-1111-1111-1111-111111111111" }]
                        })),
                    ),
                    // #5 cross-linked with MusicBrainz work-cross-2 (imported VocaDB first -> MB second)
                    3002 => (
                        StatusCode::OK,
                        Json(json!({
                            "id": 3002,
                            "name": "Cross Origin Two (VDB)",
                            "artists": [{ "categories": "Producer", "isSupport": false, "name": "Cross Artist 2", "artist": { "id": 2003, "name": "Cross Artist 2" } }],
                            "pvs": [],
                            "webLinks": [{ "url": "https://musicbrainz.org/work/22222222-2222-2222-2222-222222222222" }]
                        })),
                    ),
                    // Previewed: an original with a vocalist and a supporting mixer, and a cover of it.
                    5001 => (
                        StatusCode::OK,
                        Json(json!({
                            "id": 5001,
                            "name": "Preview Song",
                            "defaultName": "プレビューソング",
                            "songType": "Original",
                            "publishDate": "2018-03-09T00:00:00Z",
                            "lengthSeconds": 215,
                            "names": [{ "language": "Japanese", "value": "プレビューソング" }, { "language": "English", "value": "Preview Song" }],
                            "artists": [
                                { "categories": "Producer", "roles": "Default", "isSupport": false, "name": "ryo", "artist": { "id": 2001, "name": "ryo" } },
                                { "categories": "Vocalist", "roles": "Default", "isSupport": false, "name": "初音ミク", "artist": { "id": 2501, "name": "初音ミク" } },
                                { "categories": "Other", "roles": "Mixer", "isSupport": true, "name": "Some Mixer" }
                            ],
                            "pvs": [{ "service": "Youtube", "pvId": "abc", "pvType": "Original", "url": "https://www.youtube.com/watch?v=abc", "disabled": false }],
                            "webLinks": [{ "url": "https://example.com/preview-song", "description": "Lyrics" }]
                        })),
                    ),
                    5002 => (
                        StatusCode::OK,
                        Json(json!({
                            "id": 5002,
                            "name": "Preview Song (Cover)",
                            "songType": "Cover",
                            "originalVersionId": 5001,
                            "artists": [
                                { "categories": "Producer", "roles": "Default", "isSupport": false, "name": "ryo", "artist": { "id": 2001, "name": "ryo" } },
                                { "categories": "Vocalist", "roles": "Default", "isSupport": false, "name": "Cover Singer", "artist": { "id": 2502, "name": "Cover Singer" } }
                            ],
                            "pvs": [],
                            "webLinks": []
                        })),
                    ),
                    // Original VocaDB entry linked only from the MusicBrainz recording (not the work);
                    // its artist has no external-ID link to the MusicBrainz composer.
                    4001 => (
                        StatusCode::OK,
                        Json(json!({
                            "id": 4001,
                            "name": "RecLinks Song",
                            "songType": "Original",
                            "artists": [{ "categories": "Producer", "isSupport": false, "name": "RL Composer", "artist": { "id": 2101, "name": "RL Composer" } }],
                            "pvs": [],
                            "webLinks": []
                        })),
                    ),
                    // A cover's own VocaDB entry, linked from a cover recording: must stay a separate work
                    4002 => (
                        StatusCode::OK,
                        Json(json!({
                            "id": 4002,
                            "name": "RecLinks Song (Cover)",
                            "songType": "Cover",
                            "artists": [],
                            "pvs": [],
                            "webLinks": []
                        })),
                    ),
                    // Target of /origin/work/link_external
                    4101 => (
                        StatusCode::OK,
                        Json(json!({
                            "id": 4101,
                            "name": "Link Target Song",
                            "songType": "Original",
                            "names": [{ "language": "English", "value": "Link Target Song (EN)" }],
                            "artists": [{ "categories": "Producer", "isSupport": false, "name": "Link Artist", "artist": { "id": 2201, "name": "Link Artist" } }],
                            "pvs": [],
                            "webLinks": []
                        })),
                    ),
                    // Targets of the authoritative link on unverified works
                    4102 => (
                        StatusCode::OK,
                        Json(json!({
                            "id": 4102,
                            "name": "Adopt Song",
                            "songType": "Original",
                            "artists": [
                                { "categories": "Producer", "isSupport": false, "name": "Adopt Artist", "artist": { "id": 2202, "name": "Adopt Artist" } },
                                { "categories": "Producer", "isSupport": false, "name": "Adopt Guest", "artist": { "id": 2203, "name": "Adopt Guest" } }
                            ],
                            "pvs": [],
                            "webLinks": []
                        })),
                    ),
                    4103 => (
                        StatusCode::OK,
                        Json(json!({
                            "id": 4103,
                            "name": "Case Song",
                            "songType": "Original",
                            "artists": [{ "categories": "Producer", "isSupport": false, "name": "Case Artist", "artist": { "id": 2204, "name": "Case Artist" } }],
                            "pvs": [],
                            "webLinks": []
                        })),
                    ),
                    4104 => (
                        StatusCode::OK,
                        Json(json!({
                            "id": 4104,
                            "name": "Kept Song",
                            "songType": "Original",
                            "artists": [{ "categories": "Producer", "isSupport": false, "name": "Other Artist", "artist": { "id": 2205, "name": "Other Artist" } }],
                            "pvs": [],
                            "webLinks": []
                        })),
                    ),
                    // #5 same-title without shared external ID -> must NOT merge with rec-collision-mb
                    3003 => (
                        StatusCode::OK,
                        Json(json!({
                            "id": 3003,
                            "name": "Collision Title",
                            "artists": [],
                            "pvs": [],
                            "webLinks": []
                        })),
                    ),
                    // An upstream outage
                    9503 => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({}))),
                    _ => (StatusCode::NOT_FOUND, Json(json!({}))),
                }
            }),
        )
        .route(
            "/vocadb/artists",
            get(|| async {
                Json(json!({
                    "items": [{ "id": 2001, "name": "ryo", "defaultName": "ryo", "artistType": "Producer", "additionalNames": "supercell" }]
                }))
            }),
        )
        .route(
            "/vocadb/artists/{id}",
            get(|AxumPath(id): AxumPath<i64>| async move {
                match id {
                    2001 => (
                        StatusCode::OK,
                        Json(json!({
                            "id": 2001,
                            "name": "ryo",
                            "defaultName": "ryo",
                            "artistType": "Producer",
                            "mainPicture": { "urlThumb": "https://static.vocadb.net/img/artist/mainThumb/2001.jpg" },
                            "names": [{ "language": "Romaji", "value": "ryo" }],
                            "webLinks": [{
                                "url": "https://www.wikidata.org/wiki/Q42002",
                                "description": "Wikidata"
                            }]
                        })),
                    ),
                    2002 => (
                        StatusCode::OK,
                        Json(json!({
                            "id": 2002,
                            "name": "Cross Artist 1",
                            "names": [],
                            "webLinks": [{ "url": "https://musicbrainz.org/artist/aaaaaaaa-1111-1111-1111-aaaaaaaaaaaa" }]
                        })),
                    ),
                    2003 => (
                        StatusCode::OK,
                        Json(json!({
                            "id": 2003,
                            "name": "Cross Artist 2",
                            "names": [],
                            "webLinks": [{ "url": "https://musicbrainz.org/artist/bbbbbbbb-2222-2222-2222-bbbbbbbbbbbb" }]
                        })),
                    ),
                    _ => (StatusCode::NOT_FOUND, Json(json!({}))),
                }
            }),
        )
        // Wikidata mock endpoint
        .route(
            "/wikidata/w/api.php",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                let ids = params.get("ids").map(String::as_str).unwrap_or("");
                match ids {
                    "Q42001" => Json(json!({
                        "entities": {
                            "Q42001": {
                                "labels": {
                                    "zh-cn": { "value": "黑兔P" },
                                    "ja": { "value": "黒うさP" }
                                },
                                "claims": {
                                    "P18": [{
                                        "mainsnak": {
                                            "datavalue": { "value": "AllowedPortrait.png" }
                                        }
                                    }]
                                }
                            }
                        }
                    })),
                    "Q42002" => Json(json!({
                        "entities": {
                            "Q42002": {
                                "labels": {
                                    "zh-cn": { "value": "ryo (supercell)" }
                                },
                                "claims": {
                                    "P18": [{
                                        "mainsnak": {
                                            "datavalue": { "value": "FairUseCover.png" }
                                        }
                                    }]
                                }
                            }
                        }
                    })),
                    _ => Json(json!({ "entities": {} })),
                }
            }),
        )
        // Wikimedia Commons mock endpoint
        .route(
            "/commons/w/api.php",
            get({
                let listener_placeholder = String::new();
                let _ = listener_placeholder;
                |Query(params): Query<HashMap<String, String>>, req: axum::http::Request<axum::body::Body>| async move {
                    let host = req
                        .headers()
                        .get(header::HOST)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("127.0.0.1");
                    let titles = params.get("titles").map(String::as_str).unwrap_or("");
                    if titles.contains("AllowedPortrait.png") {
                        Json(json!({
                            "query": {
                                "pages": {
                                    "1": {
                                        "imageinfo": [{
                                            "url": format!("http://{host}/images/allowed.png"),
                                            "extmetadata": {
                                                // Commons sends this as a number on every file.
                                                "CommonsMetadataExtension": { "value": 1.2, "source": "extension" },
                                                "LicenseShortName": { "value": "CC BY-SA 4.0" },
                                                "Artist": { "value": "<a href=\"#\">MockPhotographer</a>" },
                                                "Credit": { "value": "Own work" }
                                            }
                                        }]
                                    }
                                }
                            }
                        }))
                    } else {
                        Json(json!({
                            "query": {
                                "pages": {
                                    "2": {
                                        "imageinfo": [{
                                            "url": format!("http://{host}/images/allowed.png"),
                                            "extmetadata": {
                                                "CommonsMetadataExtension": { "value": 1.2, "source": "extension" },
                                                "LicenseShortName": { "value": "Fair use" },
                                                "Artist": { "value": "Studio" }
                                            }
                                        }]
                                    }
                                }
                            }
                        }))
                    }
                }
            }),
        )
        .route(
            "/images/allowed.png",
            get(move || {
                let bytes = png_bytes.clone();
                async move { ([(header::CONTENT_TYPE, "image/png")], bytes).into_response() }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), handle)
}

async fn wait_for_work_search_hit(
    env: &common::TestEnvironment,
    q: &str,
    work_id: OriginWorkId,
) -> WorkSearchResp {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let resp: WorkSearchResp = env
            .api
            .get_query(
                "/origin/work/search",
                &SearchReq {
                    q: q.to_string(),
                    limit: Some(10),
                    offset: Some(0),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        if resp.items.iter().any(|w| w.id == work_id) {
            return resp;
        }
        assert!(
            Instant::now() < deadline,
            "Origin work {} was not searchable for {:?} within timeout",
            work_id,
            q
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

async fn wait_for_artist_search_hit(
    env: &common::TestEnvironment,
    q: &str,
    artist_id: OriginArtistId,
) -> ArtistSearchResp {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let resp: ArtistSearchResp = env
            .api
            .get_query(
                "/origin/artist/search",
                &SearchReq {
                    q: q.to_string(),
                    limit: Some(10),
                    offset: Some(0),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        if resp.items.iter().any(|a| a.id == artist_id) {
            return resp;
        }
        assert!(
            Instant::now() < deadline,
            "Origin artist {} was not searchable for {:?} within timeout",
            artist_id,
            q
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

async fn wait_for_song_search_hit(
    env: &common::TestEnvironment,
    q: &str,
    song_display_id: &str,
) -> SongSearchResp {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let resp: SongSearchResp = env
            .api
            .get_query(
                "/song/search",
                &SongSearchReq {
                    q: q.to_string(),
                    limit: Some(10),
                    offset: Some(0),
                    filter: None,
                    sort_by: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        if resp.hits.iter().any(|h| h.display_id == song_display_id) {
            return resp;
        }
        assert!(
            Instant::now() < deadline,
            "Song {} was not searchable for {:?} within timeout",
            song_display_id,
            q
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

#[tokio::test]
async fn test_manual_create_search_detail_and_publish() {
    with_test_environment(|mut env| async move {
        let uploader = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;
        // Only contributors create entries by hand.
        env.api.set_token(contributor.token.access_token.clone());

        let unique = uuid::Uuid::new_v4().simple().to_string();
        let artist_alias_ja = format!("KurousaAlias{unique}");
        let work_alias_en = format!("SenbonAlias{unique}");

        // A contributor vouches for what they create, so manual entries start verified.
        let artist: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/create",
                &ArtistCreateReq {
                    canonical_name: "黒うさP".to_string(),
                    default_locale: Some("ja".to_string()),
                    names: vec![
                        serde_json::from_value(json!({ "locale": "zh-CN", "name": "黑兔P", "is_primary": true })).unwrap(),
                        serde_json::from_value(json!({ "locale": "ja", "name": artist_alias_ja, "is_primary": false })).unwrap(),
                    ],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(artist.artist.status, STATUS_VERIFIED);
        assert_eq!(artist.artist.display_name, "黑兔P");
        assert_eq!(artist.artist.song_count, 0);

        // Create a work with both artist_ids and inline artist_names
        let work: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: "千本桜".to_string(),
                    default_locale: Some("ja".to_string()),
                    release_year: Some(2011),
                    reference_url: Some("https://www.nicovideo.jp/watch/sm15630734".to_string()),
                    names: vec![
                        serde_json::from_value(json!({ "locale": "zh-CN", "name": "千本樱", "is_primary": true })).unwrap(),
                        serde_json::from_value(json!({ "locale": "en", "name": work_alias_en, "is_primary": true })).unwrap(),
                    ],
                    artist_ids: vec![artist.artist.id],
                    artist_names: vec!["初音未来".to_string()],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(work.work.status, STATUS_VERIFIED);
        assert_eq!(work.work.display_title, "千本樱");
        assert_eq!(work.work.artists.len(), 2);
        assert!(work.work.artists.iter().all(|a| a.status == STATUS_VERIFIED));

        let artist_works: WorkCursorListResp = env
            .api
            .get_query(
                "/origin/artist/list_works",
                &ByArtistCursorReq {
                    id: artist.artist.id,
                    cursor: None,
                    limit: Some(10),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(artist_works.items.len(), 1);
        assert_eq!(artist_works.items[0].id, work.work.id);

        // Publish a derivative song referencing origin_work_id (no manual title/artist needed)
        env.api.set_token(uploader.token.access_token.clone());
        let mut req = publish_template(&env).await;
        req.jmid = Some(unique_jmid());
        req.creation_info = CreationInfo {
            creation_type: 1,
            origin_info: Some(CreationTypeInfo {
                song_display_id: None,
                origin_work_id: Some(work.work.id),
                origin_work: None,
                title: None,
                artist: None,
                url: None,
                origin_type: 0,
            }),
            origin_infos: None,
            derivative_info: None,
        };

        // A derivative source cites a song, never an origin work.
        let mut bad = req.clone();
        bad.creation_info = CreationInfo {
            creation_type: 2,
            origin_info: None,
            origin_infos: None,
            derivative_info: Some(CreationTypeInfo {
                song_display_id: None,
                origin_work_id: Some(work.work.id),
                origin_work: None,
                title: Some("Some derivative".to_string()),
                artist: None,
                url: None,
                origin_type: 1,
            }),
        };
        let err = env.api.post("/publish/publish", &bad).await.parse_resp::<PublishResp>().await.unwrap_err();
        assert_eq!(err.code, "invalid_origin_info");
        // The rejected publish's lock is released asynchronously.
        tokio::time::sleep(Duration::from_millis(300)).await;

        let pub_resp: PublishResp = env
            .api
            .post("/publish/publish", &req)
            .await
            .parse_resp()
            .await
            .unwrap();

        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(
            env.api
                .post(
                    "/publish/review/approve",
                    &ApproveReviewReq {
                        review_id: pub_resp.review_id,
                        comment: None,
                    },
                )
                .await,
        )
        .await;
        env.api.clear_token();

        // Approving increments song_count
        let work_after: OriginWorkDetail = env
            .api
            .get_query("/origin/work/detail", &WorkIdReq { id: work.work.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(work_after.work.status, STATUS_VERIFIED);
        assert_eq!(work_after.work.song_count, 1);

        let artist_after: OriginArtistDetail = env
            .api
            .get_query("/origin/artist/detail", &ArtistIdReq { id: artist.artist.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(artist_after.artist.status, STATUS_VERIFIED);
        assert_eq!(artist_after.artist.song_count, 1);

        // Local search matches non-zh aliases while returning zh-CN display title
        let work_hits = wait_for_work_search_hit(&env, &work_alias_en, work.work.id).await;
        assert_eq!(work_hits.items[0].display_title, "千本樱");
        wait_for_artist_search_hit(&env, &artist_alias_ja, artist.artist.id).await;

        // Public song detail snapshots title/artist and expands origin_work brief
        let song_detail: PublicSongDetail = env
            .api
            .get_query(
                "/song/detail",
                &SongDetailReq {
                    id: pub_resp.song_display_id.clone(),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(song_detail.origin_infos.len(), 1);
        assert_eq!(song_detail.origin_infos[0].origin_work_id, Some(work.work.id));
        assert_eq!(song_detail.origin_infos[0].title.as_deref(), Some("千本樱"));
        assert!(song_detail.origin_infos[0].origin_work.is_some());

        // Cross-language origin alias search finds the derivative song!
        wait_for_song_search_hit(&env, &work_alias_en, &pub_resp.song_display_id).await;
        wait_for_song_search_hit(&env, &artist_alias_ja, &pub_resp.song_display_id).await;

        // Work and artist song lists both return the song
        let work_songs: SongCursorListResp = env
            .api
            .get_query(
                "/origin/work/list_songs",
                &ByWorkCursorReq {
                    id: work.work.id,
                    cursor: None,
                    limit: Some(10),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(work_songs.items.len(), 1);
        assert_eq!(work_songs.items[0].display_id, pub_resp.song_display_id);

        let artist_songs: SongCursorListResp = env
            .api
            .get_query(
                "/origin/artist/list_songs",
                &ByArtistCursorReq {
                    id: artist.artist.id,
                    cursor: None,
                    limit: Some(10),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(artist_songs.items.len(), 1);

        // Hiding song decrements song_count to 0; unhiding restores it to 1
        let mut tx = env.pool.begin().await.unwrap();
        let hidden_song = hachimi_world_server::service::song::set_hidden(&mut tx, song_detail.id, true)
            .await
            .unwrap()
            .unwrap();
        tx.commit().await.unwrap();
        let _ = hidden_song;

        let work_hidden: OriginWorkDetail = env
            .api
            .get_query("/origin/work/detail", &WorkIdReq { id: work.work.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(work_hidden.work.song_count, 0);

        let mut tx = env.pool.begin().await.unwrap();
        hachimi_world_server::service::song::set_hidden(&mut tx, song_detail.id, false)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let work_unhidden: OriginWorkDetail = env
            .api
            .get_query("/origin/work/detail", &WorkIdReq { id: work.work.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(work_unhidden.work.song_count, 1);
    })
    .await;
}

#[tokio::test]
async fn test_multi_origin_publish_and_legacy_free_text() {
    with_test_environment(|mut env| async move {
        let uploader = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;
        env.api.set_token(contributor.token.access_token.clone());

        let work_a: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: "Origin A".to_string(),
                    default_locale: Some("en".to_string()),
                    release_year: Some(2015),
                    reference_url: None,
                    names: vec![],
                    artist_ids: vec![],
                    artist_names: vec!["Artist A".to_string()],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        let work_b: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: "Origin B".to_string(),
                    default_locale: Some("en".to_string()),
                    release_year: Some(2018),
                    reference_url: None,
                    names: vec![],
                    artist_ids: vec![],
                    artist_names: vec!["Artist B".to_string()],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        env.api.set_token(uploader.token.access_token.clone());
        // Publish mashup referencing two origin works via `origin_infos`
        let mut mashup_req = publish_template(&env).await;
        mashup_req.jmid = Some(unique_jmid());
        mashup_req.creation_info = CreationInfo {
            creation_type: 1,
            origin_info: None,
            origin_infos: Some(vec![
                CreationTypeInfo {
                    song_display_id: None,
                    origin_work_id: Some(work_a.work.id),
                    origin_work: None,
                    title: None,
                    artist: None,
                    url: None,
                    origin_type: 0,
                },
                CreationTypeInfo {
                    song_display_id: None,
                    origin_work_id: Some(work_b.work.id),
                    origin_work: None,
                    title: None,
                    artist: None,
                    url: None,
                    origin_type: 0,
                },
            ]),
            derivative_info: None,
        };
        let mashup_pub: PublishResp = env
            .api
            .post("/publish/publish", &mashup_req)
            .await
            .parse_resp()
            .await
            .unwrap();

        // Approve first mashup submission before same uploader submits a second song
        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(
            env.api
                .post(
                    "/publish/review/approve",
                    &ApproveReviewReq {
                        review_id: mashup_pub.review_id,
                        comment: None,
                    },
                )
                .await,
        )
        .await;

        // Publish legacy free-text single origin_info (backward compatibility) as second uploader
        let uploader_2 = with_new_random_test_user(&mut env).await;
        env.api.set_token(uploader_2.token.access_token.clone());
        let mut legacy_req = publish_template(&env).await;
        legacy_req.jmid = Some(unique_jmid());
        legacy_req.creation_info = CreationInfo {
            creation_type: 1,
            origin_info: Some(CreationTypeInfo {
                song_display_id: None,
                origin_work_id: None,
                origin_work: None,
                title: Some("Legacy Free Song".to_string()),
                artist: Some("Legacy Singer".to_string()),
                url: None,
                origin_type: 0,
            }),
            origin_infos: None,
            derivative_info: None,
        };
        let legacy_pub: PublishResp = env
            .api
            .post("/publish/publish", &legacy_req)
            .await
            .parse_resp()
            .await
            .unwrap();

        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(
            env.api
                .post(
                    "/publish/review/approve",
                    &ApproveReviewReq {
                        review_id: legacy_pub.review_id,
                        comment: None,
                    },
                )
                .await,
        )
        .await;
        env.api.clear_token();

        let mashup_detail: PublicSongDetail = env
            .api
            .get_query("/song/detail", &SongDetailReq { id: mashup_pub.song_display_id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(mashup_detail.origin_infos.len(), 2);

        let a_after: OriginWorkDetail = env
            .api
            .get_query("/origin/work/detail", &WorkIdReq { id: work_a.work.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        let b_after: OriginWorkDetail = env
            .api
            .get_query("/origin/work/detail", &WorkIdReq { id: work_b.work.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(a_after.work.song_count, 1);
        assert_eq!(b_after.work.song_count, 1);

        let legacy_detail: PublicSongDetail = env
            .api
            .get_query("/song/detail", &SongDetailReq { id: legacy_pub.song_display_id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(legacy_detail.origin_infos.len(), 1);
        assert!(legacy_detail.origin_infos[0].origin_work_id.is_some());
        assert_eq!(
            legacy_detail.origin_infos[0].origin_work.as_ref().unwrap().status,
            STATUS_UNVERIFIED
        );
        assert_eq!(legacy_detail.origin_infos[0].title.as_deref(), Some("Legacy Free Song"));
    })
    .await;
}

fn mock_test_options(mock_base: &str) -> TestOptions {
    TestOptions {
        content_check: false,
        origin_override: Some((
            OriginCfg {
                user_agent: "HachimiWorldTest/1.0".to_string(),
                musicbrainz_enabled: true,
                vocadb_enabled: true,
                wikidata_avatar_enabled: true,
                musicbrainz_min_interval_ms: 0,
                vocadb_min_interval_ms: 0,
            },
            OriginExternalEndpoints {
                musicbrainz_base_url: format!("{mock_base}/mb"),
                vocadb_base_url: format!("{mock_base}/vocadb"),
                wikidata_base_url: format!("{mock_base}/wikidata/w/api.php"),
                commons_base_url: format!("{mock_base}/commons/w/api.php"),
            },
        )),
        vrc_cfg: None,
    }
}

#[tokio::test]
async fn test_external_import_dedup_and_wikidata_avatar_enrichment() {
    let (mock_base, _mock_handle) = spawn_mock_external_server().await;
    let options = mock_test_options(&mock_base);

    with_test_environment_with(options, |mut env| async move {
        let _user = with_new_random_test_user(&mut env).await;

        let providers: ExternalProvidersResp = env
            .api
            .get("/origin/external/providers")
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(providers.providers.contains(&"musicbrainz".to_string()));
        assert!(providers.providers.contains(&"vocadb".to_string()));

        // Search MusicBrainz before import -> local_work_id is None
        let mb_search_1: ExternalSearchResp = env
            .api
            .get_query(
                "/origin/external/search",
                &ExternalSearchReq {
                    provider: "musicbrainz".to_string(),
                    q: "千本桜".to_string(),
                    limit: Some(5),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        // The live and album recordings fold into the earliest plain one; the remix stays apart.
        assert_eq!(mb_search_1.items.len(), 2);
        assert_eq!(mb_search_1.items[0].external_id, "rec-mb-1");
        assert_eq!(mb_search_1.items[0].disambiguation, None);
        assert_eq!(mb_search_1.items[0].local_work_id, None);
        assert_eq!(mb_search_1.items[1].title, "千本桜 (Remix)");

        // Import MusicBrainz recording -> verified work + Chinese alias preferred
        let mb_work: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-mb-1".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        assert_eq!(mb_work.work.status, STATUS_VERIFIED);
        assert_eq!(mb_work.work.display_title, "千本樱");
        assert_eq!(mb_work.work.release_year, Some(2011));
        assert_eq!(mb_work.work.artists.len(), 1);
        assert_eq!(mb_work.work.artists[0].display_name, "黑兔P");

        // Search again -> local_work_id is populated; repeat import is idempotent
        let mb_search_2: ExternalSearchResp = env
            .api
            .get_query(
                "/origin/external/search",
                &ExternalSearchReq {
                    provider: "musicbrainz".to_string(),
                    q: "千本桜".to_string(),
                    limit: Some(5),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(mb_search_2.items[0].local_work_id, Some(mb_work.work.id));

        let mb_work_repeat: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-mb-1".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        assert_eq!(mb_work_repeat.work.id, mb_work.work.id);

        // Wait for async Wikidata + Commons CC-BY-SA P18 avatar enrichment to finish
        let mb_artist_id = mb_work.work.artists[0].id;
        let deadline = Instant::now() + Duration::from_secs(10);
        let enriched_artist = loop {
            let detail: OriginArtistDetail = env
                .api
                .get_query("/origin/artist/detail", &ArtistIdReq { id: mb_artist_id })
                .await
                .parse_resp()
                .await
                .unwrap();
            if detail.artist.avatar_url.is_some() {
                break detail;
            }
            assert!(Instant::now() < deadline, "Timed out waiting for Wikidata CC avatar enrichment");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert!(enriched_artist.artist.avatar_url.unwrap().ends_with(".webp"));
        assert_eq!(enriched_artist.avatar_license.as_deref(), Some("CC BY-SA 4.0"));
        assert!(enriched_artist.avatar_attribution.unwrap().contains("MockPhotographer"));
        // The ja label repeats the canonical name 黒うさP and is not stored; the zh-cn one is.
        assert!(enriched_artist.names.iter().all(|n| n.name != "黒うさP"), "{:?}", enriched_artist.names);
        assert!(enriched_artist.names.iter().any(|n| n.name == "黑兔P" && n.source == "wikidata"));

        // A contributor clears the avatar and the names and takes the artist off the work; importing the
        // same entry again, even once the 24-hour dedup is over, writes none of it back.
        let contributor = with_test_contributor_user(&mut env).await;
        env.api.set_token(contributor.token.access_token.clone());
        let _: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/update",
                &ArtistUpdateReq {
                    id: mb_artist_id,
                    canonical_name: enriched_artist.artist.canonical_name.clone(),
                    default_locale: enriched_artist.default_locale.clone(),
                    names: Some(vec![]),
                    clear_avatar: true,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let _: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/update",
                &WorkUpdateReq {
                    id: mb_work.work.id,
                    canonical_title: mb_work.work.canonical_title.clone(),
                    default_locale: mb_work.default_locale.clone(),
                    release_year: mb_work.work.release_year,
                    reference_url: mb_work.work.reference_url.clone(),
                    names: Some(vec![]),
                    artist_ids: Some(vec![]),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let _: () = redis::AsyncCommands::del(&mut env.redis, "origin:wikidata:enrich:Q42001").await.unwrap();
        let reimported: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-mb-1".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap()
            .imported();
        assert_eq!(reimported.work.id, mb_work.work.id);
        assert!(reimported.work.artists.is_empty(), "{:?}", reimported.work.artists);
        assert!(reimported.names.is_empty(), "{:?}", reimported.names);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let cleared: OriginArtistDetail = env
            .api
            .get_query("/origin/artist/detail", &ArtistIdReq { id: mb_artist_id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(cleared.artist.avatar_url, None);
        assert!(cleared.names.is_empty(), "{:?}", cleared.names);

        // Search and import from VocaDB (extracts smid + bvid)
        let vocadb_search: ExternalSearchResp = env
            .api
            .get_query(
                "/origin/external/search",
                &ExternalSearchReq {
                    provider: "vocadb".to_string(),
                    q: "Melt".to_string(),
                    limit: Some(5),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(vocadb_search.items.len(), 1);
        assert_eq!(vocadb_search.items[0].external_id, "1001");

        let vocadb_work_1: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "vocadb".to_string(),
                    external_id: "1001".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        assert_eq!(
            vocadb_work_1.work.reference_url.as_deref(),
            Some("https://www.nicovideo.jp/watch/sm1715919")
        );

        // Import another VocaDB song sharing BV1xx411c7mD -> cross-ID dedup returns same OriginWorkId!
        let vocadb_work_2: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "vocadb".to_string(),
                    external_id: "1002".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        assert_eq!(vocadb_work_2.work.id, vocadb_work_1.work.id);

        // Fair Use image for Q42002 (ryo) must NOT be uploaded as avatar
        tokio::time::sleep(Duration::from_millis(500)).await;
        let ryo_detail: OriginArtistDetail = env
            .api
            .get_query(
                "/origin/artist/detail",
                &ArtistIdReq {
                    id: vocadb_work_1.work.artists[0].id,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(ryo_detail.artist.avatar_url, None);
    })
    .await;
}

#[tokio::test]
async fn test_contributor_verify_update_and_merge() {
    with_test_environment(|mut env| async move {
        let regular = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        env.api.set_token(contributor.token.access_token.clone());
        let artist_src: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/create",
                &ArtistCreateReq {
                    canonical_name: "Src Artist".to_string(),
                    default_locale: None,
                    names: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let artist_dst: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/create",
                &ArtistCreateReq {
                    canonical_name: "Dst Artist".to_string(),
                    default_locale: None,
                    names: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        let work_src: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: "Src Work".to_string(),
                    default_locale: None,
                    release_year: None,
                    reference_url: None,
                    names: vec![],
                    artist_ids: vec![artist_src.artist.id],
                    artist_names: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let work_dst: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: "Dst Work".to_string(),
                    default_locale: None,
                    release_year: None,
                    reference_url: None,
                    names: vec![],
                    artist_ids: vec![artist_dst.artist.id],
                    artist_names: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        env.api.set_token(regular.token.access_token.clone());
        // Non-contributor cannot create/verify/merge
        assert_is_err(
            env.api
                .post(
                    "/origin/artist/create",
                    &ArtistCreateReq { canonical_name: "Regular Artist".to_string(), default_locale: None, names: vec![] },
                )
                .await,
        )
        .await;
        assert_is_err(
            env.api
                .post("/origin/work/verify", &WorkIdReq { id: work_src.work.id })
                .await,
        )
        .await;
        assert_is_err(
            env.api
                .post(
                    "/origin/work/merge",
                    &WorkMergeReq {
                        source_id: work_src.work.id,
                        target_id: work_dst.work.id,
                    },
                )
                .await,
        )
        .await;

        // Attach an approved song to work_src
        let mut req = publish_template(&env).await;
        req.jmid = Some(unique_jmid());
        req.creation_info = CreationInfo {
            creation_type: 1,
            origin_info: Some(CreationTypeInfo {
                song_display_id: None,
                origin_work_id: Some(work_src.work.id),
                origin_work: None,
                title: None,
                artist: None,
                url: None,
                origin_type: 0,
            }),
            origin_infos: None,
            derivative_info: None,
        };
        let pub_resp: PublishResp = env
            .api
            .post("/publish/publish", &req)
            .await
            .parse_resp()
            .await
            .unwrap();

        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(
            env.api
                .post(
                    "/publish/review/approve",
                    &ApproveReviewReq {
                        review_id: pub_resp.review_id,
                        comment: None,
                    },
                )
                .await,
        )
        .await;

        // Contributor verifies work_dst and updates artist_dst / work_dst
        let verified_dst: OriginWorkDetail = env
            .api
            .post("/origin/work/verify", &WorkIdReq { id: work_dst.work.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(verified_dst.work.status, STATUS_VERIFIED);

        let verified_artist_dst: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/verify",
                &ArtistIdReq {
                    id: artist_dst.artist.id,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(verified_artist_dst.artist.status, STATUS_VERIFIED);

        let updated_artist: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/update",
                &ArtistUpdateReq {
                    id: artist_dst.artist.id,
                    canonical_name: "Dst Artist Updated".to_string(),
                    default_locale: Some("zh-CN".to_string()),
                    names: Some(vec![]),
                    clear_avatar: false,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(updated_artist.artist.canonical_name, "Dst Artist Updated");

        let updated_work: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/update",
                &WorkUpdateReq {
                    id: work_dst.work.id,
                    canonical_title: "Dst Work Updated".to_string(),
                    default_locale: Some("zh-CN".to_string()),
                    release_year: Some(2020),
                    reference_url: None,
                    names: Some(vec![]),
                    artist_ids: Some(vec![artist_dst.artist.id]),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(updated_work.work.canonical_title, "Dst Work Updated");

        // Merge work_src -> work_dst
        let merged_work: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/merge",
                &WorkMergeReq {
                    source_id: work_src.work.id,
                    target_id: work_dst.work.id,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(merged_work.work.id, work_dst.work.id);
        assert_eq!(merged_work.work.song_count, 1);

        // Requesting merged source work transparently returns canonical target work
        let forwarded_work: OriginWorkDetail = env
            .api
            .get_query("/origin/work/detail", &WorkIdReq { id: work_src.work.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(forwarded_work.work.id, work_dst.work.id);

        // Merge artist_src -> artist_dst
        let merged_artist: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/merge",
                &ArtistMergeReq {
                    source_id: artist_src.artist.id,
                    target_id: artist_dst.artist.id,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(merged_artist.artist.id, artist_dst.artist.id);
        assert_eq!(merged_artist.artist.song_count, 1);

        let forwarded_artist: OriginArtistDetail = env
            .api
            .get_query(
                "/origin/artist/detail",
                &ArtistIdReq {
                    id: artist_src.artist.id,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(forwarded_artist.artist.id, artist_dst.artist.id);

        // Wait briefly for any modify-review/merge test flow sanity check: target work lists the song
        let dst_songs: SongCursorListResp = env
            .api
            .get_query(
                "/origin/work/list_songs",
                &ByWorkCursorReq {
                    id: work_dst.work.id,
                    cursor: None,
                    limit: Some(10),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(dst_songs.items.len(), 1);
        assert_eq!(dst_songs.items[0].display_id, pub_resp.song_display_id);

        // Modify song (as uploader) to drop its origin reference and approve (as contributor) -> song_count drops to 0
        env.api.set_token(regular.token.access_token.clone());
        let modify_resp: ModifyResp = env
            .api
            .post(
                "/publish/modify",
                &ModifyReq {
                    song_id: dst_songs.items[0].id,
                    song_temp_id: None,
                    cover_temp_id: None,
                    title: dst_songs.items[0].title.clone(),
                    subtitle: dst_songs.items[0].subtitle.clone(),
                    description: dst_songs.items[0].description.clone(),
                    lyrics: dst_songs.items[0].lyrics.clone(),
                    tag_ids: vec![],
                    creation_info: CreationInfo {
                        creation_type: 0,
                        origin_info: None,
                        origin_infos: None,
                        derivative_info: None,
                    },
                    production_crew: vec![],
                    external_links: vec![],
                    explicit: false,
                    comment: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(
            env.api
                .post(
                    "/publish/review/approve",
                    &ApproveReviewReq {
                        review_id: modify_resp.review_id,
                        comment: None,
                    },
                )
                .await,
        )
        .await;

        let work_after_modify: OriginWorkDetail = env
            .api
            .get_query("/origin/work/detail", &WorkIdReq { id: work_dst.work.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(work_after_modify.work.song_count, 0);
    })
    .await;
}

#[tokio::test]
async fn test_merge_preserves_external_ids_on_reimport() {
    let (mock_base, _mock_handle) = spawn_mock_external_server().await;
    with_test_environment_with(mock_test_options(&mock_base), |mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        env.api.set_token(contributor.token.access_token.clone());

        let work_a: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-merge-a".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        let work_b: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-merge-b".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        assert_ne!(work_a.work.id, work_b.work.id);

        let art_a = work_a.work.artists[0].id;
        let art_b = work_b.work.artists[0].id;
        assert_ne!(art_a, art_b);

        // Merge work_a -> work_b and art_a -> art_b
        let _: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/merge",
                &WorkMergeReq {
                    source_id: work_a.work.id,
                    target_id: work_b.work.id,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let _: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/merge",
                &ArtistMergeReq {
                    source_id: art_a,
                    target_id: art_b,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        // Re-importing with BOTH source A's recording and target B's recording must return work_b and art_b
        for rec_id in ["rec-merge-a", "rec-merge-b"] {
            let reimported: OriginWorkDetail = env
                .api
                .post(
                    "/origin/work/import",
                    &WorkImportReq {
                        provider: "musicbrainz".to_string(),
                        external_id: rec_id.to_string(),
                    },
                )
                .await
                .parse_resp::<WorkImportResult>()
                .await
                .unwrap().imported();
            assert_eq!(reimported.work.id, work_b.work.id);
            assert!(reimported.work.artists.iter().any(|a| a.id == art_b));
            assert!(reimported.work.artists.iter().all(|a| a.id != art_a));
        }
    })
    .await;
}

#[tokio::test]
async fn test_legacy_modify_preserves_multi_origins_and_new_client_can_replace() {
    with_test_environment(|mut env| async move {
        let uploader = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;
        env.api.set_token(contributor.token.access_token.clone());

        let work_a: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: "Legacy Preserve A".to_string(),
                    default_locale: Some("zh-CN".to_string()),
                    release_year: Some(2014),
                    reference_url: None,
                    names: vec![],
                    artist_ids: vec![],
                    artist_names: vec!["Preserve Artist A".to_string()],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let work_b: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: "Legacy Preserve B".to_string(),
                    default_locale: Some("zh-CN".to_string()),
                    release_year: Some(2016),
                    reference_url: None,
                    names: vec![],
                    artist_ids: vec![],
                    artist_names: vec!["Preserve Artist B".to_string()],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        env.api.set_token(uploader.token.access_token.clone());
        let mut req = publish_template(&env).await;
        req.jmid = Some(unique_jmid());
        req.creation_info = CreationInfo {
            creation_type: 1,
            origin_info: None,
            origin_infos: Some(vec![
                CreationTypeInfo {
                    song_display_id: None,
                    origin_work_id: Some(work_a.work.id),
                    origin_work: None,
                    title: None,
                    artist: None,
                    url: None,
                    origin_type: 0,
                },
                CreationTypeInfo {
                    song_display_id: None,
                    origin_work_id: Some(work_b.work.id),
                    origin_work: None,
                    title: None,
                    artist: None,
                    url: None,
                    origin_type: 0,
                },
            ]),
            derivative_info: None,
        };
        let pub_resp: PublishResp = env.api.post("/publish/publish", &req).await.parse_resp().await.unwrap();
        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(
            env.api
                .post("/publish/review/approve", &ApproveReviewReq { review_id: pub_resp.review_id, comment: None })
                .await,
        )
        .await;

        let song: PublicSongDetail = env
            .api
            .get_query("/song/detail", &SongDetailReq { id: pub_resp.song_display_id.clone() })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(song.origin_infos.len(), 2);

        // Old client edits ONLY lyrics, submits single `origin_info` snapshot without `origin_work_id` and `origin_infos: None`
        env.api.set_token(uploader.token.access_token.clone());
        let first_snapshot = &song.origin_infos[0];
        let legacy_mod: ModifyResp = env
            .api
            .post(
                "/publish/modify",
                &ModifyReq {
                    song_id: song.id,
                    song_temp_id: None,
                    cover_temp_id: None,
                    title: song.title.clone(),
                    subtitle: song.subtitle.clone(),
                    description: song.description.clone(),
                    lyrics: "Updated lyrics from old client".to_string(),
                    tag_ids: vec![],
                    creation_info: CreationInfo {
                        creation_type: 1,
                        origin_info: Some(CreationTypeInfo {
                            song_display_id: first_snapshot.song_display_id.clone(),
                            origin_work_id: None,
                            origin_work: None,
                            title: first_snapshot.title.clone(),
                            artist: first_snapshot.artist.clone(),
                            url: first_snapshot.url.clone(),
                            origin_type: 0,
                        }),
                        origin_infos: None,
                        derivative_info: None,
                    },
                    production_crew: vec![],
                    external_links: vec![],
                    explicit: false,
                    comment: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(
            env.api
                .post("/publish/review/approve", &ApproveReviewReq { review_id: legacy_mod.review_id, comment: None })
                .await,
        )
        .await;

        let song_after_legacy: PublicSongDetail = env
            .api
            .get_query("/song/detail", &SongDetailReq { id: pub_resp.song_display_id.clone() })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(song_after_legacy.lyrics, "Updated lyrics from old client");
        assert_eq!(song_after_legacy.origin_infos.len(), 2);
        assert_eq!(song_after_legacy.origin_infos[0].origin_work_id, Some(work_a.work.id));
        assert_eq!(song_after_legacy.origin_infos[1].origin_work_id, Some(work_b.work.id));

        // New client explicitly passes `origin_infos: Some(vec![work_b])` -> removes work_a
        env.api.set_token(uploader.token.access_token.clone());
        let new_mod: ModifyResp = env
            .api
            .post(
                "/publish/modify",
                &ModifyReq {
                    song_id: song.id,
                    song_temp_id: None,
                    cover_temp_id: None,
                    title: song.title.clone(),
                    subtitle: song.subtitle.clone(),
                    description: song.description.clone(),
                    lyrics: "Explicit replacement".to_string(),
                    tag_ids: vec![],
                    creation_info: CreationInfo {
                        creation_type: 1,
                        origin_info: None,
                        origin_infos: Some(vec![CreationTypeInfo {
                            song_display_id: None,
                            origin_work_id: Some(work_b.work.id),
                            origin_work: None,
                            title: None,
                            artist: None,
                            url: None,
                            origin_type: 0,
                        }]),
                        derivative_info: None,
                    },
                    production_crew: vec![],
                    external_links: vec![],
                    explicit: false,
                    comment: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(
            env.api
                .post("/publish/review/approve", &ApproveReviewReq { review_id: new_mod.review_id, comment: None })
                .await,
        )
        .await;

        let song_after_replace: PublicSongDetail = env
            .api
            .get_query("/song/detail", &SongDetailReq { id: pub_resp.song_display_id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(song_after_replace.origin_infos.len(), 1);
        assert_eq!(song_after_replace.origin_infos[0].origin_work_id, Some(work_b.work.id));
        let a_final: OriginWorkDetail = env
            .api
            .get_query("/origin/work/detail", &WorkIdReq { id: work_a.work.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(a_final.work.song_count, 0);
    })
    .await;
}

#[tokio::test]
async fn test_pending_review_canonicalizes_merged_work_on_approve() {
    with_test_environment(|mut env| async move {
        let user1 = with_new_random_test_user(&mut env).await;
        let user2 = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        env.api.set_token(contributor.token.access_token.clone());
        let work_a: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: "Pending Merge Src".to_string(),
                    default_locale: None,
                    release_year: None,
                    reference_url: None,
                    names: vec![],
                    artist_ids: vec![],
                    artist_names: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let work_b: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: "Pending Merge Dst".to_string(),
                    default_locale: None,
                    release_year: None,
                    reference_url: None,
                    names: vec![],
                    artist_ids: vec![],
                    artist_names: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        env.api.set_token(user1.token.access_token.clone());
        // Song 1 published as original, approved, then queued as ModifyReq referencing work_a
        let mut req1 = publish_template(&env).await;
        req1.jmid = Some(unique_jmid());
        let pub1: PublishResp = env.api.post("/publish/publish", &req1).await.parse_resp().await.unwrap();
        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(
            env.api
                .post("/publish/review/approve", &ApproveReviewReq { review_id: pub1.review_id, comment: None })
                .await,
        )
        .await;
        let song1: PublicSongDetail = env
            .api
            .get_query("/song/detail", &SongDetailReq { id: pub1.song_display_id.clone() })
            .await
            .parse_resp()
            .await
            .unwrap();

        env.api.set_token(user1.token.access_token.clone());
        let mod_pending: ModifyResp = env
            .api
            .post(
                "/publish/modify",
                &ModifyReq {
                    song_id: song1.id,
                    song_temp_id: None,
                    cover_temp_id: None,
                    title: song1.title.clone(),
                    subtitle: song1.subtitle.clone(),
                    description: song1.description.clone(),
                    lyrics: song1.lyrics.clone(),
                    tag_ids: vec![],
                    creation_info: CreationInfo {
                        creation_type: 1,
                        origin_info: None,
                        origin_infos: Some(vec![CreationTypeInfo {
                            song_display_id: None,
                            origin_work_id: Some(work_a.work.id),
                            origin_work: None,
                            title: None,
                            artist: None,
                            url: None,
                            origin_type: 0,
                        }]),
                        derivative_info: None,
                    },
                    production_crew: vec![],
                    external_links: vec![],
                    explicit: false,
                    comment: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        // Song 2 queued as CREATE referencing work_a
        env.api.set_token(user2.token.access_token.clone());
        let mut req2 = publish_template(&env).await;
        req2.jmid = Some(unique_jmid());
        req2.creation_info = CreationInfo {
            creation_type: 1,
            origin_info: None,
            origin_infos: Some(vec![CreationTypeInfo {
                song_display_id: None,
                origin_work_id: Some(work_a.work.id),
                origin_work: None,
                title: None,
                artist: None,
                url: None,
                origin_type: 0,
            }]),
            derivative_info: None,
        };
        let pub2_pending: PublishResp = env.api.post("/publish/publish", &req2).await.parse_resp().await.unwrap();

        // While BOTH reviews are pending, contributor merges work_a -> work_b
        env.api.set_token(contributor.token.access_token.clone());
        let _: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/merge",
                &WorkMergeReq {
                    source_id: work_a.work.id,
                    target_id: work_b.work.id,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        // Now approve both reviews -> must canonicalize origin_work_id to work_b!
        for rid in [mod_pending.review_id, pub2_pending.review_id] {
            assert_is_ok(
                env.api
                    .post("/publish/review/approve", &ApproveReviewReq { review_id: rid, comment: None })
                    .await,
            )
            .await;
        }

        let d1: PublicSongDetail = env
            .api
            .get_query("/song/detail", &SongDetailReq { id: pub1.song_display_id })
            .await
            .parse_resp()
            .await
            .unwrap();
        let d2: PublicSongDetail = env
            .api
            .get_query("/song/detail", &SongDetailReq { id: pub2_pending.song_display_id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(d1.origin_infos[0].origin_work_id, Some(work_b.work.id));
        assert_eq!(d2.origin_infos[0].origin_work_id, Some(work_b.work.id));

        let b_detail: OriginWorkDetail = env
            .api
            .get_query("/origin/work/detail", &WorkIdReq { id: work_b.work.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(b_detail.work.song_count, 2);

        let b_songs: SongCursorListResp = env
            .api
            .get_query("/origin/work/list_songs", &ByWorkCursorReq { id: work_b.work.id, cursor: None, limit: Some(10) })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(b_songs.items.len(), 2);
    })
    .await;
}

#[tokio::test]
async fn test_concurrent_recording_import_dedups_and_detects_conflict() {
    let (mock_base, _mock_handle) = spawn_mock_external_server().await;
    with_test_environment_with(mock_test_options(&mock_base), |mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        env.api.set_token(user.token.access_token.clone());

        // Concurrent imports of two different recordings sharing the same mb_work
        let req_shared_1 = WorkImportReq {
            provider: "musicbrainz".to_string(),
            external_id: "rec-shared-1".to_string(),
        };
        let req_shared_2 = WorkImportReq {
            provider: "musicbrainz".to_string(),
            external_id: "rec-shared-2".to_string(),
        };
        let (r1, r2) = tokio::join!(
            env.api.post("/origin/work/import", &req_shared_1),
            env.api.post("/origin/work/import", &req_shared_2),
        );
        let w1 = r1.parse_resp::<WorkImportResult>().await.unwrap().imported();
        let w2 = r2.parse_resp::<WorkImportResult>().await.unwrap().imported();
        assert_eq!(w1.work.id, w2.work.id);

        // Both rec-shared-1 and rec-shared-2 map to that single work
        let ext_rows = hachimi_world_server::db::origin::OriginWorkDao::find_external_ids_by_pairs(
            &env.pool,
            &["mb_recording".to_string(), "mb_recording".to_string()],
            &["rec-shared-1".to_string(), "rec-shared-2".to_string()],
        )
        .await
        .unwrap();
        assert_eq!(ext_rows.len(), 2);
        assert!(ext_rows.iter().all(|row| row.work_id == w1.work.id));

        // Conflict case: two separate works each own one external ID; importing a bridging bundle returns external_id_conflict
        let c1: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-conflict-1".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        let c2: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-conflict-2".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        assert_ne!(c1.work.id, c2.work.id);

        let err = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-conflict-both".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap_err();
        assert_eq!(err.code, "external_id_conflict");
    })
    .await;
}

#[tokio::test]
async fn test_cross_provider_import_both_orders_and_title_no_automerge() {
    let (mock_base, _mock_handle) = spawn_mock_external_server().await;
    with_test_environment_with(mock_test_options(&mock_base), |mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        env.api.set_token(user.token.access_token.clone());

        // Order A: MusicBrainz first -> VocaDB second
        let mb_first: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-cross-1".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        let vdb_second: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "vocadb".to_string(),
                    external_id: "3001".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        assert_eq!(mb_first.work.id, vdb_second.work.id);
        assert_eq!(mb_first.work.artists[0].id, vdb_second.work.artists[0].id);

        // Order B: VocaDB first -> MusicBrainz second
        let vdb_first: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "vocadb".to_string(),
                    external_id: "3002".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        let mb_second: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-cross-2".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        assert_eq!(vdb_first.work.id, mb_second.work.id);
        assert_eq!(vdb_first.work.artists[0].id, mb_second.work.artists[0].id);

        // Same title without shared external IDs must NOT auto-merge
        let col_mb: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-collision-mb".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        let col_vdb: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "vocadb".to_string(),
                    external_id: "3003".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        assert_ne!(col_mb.work.id, col_vdb.work.id);
    })
    .await;
}

#[tokio::test]
async fn test_cover_vs_original_import_order_and_multi_work_error() {
    let (mock_base, _mock_handle) = spawn_mock_external_server().await;
    with_test_environment_with(mock_test_options(&mock_base), |mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        env.api.set_token(user.token.access_token.clone());

        // Order 1: import 2024 cover recording FIRST, then 2011 original
        let first_cover: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-cover-2024".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        let then_orig: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-orig-2011".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        assert_eq!(first_cover.work.id, then_orig.work.id);
        assert_eq!(first_cover.work.release_year, Some(2011));
        assert_eq!(first_cover.work.artists.len(), 1);
        assert_eq!(first_cover.work.artists[0].canonical_name, "OriginalComposer");

        // Order 2: import 2011 original FIRST, then 2024 cover -> must match canonical artist & year
        let first_orig: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-orig-2011-b".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        let then_cover: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-cover-2024-b".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        assert_eq!(first_orig.work.id, then_cover.work.id);
        assert_eq!(then_cover.work.release_year, Some(2011));
        assert_eq!(then_cover.work.artists.len(), 1);
        assert_eq!(then_cover.work.artists[0].canonical_name, "OriginalComposer");

        // A recording linked to several works (a medley) offers them to choose from and writes nothing
        let medley = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-medley".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap();
        let WorkImportResult::ChooseWorks { choices } = medley else {
            panic!("expected choices, got {medley:?}");
        };
        let ids: Vec<&str> = choices.iter().map(|c| c.external_id.as_str()).collect();
        assert_eq!(ids, ["work:work-medley-1", "work:work-medley-2"]);
        assert_eq!(choices[0].title, "Medley Part 1");
        assert_eq!(choices[0].artist_names, ["MedleyComposer"]);
        assert!(choices.iter().all(|c| c.provider == "musicbrainz" && c.local_work_id.is_none()));

        let explicit_work: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "work:work-medley-1".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap().imported();
        assert_eq!(explicit_work.work.canonical_title, "Medley Part 1");

        // Once imported, the choice points at the local work
        let again = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-medley".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap();
        let WorkImportResult::ChooseWorks { choices } = again else {
            panic!("expected choices, got {again:?}");
        };
        assert_eq!(choices[0].local_work_id, Some(explicit_work.work.id));
        assert_eq!(choices[1].local_work_id, None);
    })
    .await;
}

async fn approve_free_text_song(
    env: &mut common::TestEnvironment,
    user_tok: &str,
    contrib_tok: &str,
    origin_type: i32,
    title: &str,
    artist: Option<&str>,
) -> SongId {
    env.api.set_token(user_tok.to_string());
    let mut req = publish_template(env).await;
    req.jmid = Some(unique_jmid());
    req.creation_info = CreationInfo {
        creation_type: if origin_type == 0 { 1 } else { 2 },
        origin_info: if origin_type == 0 {
            Some(CreationTypeInfo {
                song_display_id: None,
                origin_work_id: None,
                origin_work: None,
                title: Some(title.to_string()),
                artist: artist.map(str::to_string),
                url: None,
                origin_type: 0,
            })
        } else {
            None
        },
        origin_infos: None,
        derivative_info: if origin_type == 1 {
            Some(CreationTypeInfo {
                song_display_id: None,
                origin_work_id: None,
                origin_work: None,
                title: Some(title.to_string()),
                artist: artist.map(str::to_string),
                url: None,
                origin_type: 1,
            })
        } else {
            None
        },
    };
    let pub_resp: PublishResp = env.api.post("/publish/publish", &req).await.parse_resp().await.unwrap();
    env.api.set_token(contrib_tok.to_string());
    assert_is_ok(
        env.api
            .post(
                "/publish/review/approve",
                &ApproveReviewReq {
                    review_id: pub_resp.review_id,
                    comment: None,
                },
            )
            .await,
    )
    .await;
    let detail: PublicSongDetail = env
        .api
        .get_query(
            "/song/detail",
            &SongDetailReq {
                id: pub_resp.song_display_id,
            },
        )
        .await
        .parse_resp()
        .await
        .unwrap();
    detail.id
}

#[tokio::test]
async fn test_backfill_skips_non_public_derivative_and_artistless_rows() {
    with_test_environment(|mut env| async move {
        let u1 = with_new_random_test_user(&mut env).await;
        let u2 = with_new_random_test_user(&mut env).await;
        let u3 = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        let s_public = approve_free_text_song(
            &mut env,
            &u1.token.access_token,
            &contributor.token.access_token,
            0,
            "Public Eligible",
            Some("Eligible Artist"),
        )
        .await;
        let s_deriv = approve_free_text_song(
            &mut env,
            &u2.token.access_token,
            &contributor.token.access_token,
            1,
            "Derivative Only",
            Some("Deriv Artist"),
        )
        .await;
        let s_hidden = approve_free_text_song(
            &mut env,
            &u3.token.access_token,
            &contributor.token.access_token,
            0,
            "Hidden Song Origin",
            Some("Hidden Artist"),
        )
        .await;

        let u4 = with_new_random_test_user(&mut env).await;
        let s_private = approve_free_text_song(
            &mut env,
            &u4.token.access_token,
            &contributor.token.access_token,
            0,
            "Private Song Origin",
            Some("Private Artist"),
        )
        .await;
        let u5 = with_new_random_test_user(&mut env).await;
        let s_no_artist_1 = approve_free_text_song(
            &mut env,
            &u5.token.access_token,
            &contributor.token.access_token,
            0,
            "Ambiguous Title",
            None,
        )
        .await;
        let u6 = with_new_random_test_user(&mut env).await;
        let s_no_artist_2 = approve_free_text_song(
            &mut env,
            &u6.token.access_token,
            &contributor.token.access_token,
            0,
            "Ambiguous Title",
            None,
        )
        .await;

        let mut tx = env.pool.begin().await.unwrap();
        hachimi_world_server::service::song::set_hidden(&mut tx, s_hidden, true)
            .await
            .unwrap();
        let mut priv_song = SongDao::get_by_id(&mut *tx, s_private).await.unwrap().unwrap();
        priv_song.is_private = true;
        SongDao::update_by_id(&mut *tx, &priv_song).await.unwrap();
        // Simulate pre-existing historical rows that have origin_work_id IS NULL before backfill
        sqlx::query("UPDATE song_origin_info SET origin_work_id = NULL")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let plan = plan_backfill(&env.pool).await.unwrap();
        assert_eq!(plan.clusters.len(), 1);
        assert_eq!(plan.clusters[0].canonical_title, "Public Eligible");
        assert_eq!(plan.clusters[0].song_ids, vec![s_public]);

        assert_eq!(plan.skipped.len(), 5);
        assert!(plan.skipped.iter().any(|r| r.song_id == s_deriv && r.reason == BackfillSkipReason::OriginTypeNotOrigin));
        assert!(plan.skipped.iter().any(|r| r.song_id == s_hidden && r.reason == BackfillSkipReason::SongHidden));
        assert!(plan.skipped.iter().any(|r| r.song_id == s_private && r.reason == BackfillSkipReason::SongPrivate));
        assert_eq!(
            plan.skipped
                .iter()
                .filter(|r| (r.song_id == s_no_artist_1 || r.song_id == s_no_artist_2)
                    && r.reason == BackfillSkipReason::MissingArtist)
                .count(),
            2
        );

        // The approval above already created a fallback work for "Public Eligible": the backfill reuses it.
        // A dry run reports that and writes nothing.
        let dry = apply_backfill(&env.pool, &plan, false).await.unwrap();
        let FreeTextResolution::Matched(existing_wid) = dry.resolutions[0] else {
            panic!("expected a match, got {:?}", dry.resolutions[0]);
        };
        assert!(dry.created_work_ids.is_empty());
        let eligible_origins = SongDao::list_origin_info_by_song_id(&env.pool, s_public).await.unwrap();
        assert_eq!(eligible_origins[0].origin_work_id, None);

        let applied = apply_backfill(&env.pool, &plan, true).await.unwrap();
        assert_eq!(applied.resolutions, vec![FreeTextResolution::Matched(existing_wid)]);
        assert!(applied.created_work_ids.is_empty());
        assert!(applied.created_artist_ids.is_empty());

        let eligible_origins = SongDao::list_origin_info_by_song_id(&env.pool, s_public).await.unwrap();
        assert_eq!(eligible_origins[0].origin_work_id, Some(existing_wid));

        for skipped_sid in [s_deriv, s_hidden, s_private, s_no_artist_1, s_no_artist_2] {
            let rows = SongDao::list_origin_info_by_song_id(&env.pool, skipped_sid).await.unwrap();
            assert_eq!(rows[0].origin_work_id, None);
        }
    })
    .await;
}

#[tokio::test]
async fn test_concurrent_approve_recounts_accurately() {
    with_test_environment(|mut env| async move {
        let u1 = with_new_random_test_user(&mut env).await;
        let u2 = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        env.api.set_token(contributor.token.access_token.clone());
        let work: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: "Concurrent Count Work".to_string(),
                    default_locale: None,
                    release_year: None,
                    reference_url: None,
                    names: vec![],
                    artist_ids: vec![],
                    artist_names: vec!["Concurrent Count Artist".to_string()],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let artist_id = work.work.artists[0].id;

        env.api.set_token(u1.token.access_token.clone());
        let mut r1 = publish_template(&env).await;
        r1.jmid = Some(unique_jmid());
        r1.creation_info = CreationInfo {
            creation_type: 1,
            origin_info: None,
            origin_infos: Some(vec![CreationTypeInfo {
                song_display_id: None,
                origin_work_id: Some(work.work.id),
                origin_work: None,
                title: None,
                artist: None,
                url: None,
                origin_type: 0,
            }]),
            derivative_info: None,
        };
        let p1: PublishResp = env.api.post("/publish/publish", &r1).await.parse_resp().await.unwrap();

        env.api.set_token(u2.token.access_token.clone());
        let mut r2 = publish_template(&env).await;
        r2.jmid = Some(unique_jmid());
        r2.creation_info = CreationInfo {
            creation_type: 1,
            origin_info: None,
            origin_infos: Some(vec![CreationTypeInfo {
                song_display_id: None,
                origin_work_id: Some(work.work.id),
                origin_work: None,
                title: None,
                artist: None,
                url: None,
                origin_type: 0,
            }]),
            derivative_info: None,
        };
        let p2: PublishResp = env.api.post("/publish/publish", &r2).await.parse_resp().await.unwrap();

        env.api.set_token(contributor.token.access_token.clone());
        let app_req_1 = ApproveReviewReq {
            review_id: p1.review_id,
            comment: None,
        };
        let app_req_2 = ApproveReviewReq {
            review_id: p2.review_id,
            comment: None,
        };
        let (a1, a2) = tokio::join!(
            env.api.post("/publish/review/approve", &app_req_1),
            env.api.post("/publish/review/approve", &app_req_2),
        );
        assert_is_ok(a1).await;
        assert_is_ok(a2).await;

        let work_after: OriginWorkDetail = env
            .api
            .get_query("/origin/work/detail", &WorkIdReq { id: work.work.id })
            .await
            .parse_resp()
            .await
            .unwrap();
        let artist_after: OriginArtistDetail = env
            .api
            .get_query("/origin/artist/detail", &ArtistIdReq { id: artist_id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(work_after.work.song_count, 2);
        assert_eq!(artist_after.artist.song_count, 2);
    })
    .await;
}

#[tokio::test]
async fn test_merge_works_preserves_artists_and_canonical_title_alias() {
    with_test_environment(|mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;

        env.api.set_token(contributor.token.access_token.clone());
        let artist_a: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/create",
                &ArtistCreateReq {
                    canonical_name: "Artist A Merge".to_string(),
                    default_locale: None,
                    names: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let artist_b: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/create",
                &ArtistCreateReq {
                    canonical_name: "Artist B Merge".to_string(),
                    default_locale: None,
                    names: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        let work_src: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: "Source Canonical Title".to_string(),
                    default_locale: Some("ja".to_string()),
                    release_year: None,
                    reference_url: None,
                    names: vec![],
                    artist_ids: vec![artist_a.artist.id],
                    artist_names: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let work_dst: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: "Target Canonical Title".to_string(),
                    default_locale: Some("zh-CN".to_string()),
                    release_year: None,
                    reference_url: None,
                    names: vec![],
                    artist_ids: vec![artist_b.artist.id],
                    artist_names: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        env.api.set_token(contributor.token.access_token.clone());
        let merged: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/merge",
                &WorkMergeReq {
                    source_id: work_src.work.id,
                    target_id: work_dst.work.id,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let merged_artist_ids: Vec<OriginArtistId> = merged.work.artists.iter().map(|a| a.id).collect();
        assert!(merged_artist_ids.contains(&artist_a.artist.id));
        assert!(merged_artist_ids.contains(&artist_b.artist.id));
        assert!(merged.names.iter().any(|n| n.name == "Source Canonical Title"));
    })
    .await;
}

#[tokio::test]
async fn test_update_work_validates_url_preserves_omitted_fields_and_blocks_merge_resurrection() {
    with_test_environment(|mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;

        env.api.set_token(contributor.token.access_token.clone());
        let artist: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/create",
                &ArtistCreateReq {
                    canonical_name: "Preserve Artist".to_string(),
                    default_locale: None,
                    names: vec![NameInput {
                        locale: Some("zh-CN".to_string()),
                        name: "保留艺术家".to_string(),
                        is_primary: true,
                    }],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let work_src: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: "Preserve Work".to_string(),
                    default_locale: None,
                    release_year: None,
                    reference_url: Some("https://example.com/ok".to_string()),
                    names: vec![NameInput {
                        locale: Some("zh-CN".to_string()),
                        name: "保留原曲".to_string(),
                        is_primary: true,
                    }],
                    artist_ids: vec![artist.artist.id],
                    artist_names: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let work_dst: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: "Merge Target Work".to_string(),
                    default_locale: None,
                    release_year: None,
                    reference_url: None,
                    names: vec![],
                    artist_ids: vec![],
                    artist_names: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        env.api.set_token(contributor.token.access_token.clone());
        for bad_url in ["http://example.com/insecure", "javascript:alert(1)"] {
            let err = env
                .api
                .post(
                    "/origin/work/update",
                    &WorkUpdateReq {
                        id: work_src.work.id,
                        canonical_title: "Preserve Work".to_string(),
                        default_locale: None,
                        release_year: None,
                        reference_url: Some(bad_url.to_string()),
                        names: None,
                        artist_ids: None,
                    },
                )
                .await
                .parse_resp::<OriginWorkDetail>()
                .await
                .unwrap_err();
            assert_eq!(err.code, "invalid_input");
        }

        // Omitting names/artist_ids preserves existing aliases & artists
        let updated: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/update",
                &WorkUpdateReq {
                    id: work_src.work.id,
                    canonical_title: "Preserve Work Edited".to_string(),
                    default_locale: None,
                    release_year: Some(2021),
                    reference_url: Some("https://example.com/ok".to_string()),
                    names: None,
                    artist_ids: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(updated.work.artists.len(), 1);
        assert_eq!(updated.work.artists[0].id, artist.artist.id);
        assert!(updated.names.iter().any(|n| n.name == "保留原曲"));

        // Concurrent update_work + merge_works never resurrects source
        let update_req = WorkUpdateReq {
            id: work_src.work.id,
            canonical_title: "Concurrent Edit".to_string(),
            default_locale: None,
            release_year: None,
            reference_url: None,
            names: None,
            artist_ids: None,
        };
        let merge_req = WorkMergeReq {
            source_id: work_src.work.id,
            target_id: work_dst.work.id,
        };
        let (u_res, m_res) = tokio::join!(
            env.api.post("/origin/work/update", &update_req),
            env.api.post("/origin/work/merge", &merge_req),
        );
        assert_is_ok(m_res).await;
        let _ = u_res;
        let src_row = hachimi_world_server::db::origin::OriginWorkDao::get_by_id(&env.pool, work_src.work.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(src_row.status, hachimi_world_server::db::origin::STATUS_MERGED);
        assert_eq!(src_row.merged_into_id, Some(work_dst.work.id));
    })
    .await;
}

#[tokio::test]
async fn test_mb_work_fetch_failure_does_not_claim_mb_work() {
    let (mock_base, _mock_handle) = spawn_mock_external_server().await;
    with_test_environment_with(mock_test_options(&mock_base), |mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        env.api.set_token(user.token.access_token.clone());

        let resp = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq {
                    provider: "musicbrainz".to_string(),
                    external_id: "rec-broken-work".to_string(),
                },
            )
            .await;
        // The upstream failure surfaces as a stable code, not an internal error.
        let err = resp.parse_resp::<OriginWorkDetail>().await.unwrap_err();
        assert_eq!(err.code, "provider_unavailable");

        let claimed = hachimi_world_server::db::origin::OriginWorkDao::find_external_ids_by_pairs(
            &env.pool,
            &["mb_work".to_string()],
            &["work-broken-500".to_string()],
        )
        .await
        .unwrap();
        assert!(claimed.is_empty());
    })
    .await;
}

#[tokio::test]
async fn test_contributor_list_and_legacy_hybrid_matching_fallback() {
    with_test_environment(|mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;

        // Non-contributor gets 403 on contributor list endpoints
        env.api.set_token(user.token.access_token.clone());
        assert_is_err(
            env.api
                .get_query("/origin/work/list", &ContributorListReq { status: Some(0), cursor: None, limit: Some(10) })
                .await,
        )
        .await;
        assert_is_err(
            env.api
                .get_query("/origin/artist/list", &ContributorListReq { status: Some(0), cursor: None, limit: Some(10) })
                .await,
        )
        .await;

        env.api.set_token(contributor.token.access_token.clone());
        // Pre-seed a verified artist + work for read-only match & artist reuse
        let existing_artist: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/create",
                &ArtistCreateReq {
                    canonical_name: "黒うさP".to_string(),
                    default_locale: Some("ja".to_string()),
                    names: vec![NameInput {
                        locale: Some("zh-CN".to_string()),
                        name: "黑兔P".to_string(),
                        is_primary: true,
                    }],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let existing_work: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: "千本桜".to_string(),
                    default_locale: Some("ja".to_string()),
                    release_year: Some(2011),
                    reference_url: None,
                    names: vec![NameInput {
                        locale: Some("zh-CN".to_string()),
                        name: "千本樱".to_string(),
                        is_primary: true,
                    }],
                    artist_ids: vec![existing_artist.artist.id],
                    artist_names: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(
            env.api
                .post("/origin/work/verify", &WorkIdReq { id: existing_work.work.id })
                .await,
        )
        .await;

        // 1) Legacy submit matching existing artist+title -> pre-fills origin_work_id at submit time
        env.api.set_token(user.token.access_token.clone());
        let mut req_matched = publish_template(&env).await;
        req_matched.jmid = Some(unique_jmid());
        req_matched.creation_info = CreationInfo {
            creation_type: 1,
            origin_info: Some(CreationTypeInfo {
                song_display_id: None,
                origin_work_id: None,
                origin_work: None,
                title: Some("千本樱".to_string()),
                artist: Some("黑兔P".to_string()),
                url: None,
                origin_type: 0,
            }),
            origin_infos: None,
            derivative_info: None,
        };
        let pub_matched: PublishResp = env.api.post("/publish/publish", &req_matched).await.parse_resp().await.unwrap();

        env.api.set_token(contributor.token.access_token.clone());
        let rev_matched: ReviewDetailResp = env
            .api
            .get_query("/publish/review/detail", &ReviewDetailReq { review_id: pub_matched.review_id })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(rev_matched.origin_infos[0].origin_work_id, Some(existing_work.work.id));
        assert_is_ok(
            env.api
                .post("/publish/review/approve", &ApproveReviewReq { review_id: pub_matched.review_id, comment: None })
                .await,
        )
        .await;

        // 2) Legacy submit with existing artist + NEW work title -> no DB row created before approval;
        //    on approval, creates unverified work reusing existing_artist and keeps status=0
        let u2 = with_new_random_test_user(&mut env).await;
        env.api.set_token(u2.token.access_token.clone());
        let mut req_reused_artist = publish_template(&env).await;
        req_reused_artist.jmid = Some(unique_jmid());
        req_reused_artist.creation_info = CreationInfo {
            creation_type: 1,
            origin_info: Some(CreationTypeInfo {
                song_display_id: None,
                origin_work_id: None,
                origin_work: None,
                title: Some("Brand New Track By Kurousa".to_string()),
                artist: Some("黑兔P".to_string()),
                url: None,
                origin_type: 0,
            }),
            origin_infos: None,
            derivative_info: None,
        };
        let pub_reused: PublishResp = env.api.post("/publish/publish", &req_reused_artist).await.parse_resp().await.unwrap();

        // 3) Legacy submit with blank artist -> creates artist-less unverified work on approval
        let u3 = with_new_random_test_user(&mut env).await;
        env.api.set_token(u3.token.access_token.clone());
        let mut req_artistless = publish_template(&env).await;
        req_artistless.jmid = Some(unique_jmid());
        req_artistless.creation_info = CreationInfo {
            creation_type: 1,
            origin_info: Some(CreationTypeInfo {
                song_display_id: None,
                origin_work_id: None,
                origin_work: None,
                title: Some("Artistless Legacy Work".to_string()),
                artist: None,
                url: None,
                origin_type: 0,
            }),
            origin_infos: None,
            derivative_info: None,
        };
        let pub_artistless: PublishResp = env.api.post("/publish/publish", &req_artistless).await.parse_resp().await.unwrap();

        // Approve both as contributor
        env.api.set_token(contributor.token.access_token.clone());
        assert_is_ok(
            env.api
                .post("/publish/review/approve", &ApproveReviewReq { review_id: pub_reused.review_id, comment: None })
                .await,
        )
        .await;
        assert_is_ok(
            env.api
                .post("/publish/review/approve", &ApproveReviewReq { review_id: pub_artistless.review_id, comment: None })
                .await,
        )
        .await;

        let detail_reused: PublicSongDetail = env
            .api
            .get_query("/song/detail", &SongDetailReq { id: pub_reused.song_display_id.clone() })
            .await
            .parse_resp()
            .await
            .unwrap();
        let new_wid_1 = detail_reused.origin_infos[0].origin_work_id.unwrap();
        let new_work_1: OriginWorkDetail = env
            .api
            .get_query("/origin/work/detail", &WorkIdReq { id: new_wid_1 })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(new_work_1.work.status, STATUS_UNVERIFIED);
        assert_eq!(new_work_1.work.song_count, 1);
        assert_eq!(new_work_1.work.artists.len(), 1);
        assert_eq!(new_work_1.work.artists[0].id, existing_artist.artist.id);

        let detail_artistless: PublicSongDetail = env
            .api
            .get_query("/song/detail", &SongDetailReq { id: pub_artistless.song_display_id.clone() })
            .await
            .parse_resp()
            .await
            .unwrap();
        let new_wid_2 = detail_artistless.origin_infos[0].origin_work_id.unwrap();
        let new_work_2: OriginWorkDetail = env
            .api
            .get_query("/origin/work/detail", &WorkIdReq { id: new_wid_2 })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(new_work_2.work.status, STATUS_UNVERIFIED);
        assert_eq!(new_work_2.work.song_count, 1);
        assert!(new_work_2.work.artists.is_empty());

        // Contributor /origin/work/list?status=0 returns both unverified works with cursor pagination
        let page1: WorkCursorListResp = env
            .api
            .get_query(
                "/origin/work/list",
                &ContributorListReq {
                    status: Some(STATUS_UNVERIFIED),
                    cursor: None,
                    limit: Some(1),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(page1.items.len(), 1);
        assert!(page1.next_cursor.is_some());
        let page2: WorkCursorListResp = env
            .api
            .get_query(
                "/origin/work/list",
                &ContributorListReq {
                    status: Some(STATUS_UNVERIFIED),
                    cursor: page1.next_cursor,
                    limit: Some(10),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let listed_ids: Vec<OriginWorkId> = page1
            .items
            .into_iter()
            .chain(page2.items)
            .map(|w| w.id)
            .collect();
        assert!(listed_ids.contains(&new_wid_1));
        assert!(listed_ids.contains(&new_wid_2));

        let artist_list: ArtistCursorListResp = env
            .api
            .get_query(
                "/origin/artist/list",
                &ContributorListReq {
                    status: Some(STATUS_VERIFIED),
                    cursor: None,
                    limit: Some(10),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(artist_list.items.iter().any(|a| a.id == existing_artist.artist.id));
    })
    .await;
}

/// Publishes and approves a legacy free-text derivative song as a fresh user (each user owns one JMID prefix).
async fn approve_legacy_song(env: &mut common::TestEnvironment, contrib_tok: &str, title: &str, artist: Option<&str>) -> SongId {
    let user = with_new_random_test_user(env).await;
    approve_free_text_song(env, &user.token.access_token, contrib_tok, 0, title, artist).await
}

async fn import_work_as(env: &common::TestEnvironment, provider: &str, external_id: &str) -> OriginWorkDetail {
    env.api
        .post(
            "/origin/work/import",
            &WorkImportReq {
                provider: provider.to_string(),
                external_id: external_id.to_string(),
            },
        )
        .await
        .parse_resp::<WorkImportResult>()
        .await
        .unwrap()
        .imported()
}

async fn get_work(env: &common::TestEnvironment, id: OriginWorkId) -> OriginWorkDetail {
    env.api
        .get_query("/origin/work/detail", &WorkIdReq { id })
        .await
        .parse_resp::<OriginWorkDetail>()
        .await
        .unwrap()
}

async fn get_artist(env: &common::TestEnvironment, id: OriginArtistId) -> OriginArtistDetail {
    env.api
        .get_query("/origin/artist/detail", &ArtistIdReq { id })
        .await
        .parse_resp::<OriginArtistDetail>()
        .await
        .unwrap()
}

async fn song_origin_work_id(env: &common::TestEnvironment, song_id: SongId) -> Option<OriginWorkId> {
    let origins = SongDao::list_origin_info_by_song_id(&env.pool, song_id).await.unwrap();
    origins.into_iter().find(|o| o.origin_type == 0).and_then(|o| o.origin_work_id)
}

#[tokio::test]
async fn test_mb_recording_links_dedup_with_vocadb_and_skip_covers() {
    let (mock_base, _mock_handle) = spawn_mock_external_server().await;
    with_test_environment_with(mock_test_options(&mock_base), |mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        env.api.set_token(user.token.access_token.clone());

        // The MusicBrainz work itself has no VocaDB link; only its original recording does.
        let mb = import_work_as(&env, "musicbrainz", "work:work-reclinks").await;
        assert_eq!(mb.work.artists.len(), 1);

        // VocaDB's original entry lands on the same work, and its artist (no external-ID link to the
        // MusicBrainz composer) is attached to the work's same-named artist instead of a namesake.
        let vdb = import_work_as(&env, "vocadb", "4001").await;
        assert_eq!(vdb.work.id, mb.work.id);
        assert_eq!(vdb.work.artists.len(), 1);
        assert_eq!(vdb.work.artists[0].id, mb.work.artists[0].id);

        // The cover recording's VocaDB link was not taken: the cover entry is its own work.
        let cover = import_work_as(&env, "vocadb", "4002").await;
        assert_ne!(cover.work.id, mb.work.id);
    })
    .await;
}

#[tokio::test]
async fn test_link_external_binds_existing_work_and_rejects_conflict() {
    let (mock_base, _mock_handle) = spawn_mock_external_server().await;
    with_test_environment_with(mock_test_options(&mock_base), |mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;
        let user_tok = user.token.access_token.clone();
        let contrib_tok = contributor.token.access_token.clone();

        // A legacy song creates an unverified fallback work + artist.
        let song_id = approve_legacy_song(&mut env, &contrib_tok, "Link Target Song", Some("Link Artist")).await;
        let wid = song_origin_work_id(&env, song_id).await.unwrap();
        let before = get_work(&env, wid).await;
        assert_eq!(before.work.status, STATUS_UNVERIFIED);
        let fallback_artist = before.work.artists[0].id;

        let link_req = WorkLinkExternalReq {
            work_id: wid,
            provider: "vocadb".to_string(),
            external_id: "4101".to_string(),
        };

        // Contributor only
        env.api.set_token(user_tok.clone());
        assert_is_err(env.api.post("/origin/work/link_external", &link_req).await).await;

        env.api.set_token(contrib_tok.clone());
        let linked: OriginWorkDetail =
            env.api.post("/origin/work/link_external", &link_req).await.parse_resp::<WorkImportResult>().await.unwrap().imported();
        assert_eq!(linked.work.id, wid);
        // The external entry vouches for the work
        assert_eq!(linked.work.status, STATUS_VERIFIED);
        // The external artist joins the existing same-named artist
        assert_eq!(linked.work.artists.len(), 1);
        assert_eq!(linked.work.artists[0].id, fallback_artist);
        assert!(linked.names.iter().any(|n| n.name == "Link Target Song (EN)"));

        // The external ID now belongs to the work: importing it again returns the same work.
        let reimported = import_work_as(&env, "vocadb", "4101").await;
        assert_eq!(reimported.work.id, wid);

        // An external entry that already belongs to another work is refused.
        let other = import_work_as(&env, "vocadb", "3003").await;
        assert_ne!(other.work.id, wid);
        assert_is_err(
            env.api
                .post(
                    "/origin/work/link_external",
                    &WorkLinkExternalReq {
                        work_id: wid,
                        provider: "vocadb".to_string(),
                        external_id: "3003".to_string(),
                    },
                )
                .await,
        )
        .await;
    })
    .await;
}

#[tokio::test]
async fn test_link_external_adopts_external_title_and_artists_for_unverified_work() {
    let (mock_base, _mock_handle) = spawn_mock_external_server().await;
    with_test_environment_with(mock_test_options(&mock_base), |mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let contrib_tok = contributor.token.access_token.clone();
        let link = |work_id: OriginWorkId, external_id: &str| WorkLinkExternalReq {
            work_id,
            provider: "vocadb".to_string(),
            external_id: external_id.to_string(),
        };

        // Typed text: the title in other casing, two artists written in one field.
        let song_id = approve_legacy_song(&mut env, &contrib_tok, "adopt sonng", Some("adopt artist & guest")).await;
        let wid = song_origin_work_id(&env, song_id).await.unwrap();
        let typed = get_work(&env, wid).await;
        // The canonical title and name are not repeated among the names.
        assert!(typed.names.is_empty());
        let typed_artist = typed.work.artists[0].id;
        assert!(get_artist(&env, typed_artist).await.names.is_empty());

        env.api.set_token(contrib_tok.clone());
        let linked: OriginWorkDetail =
            env.api.post("/origin/work/link_external", &link(wid, "4102")).await.parse_resp::<WorkImportResult>().await.unwrap().imported();
        // The external entry decides the title; the typed one, a different spelling, stays as an alias.
        assert_eq!(linked.work.canonical_title, "Adopt Song");
        assert!(linked.names.iter().any(|n| n.name == "adopt sonng" && !n.is_primary && n.source == "typed"));
        // ...and the artists: the typed combination leaves the work and, now empty, is deleted.
        let names: Vec<&str> = linked.work.artists.iter().map(|a| a.canonical_name.as_str()).collect();
        assert_eq!(names, vec!["Adopt Artist", "Adopt Guest"]);
        assert!(linked.work.artists.iter().all(|a| a.id != typed_artist && a.song_count == 1));
        assert_is_err(
            env.api.get_query("/origin/artist/detail", &ArtistIdReq { id: typed_artist }).await,
        )
        .await;
        // Now verified, and the song keeps its work.
        assert_eq!(linked.work.status, STATUS_VERIFIED);
        assert_eq!(linked.work.song_count, 1);
        assert_eq!(song_origin_work_id(&env, song_id).await, Some(wid));

        // A typed artist that matches the external one by name is kept and takes the external spelling.
        let case_song = approve_legacy_song(&mut env, &contrib_tok, "case song", Some("case artist")).await;
        let case_wid = song_origin_work_id(&env, case_song).await.unwrap();
        let case_artist = get_work(&env, case_wid).await.work.artists[0].id;
        env.api.set_token(contrib_tok.clone());
        let linked: OriginWorkDetail =
            env.api.post("/origin/work/link_external", &link(case_wid, "4103")).await.parse_resp::<WorkImportResult>().await.unwrap().imported();
        assert_eq!(linked.work.canonical_title, "Case Song");
        // The typed title and artist differ only in case, so neither is kept as an alias.
        assert!(linked.names.iter().all(|n| n.source != "typed"), "{:?}", linked.names);
        assert_eq!(linked.work.artists.len(), 1);
        assert_eq!(linked.work.artists[0].id, case_artist);
        assert_eq!(linked.work.artists[0].canonical_name, "Case Artist");
        let artist = get_artist(&env, case_artist).await;
        assert!(artist.names.iter().all(|n| n.source != "typed"), "{:?}", artist.names);

        // A verified work only gains what it lacks.
        let kept_song = approve_legacy_song(&mut env, &contrib_tok, "kept song", Some("Kept Artist")).await;
        let kept_wid = song_origin_work_id(&env, kept_song).await.unwrap();
        env.api.set_token(contrib_tok.clone());
        assert_is_ok(env.api.post("/origin/work/verify", &WorkIdReq { id: kept_wid }).await).await;
        let linked: OriginWorkDetail =
            env.api.post("/origin/work/link_external", &link(kept_wid, "4104")).await.parse_resp::<WorkImportResult>().await.unwrap().imported();
        assert_eq!(linked.work.canonical_title, "kept song");
        let names: Vec<&str> = linked.work.artists.iter().map(|a| a.canonical_name.as_str()).collect();
        assert_eq!(names, vec!["Kept Artist", "Other Artist"]);
    })
    .await;
}

#[tokio::test]
async fn test_free_text_drops_title_wrappers_and_placeholder_artists() {
    with_test_environment(|mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let contrib_tok = contributor.token.access_token.clone();

        // Book-title marks come off, so the bare title finds the same work.
        let wrapped = approve_legacy_song(&mut env, &contrib_tok, "《Wrapped Song》", Some("Wrap Artist")).await;
        let wid = song_origin_work_id(&env, wrapped).await.unwrap();
        assert_eq!(get_work(&env, wid).await.work.canonical_title, "Wrapped Song");
        let bare = approve_legacy_song(&mut env, &contrib_tok, "Wrapped Song", Some("Wrap Artist")).await;
        assert_eq!(song_origin_work_id(&env, bare).await, Some(wid));

        // A placeholder artist creates no artist named after it: the work has none.
        let placeholder = approve_legacy_song(&mut env, &contrib_tok, "No Artist Song", Some("N/A")).await;
        let pwid = song_origin_work_id(&env, placeholder).await.unwrap();
        assert!(get_work(&env, pwid).await.work.artists.is_empty());
        env.api.set_token(contrib_tok.clone());
        let artists: ArtistCursorListResp = env
            .api
            .get_query(
                "/origin/artist/list",
                &ContributorListReq { status: Some(STATUS_UNVERIFIED), cursor: None, limit: Some(50) },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(artists.items.iter().all(|a| a.canonical_name != "N/A"));

        // A placeholder title binds nothing.
        let no_title = approve_legacy_song(&mut env, &contrib_tok, "未知", Some("Wrap Artist")).await;
        assert_eq!(song_origin_work_id(&env, no_title).await, None);
    })
    .await;
}

#[tokio::test]
async fn test_editing_work_artists_deletes_only_empty_unverified_artists() {
    with_test_environment(|mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let contrib_tok = contributor.token.access_token.clone();

        let song_id = approve_legacy_song(&mut env, &contrib_tok, "Edit Song", Some("edit typo")).await;
        let wid = song_origin_work_id(&env, song_id).await.unwrap();
        let typo = get_work(&env, wid).await.work.artists[0].id;
        // The same typed artist on a second work keeps it alive when the first drops it.
        let other_song = approve_legacy_song(&mut env, &contrib_tok, "Other Edit Song", Some("edit typo")).await;
        let other_wid = song_origin_work_id(&env, other_song).await.unwrap();
        assert_eq!(get_work(&env, other_wid).await.work.artists[0].id, typo);

        env.api.set_token(contrib_tok.clone());
        let real: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/create",
                &ArtistCreateReq { canonical_name: "Edit Real".to_string(), default_locale: None, names: vec![] },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_is_ok(env.api.post("/origin/artist/verify", &ArtistIdReq { id: real.artist.id }).await).await;
        let update = |id: OriginWorkId, title: &str, artist_ids: Vec<OriginArtistId>| WorkUpdateReq {
            id,
            canonical_title: title.to_string(),
            default_locale: None,
            release_year: None,
            reference_url: None,
            names: None,
            artist_ids: Some(artist_ids),
        };

        assert_is_ok(env.api.post("/origin/work/update", &update(wid, "Edit Song", vec![real.artist.id])).await).await;
        assert_eq!(get_artist(&env, typo).await.artist.song_count, 1);

        assert_is_ok(
            env.api.post("/origin/work/update", &update(other_wid, "Other Edit Song", vec![real.artist.id])).await,
        )
        .await;
        assert_is_err(
            env.api.get_query("/origin/artist/detail", &ArtistIdReq { id: typo }).await,
        )
        .await;

        // A verified artist stays even with no work left.
        assert_is_ok(env.api.post("/origin/work/update", &update(wid, "Edit Song", vec![])).await).await;
        assert_is_ok(env.api.post("/origin/work/update", &update(other_wid, "Other Edit Song", vec![])).await).await;
        assert_eq!(get_artist(&env, real.artist.id).await.artist.status, STATUS_VERIFIED);
    })
    .await;
}

#[tokio::test]
async fn test_free_text_leaves_ambiguous_names_unbound() {
    with_test_environment(|mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let contrib_tok = contributor.token.access_token.clone();

        // Two verified namesake artists
        env.api.set_token(contrib_tok.clone());
        let mut twins = Vec::new();
        for _ in 0..2 {
            let a: OriginArtistDetail = env
                .api
                .post(
                    "/origin/artist/create",
                    &ArtistCreateReq { canonical_name: "Twin Name".to_string(), default_locale: None, names: vec![] },
                )
                .await
                .parse_resp()
                .await
                .unwrap();
            twins.push(a.artist.id);
        }
        // One artist with two verified works of the same title
        let artist: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/create",
                &ArtistCreateReq { canonical_name: "Ambi Artist".to_string(), default_locale: None, names: vec![] },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let mut same_title = Vec::new();
        for _ in 0..2 {
            let w: OriginWorkDetail = env
                .api
                .post(
                    "/origin/work/create",
                    &WorkCreateReq {
                        canonical_title: "Ambi Song".to_string(),
                        default_locale: None,
                        release_year: None,
                        reference_url: None,
                        names: vec![],
                        artist_ids: vec![artist.artist.id],
                        artist_names: vec![],
                    },
                )
                .await
                .parse_resp()
                .await
                .unwrap();
            same_title.push(w.work.id);
        }
        env.api.set_token(contrib_tok.clone());
        for id in &twins {
            assert_is_ok(env.api.post("/origin/artist/verify", &ArtistIdReq { id: *id }).await).await;
        }
        for id in &same_title {
            assert_is_ok(env.api.post("/origin/work/verify", &WorkIdReq { id: *id }).await).await;
        }

        // Each approval keeps the free text unbound instead of adding another namesake.
        for _ in 0..2 {
            let s1 = approve_legacy_song(&mut env, &contrib_tok, "Ambi Song", Some("Ambi Artist")).await;
            assert_eq!(song_origin_work_id(&env, s1).await, None);
            let s2 = approve_legacy_song(&mut env, &contrib_tok, "Some Title", Some("Twin Name")).await;
            assert_eq!(song_origin_work_id(&env, s2).await, None);
        }
        let works: WorkCursorListResp = env
            .api
            .get_query("/origin/artist/list_works", &ByArtistCursorReq { id: artist.artist.id, cursor: None, limit: Some(10) })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(works.items.len(), 2);
        let unverified: ArtistCursorListResp = env
            .api
            .get_query(
                "/origin/artist/list",
                &ContributorListReq { status: Some(STATUS_UNVERIFIED), cursor: None, limit: Some(50) },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(unverified.items.iter().all(|a| a.canonical_name != "Twin Name"));
    })
    .await;
}

#[tokio::test]
async fn test_free_text_entries_are_not_verified_by_later_matches() {
    with_test_environment(|mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let contrib_tok = contributor.token.access_token.clone();

        let first =
            approve_legacy_song(&mut env, &contrib_tok, "Fallback Twice", Some("FT Artist")).await;
        let wid = song_origin_work_id(&env, first).await.unwrap();

        // The second song is matched to the fallback work at submit time and approved.
        let second =
            approve_legacy_song(&mut env, &contrib_tok, "Fallback Twice", Some("FT Artist")).await;
        assert_eq!(song_origin_work_id(&env, second).await, Some(wid));

        let work = get_work(&env, wid).await;
        assert_eq!(work.work.status, STATUS_UNVERIFIED);
        assert_eq!(work.work.song_count, 2);
        let artist = get_artist(&env, work.work.artists[0].id).await;
        assert_eq!(artist.artist.status, STATUS_UNVERIFIED);

        // A contributor still can.
        env.api.set_token(contrib_tok.clone());
        assert_is_ok(env.api.post("/origin/work/verify", &WorkIdReq { id: wid }).await).await;
        assert_eq!(get_work(&env, wid).await.work.status, STATUS_VERIFIED);
    })
    .await;
}

#[tokio::test]
async fn test_backfill_reuses_existing_entries_and_skips_ambiguous() {
    with_test_environment(|mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let contrib_tok = contributor.token.access_token.clone();

        // Existing entries: a verified work by "BF Artist", and two verified namesakes "BF Twin".
        env.api.set_token(contrib_tok.clone());
        let create_artist = |name: &'static str| {
            let api = &env.api;
            async move {
                let a: OriginArtistDetail = api
                    .post("/origin/artist/create", &ArtistCreateReq { canonical_name: name.to_string(), default_locale: None, names: vec![] })
                    .await
                    .parse_resp()
                    .await
                    .unwrap();
                a.artist.id
            }
        };
        let bf_artist = create_artist("BF Artist").await;
        let twins = vec![create_artist("BF Twin").await, create_artist("BF Twin").await];
        let existing: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: "BF Song".to_string(),
                    default_locale: None,
                    release_year: None,
                    reference_url: None,
                    names: vec![],
                    artist_ids: vec![bf_artist],
                    artist_names: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        env.api.set_token(contrib_tok.clone());
        assert_is_ok(env.api.post("/origin/work/verify", &WorkIdReq { id: existing.work.id }).await).await;
        for id in &twins {
            assert_is_ok(env.api.post("/origin/artist/verify", &ArtistIdReq { id: *id }).await).await;
        }

        // Historical rows: approve placeholder songs, then rewrite their origin text and unbind them,
        // as rows written before the origin tables existed.
        let rows = [
            ("BF Song", "BF Artist"),
            ("BF New", "BF Artist"),
            ("BF Other", "BF Twin"),
            ("BF Fresh", "BF Fresh Artist"),
        ];
        let mut songs = Vec::new();
        for (i, (title, artist)) in rows.iter().enumerate() {
            let sid = approve_legacy_song(&mut env, &contrib_tok, &format!("Placeholder {i}"), Some("Placeholder")).await;
            sqlx::query(
                "UPDATE song_origin_info SET origin_title = $1, origin_artist = $2, origin_work_id = NULL WHERE song_id = $3",
            )
            .bind(*title)
            .bind(*artist)
            .bind(sid.0)
            .execute(&env.pool)
            .await
            .unwrap();
            songs.push(sid);
        }

        let mut plan = plan_backfill(&env.pool).await.unwrap();
        plan.clusters.retain(|c| c.canonical_title.starts_with("BF "));
        assert_eq!(plan.clusters.len(), 4);
        let applied = apply_backfill(&env.pool, &plan, true).await.unwrap();
        let resolution_of = |title: &str| {
            let idx = plan.clusters.iter().position(|c| c.canonical_title == title).unwrap();
            applied.resolutions[idx]
        };

        assert_eq!(resolution_of("BF Song"), FreeTextResolution::Matched(existing.work.id));
        assert_eq!(resolution_of("BF Other"), FreeTextResolution::Ambiguous);
        let FreeTextResolution::Created { work: new_under_existing, artist: None } = resolution_of("BF New") else {
            panic!("expected a work under the existing artist");
        };
        let FreeTextResolution::Created { work: fresh, artist: Some(fresh_artist) } = resolution_of("BF Fresh") else {
            panic!("expected a new work and artist");
        };

        assert_eq!(song_origin_work_id(&env, songs[0]).await, Some(existing.work.id));
        assert_eq!(song_origin_work_id(&env, songs[1]).await, Some(new_under_existing));
        assert_eq!(song_origin_work_id(&env, songs[2]).await, None);
        assert_eq!(song_origin_work_id(&env, songs[3]).await, Some(fresh));

        assert_eq!(get_work(&env, existing.work.id).await.work.song_count, 1);
        let new_work = get_work(&env, new_under_existing).await;
        assert_eq!(new_work.work.artists[0].id, bf_artist);
        assert_eq!(new_work.work.status, STATUS_UNVERIFIED);

        // Backfilled entries start unverified, and a later approval that matches them does not verify them.
        assert_eq!(get_work(&env, fresh).await.work.status, STATUS_UNVERIFIED);
        let later = approve_legacy_song(&mut env, &contrib_tok, "BF Fresh", Some("BF Fresh Artist")).await;
        assert_eq!(song_origin_work_id(&env, later).await, Some(fresh));
        let fresh_after = get_work(&env, fresh).await;
        assert_eq!(fresh_after.work.status, STATUS_UNVERIFIED);
        assert_eq!(fresh_after.work.song_count, 2);
        assert_eq!(get_artist(&env, fresh_artist).await.artist.status, STATUS_UNVERIFIED);
    })
    .await;
}

#[tokio::test]
async fn test_search_ranks_verified_first_and_hides_empty_unverified() {
    with_test_environment(|mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let contrib_tok = contributor.token.access_token.clone();
        let unique = uuid::Uuid::new_v4().simple().to_string();
        let word = format!("Rank{unique}");

        // An unverified work with one public song, from the free-text fallback.
        let sid = approve_legacy_song(&mut env, &contrib_tok, &format!("{word} Fallback"), Some(&format!("{word} Artist A"))).await;
        let with_song = song_origin_work_id(&env, sid).await.unwrap();

        // An unverified work whose only song is hidden: no public songs, so search hides it.
        let hidden_sid =
            approve_legacy_song(&mut env, &contrib_tok, &format!("{word} Empty"), Some(&format!("{word} Artist B"))).await;
        let empty_unverified = song_origin_work_id(&env, hidden_sid).await.unwrap();
        let mut tx = env.pool.begin().await.unwrap();
        hachimi_world_server::service::song::set_hidden(&mut tx, hidden_sid, true).await.unwrap().unwrap();
        tx.commit().await.unwrap();

        env.api.set_token(contrib_tok.clone());
        // Touching the work re-indexes it with its new song_count.
        assert_is_ok(
            env.api
                .post(
                    "/origin/work/update",
                    &WorkUpdateReq {
                        id: empty_unverified,
                        canonical_title: format!("{word} Empty"),
                        default_locale: None,
                        release_year: None,
                        reference_url: None,
                        names: None,
                        artist_ids: None,
                    },
                )
                .await,
        )
        .await;
        // A work a contributor created: verified, though it has no songs.
        let verified: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: format!("{word} Checked"),
                    default_locale: None,
                    release_year: None,
                    reference_url: None,
                    names: vec![],
                    artist_ids: vec![],
                    artist_names: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let verified = verified.work.id;

        // Index tasks run in order, so once the verified work shows up the earlier ones are indexed too.
        let hits = wait_for_work_search_hit(&env, &word, verified).await;
        let ids: Vec<OriginWorkId> = hits.items.iter().map(|w| w.id).collect();
        assert_eq!(ids, vec![verified, with_song], "verified first, empty unverified hidden: {empty_unverified:?}");

        // The contributor queue puts entries with more songs first, though the empty one is newer.
        let queue: WorkCursorListResp = env
            .api
            .get_query(
                "/origin/work/list",
                &ContributorListReq { status: Some(STATUS_UNVERIFIED), cursor: None, limit: Some(50) },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let pos = |id: OriginWorkId| queue.items.iter().position(|w| w.id == id).unwrap();
        assert!(pos(with_song) < pos(empty_unverified));

        assert_eq!(get_work(&env, with_song).await.created_via, "free_text");
        assert_eq!(get_work(&env, verified).await.created_via, "manual");
    })
    .await;
}

#[tokio::test]
async fn test_provider_outage_returns_provider_unavailable() {
    let (mock_base, _mock_handle) = spawn_mock_external_server().await;
    with_test_environment_with(mock_test_options(&mock_base), |mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let song_id = approve_legacy_song(&mut env, &contributor.token.access_token, "Outage Song", None).await;
        let wid = song_origin_work_id(&env, song_id).await.unwrap();
        env.api.set_token(contributor.token.access_token.clone());

        // The provider's 503 is not our internal error: the client gets a stable code to explain it.
        let err = env
            .api
            .post(
                "/origin/work/link_external",
                &WorkLinkExternalReq {
                    work_id: wid,
                    provider: "vocadb".to_string(),
                    external_id: "9503".to_string(),
                },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap_err();
        assert_eq!(err.code, "provider_unavailable");

        let err = env
            .api
            .post(
                "/origin/work/import",
                &WorkImportReq { provider: "vocadb".to_string(), external_id: "9503".to_string() },
            )
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap_err();
        assert_eq!(err.code, "provider_unavailable");
    })
    .await;
}

#[tokio::test]
async fn test_merge_carries_verification_skips_canonical_aliases_and_edit_keeps_name_source() {
    with_test_environment(|mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        let user = with_new_random_test_user(&mut env).await;
        let contrib_tok = contributor.token.access_token.clone();

        // Free text makes an unverified work and artist.
        approve_free_text_song(
            &mut env,
            &user.token.access_token,
            &contrib_tok,
            0,
            "Merge Verify Title",
            Some("Merge Verify Artist"),
        )
        .await;
        env.api.set_token(contrib_tok.clone());
        let unverified: WorkCursorListResp = env
            .api
            .get_query(
                "/origin/work/list",
                &ContributorListReq { status: Some(STATUS_UNVERIFIED), cursor: None, limit: Some(50) },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let free_text_work = unverified
            .items
            .into_iter()
            .find(|w| w.canonical_title == "Merge Verify Title")
            .expect("free-text work");

        // A contributor's entry with the same title, one alias repeating it and one that does not.
        let manual: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/create",
                &WorkCreateReq {
                    canonical_title: "Merge Verify Title".to_string(),
                    default_locale: Some("ja".to_string()),
                    release_year: None,
                    reference_url: None,
                    names: vec![
                        NameInput { locale: Some("en".to_string()), name: "merge verify title".to_string(), is_primary: false },
                        NameInput { locale: Some("en".to_string()), name: "Merge Verify Alias".to_string(), is_primary: false },
                    ],
                    artist_ids: vec![],
                    artist_names: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();

        // Merging the verified entry into the unverified one verifies it and its artists.
        let merged: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/merge",
                &WorkMergeReq { source_id: manual.work.id, target_id: free_text_work.id },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(merged.work.id, free_text_work.id);
        assert_eq!(merged.work.status, STATUS_VERIFIED);
        assert!(!merged.work.artists.is_empty());
        assert!(merged.work.artists.iter().all(|a| a.status == STATUS_VERIFIED), "{:?}", merged.work.artists);
        // Names that only repeat the target's own title are not added as aliases.
        assert!(
            merged.names.iter().all(|n| n.name.to_lowercase() != "merge verify title"),
            "{:?}",
            merged.names
        );
        assert!(merged.names.iter().any(|n| n.name == "Merge Verify Alias" && n.source == "manual"));

        // An edit that sends the names back keeps their source; a new name is the contributor's.
        let mut names: Vec<NameInput> = merged
            .names
            .iter()
            .map(|n| NameInput { locale: n.locale.clone(), name: n.name.clone(), is_primary: n.is_primary })
            .collect();
        names.push(NameInput { locale: None, name: "Merge Verify New".to_string(), is_primary: false });
        let updated: OriginWorkDetail = env
            .api
            .post(
                "/origin/work/update",
                &WorkUpdateReq {
                    id: merged.work.id,
                    canonical_title: merged.work.canonical_title.clone(),
                    default_locale: merged.default_locale.clone(),
                    release_year: None,
                    reference_url: None,
                    names: Some(names),
                    artist_ids: None,
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(updated.names.iter().any(|n| n.name == "Merge Verify Alias" && n.source == "manual"), "{:?}", updated.names);
        assert!(updated.names.iter().any(|n| n.name == "Merge Verify New" && n.source == "contributor"));

        // Same for artists: a verified namesake merged into a free-text artist.
        let user2 = with_new_random_test_user(&mut env).await;
        approve_free_text_song(
            &mut env,
            &user2.token.access_token,
            &contrib_tok,
            0,
            "Merge Verify Other Title",
            Some("Merge Verify Artist Two"),
        )
        .await;
        env.api.set_token(contrib_tok.clone());
        let unverified_artists: ArtistCursorListResp = env
            .api
            .get_query(
                "/origin/artist/list",
                &ContributorListReq { status: Some(STATUS_UNVERIFIED), cursor: None, limit: Some(50) },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let free_text_artist = unverified_artists
            .items
            .into_iter()
            .find(|a| a.canonical_name == "Merge Verify Artist Two")
            .expect("free-text artist");
        let manual_artist: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/create",
                &ArtistCreateReq {
                    canonical_name: "Merge Verify Artist Two".to_string(),
                    default_locale: None,
                    names: vec![],
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        let merged_artist: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/merge",
                &ArtistMergeReq { source_id: manual_artist.artist.id, target_id: free_text_artist.id },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(merged_artist.artist.id, free_text_artist.id);
        assert_eq!(merged_artist.artist.status, STATUS_VERIFIED);
        assert!(merged_artist.names.is_empty(), "{:?}", merged_artist.names);
    })
    .await;
}

async fn search_mb_artists(env: &common::TestEnvironment, q: &str) -> ExternalArtistSearchResp {
    let req = ExternalSearchReq { provider: "musicbrainz".to_string(), q: q.to_string(), limit: None };
    env.api.get_query("/origin/external/search_artists", &req).await.parse_resp().await.unwrap()
}

#[tokio::test]
async fn test_link_external_artist_adds_ids_and_names_and_rejects_conflict() {
    let (mock_base, _mock_handle) = spawn_mock_external_server().await;
    with_test_environment_with(mock_test_options(&mock_base), |mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        let contributor = with_test_contributor_user(&mut env).await;
        let user_tok = user.token.access_token.clone();
        let contrib_tok = contributor.token.access_token.clone();

        // Two legacy songs leave two unverified artists with typed names and no external IDs.
        let song_a = approve_legacy_song(&mut env, &contrib_tok, "Artist Link Song A", Some("黑兔")).await;
        let artist_a = get_work(&env, song_origin_work_id(&env, song_a).await.unwrap()).await.work.artists[0].id;
        let song_b = approve_legacy_song(&mut env, &contrib_tok, "Artist Link Song B", Some("Someone Typed")).await;
        let artist_b = get_work(&env, song_origin_work_id(&env, song_b).await.unwrap()).await.work.artists[0].id;
        assert_eq!(get_artist(&env, artist_a).await.artist.status, STATUS_UNVERIFIED);

        env.api.set_token(contrib_tok.clone());
        let found = search_mb_artists(&env, "黒うさP").await;
        assert_eq!(found.items.len(), 2);
        assert_eq!(found.items[0].external_id, "art-mb-1");
        assert_eq!(found.items[0].disambiguation.as_deref(), Some("VOCALOID producer"));
        assert_eq!(found.items[0].artist_type.as_deref(), Some("Person"));
        assert_eq!(found.items[0].country.as_deref(), Some("JP"));
        assert_eq!(found.items[0].local_artist_id, None);
        // An empty note is dropped
        assert_eq!(found.items[1].disambiguation, None);

        let link = |artist_id: OriginArtistId, provider: &str, external_id: &str| ArtistLinkExternalReq {
            artist_id,
            provider: provider.to_string(),
            external_id: external_id.to_string(),
        };

        // Contributor only
        env.api.set_token(user_tok.clone());
        assert_is_err(env.api.post("/origin/artist/link_external", &link(artist_a, "musicbrainz", "art-mb-1")).await).await;

        env.api.set_token(contrib_tok.clone());
        let linked: OriginArtistDetail = env
            .api
            .post("/origin/artist/link_external", &link(artist_a, "musicbrainz", "art-mb-1"))
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(linked.artist.id, artist_a);
        // The unverified artist takes the external name and is vouched for; the typed name stays as an alias.
        assert_eq!(linked.artist.canonical_name, "黒うさP");
        assert_eq!(linked.artist.status, STATUS_VERIFIED);
        assert!(linked.names.iter().any(|n| n.name == "黑兔"));
        assert!(linked.names.iter().any(|n| n.name == "Kurousa-P"));

        // The search now points at the local artist.
        assert_eq!(search_mb_artists(&env, "黒うさP").await.items[0].local_artist_id, Some(artist_a));

        // Linking it again is a no-op.
        let detail_again: OriginArtistDetail = env
            .api
            .post("/origin/artist/link_external", &link(artist_a, "musicbrainz", "art-mb-1"))
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(detail_again.artist.id, artist_a);

        // The same external artist can't go to another artist: merge them instead.
        let conflict = env
            .api
            .post("/origin/artist/link_external", &link(artist_b, "musicbrainz", "art-mb-1"))
            .await
            .parse_resp::<OriginArtistDetail>()
            .await
            .unwrap_err();
        assert_eq!(conflict.code, "external_id_conflict");
        assert_eq!(get_artist(&env, artist_b).await.artist.canonical_name, "Someone Typed");

        // Unknown external artists are not found.
        let missing = env
            .api
            .post("/origin/artist/link_external", &link(artist_b, "vocadb", "999999"))
            .await
            .parse_resp::<OriginArtistDetail>()
            .await
            .unwrap_err();
        assert_eq!(missing.code, "not_found");

        // The Wikidata avatar follows in the background, as on import.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if get_artist(&env, artist_a).await.artist.avatar_url.is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "Timed out waiting for the Wikidata avatar");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
}

#[tokio::test]
async fn test_link_external_artist_keeps_a_verified_name() {
    let (mock_base, _mock_handle) = spawn_mock_external_server().await;
    with_test_environment_with(mock_test_options(&mock_base), |mut env| async move {
        let contributor = with_test_contributor_user(&mut env).await;
        env.api.set_token(contributor.token.access_token.clone());

        let created: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/create",
                &ArtistCreateReq { canonical_name: "supercell ryo".to_string(), default_locale: None, names: vec![] },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(created.artist.status, STATUS_VERIFIED);

        let found: ExternalArtistSearchResp = env
            .api
            .get_query(
                "/origin/external/search_artists",
                &ExternalSearchReq { provider: "vocadb".to_string(), q: "ryo".to_string(), limit: Some(5) },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        assert_eq!(found.items[0].external_id, "2001");
        assert_eq!(found.items[0].disambiguation.as_deref(), Some("supercell"));
        assert_eq!(found.items[0].artist_type.as_deref(), Some("Producer"));

        let linked: OriginArtistDetail = env
            .api
            .post(
                "/origin/artist/link_external",
                &ArtistLinkExternalReq {
                    artist_id: created.artist.id,
                    provider: "vocadb".to_string(),
                    external_id: "2001".to_string(),
                },
            )
            .await
            .parse_resp()
            .await
            .unwrap();
        // A verified artist keeps its name and gains the external one as an alias.
        assert_eq!(linked.artist.canonical_name, "supercell ryo");
        assert!(linked.names.iter().any(|n| n.name == "ryo"));

        // A work imported from VocaDB with this artist now reuses it.
        let work = import_work_as(&env, "vocadb", "1001").await;
        assert!(
            work.work.artists.iter().any(|a| a.id == created.artist.id),
            "{:?}",
            work.work.artists
        );
    })
    .await;
}

async fn preview_work(env: &common::TestEnvironment, provider: &str, external_id: &str) -> ExternalWorkPreview {
    let req = ExternalPreviewReq { provider: provider.to_string(), external_id: external_id.to_string() };
    match env.api.get_query("/origin/external/preview", &req).await.parse_resp().await.unwrap() {
        ExternalWorkPreviewResult::Preview { preview } => preview,
        other => panic!("expected a preview, got {other:?}"),
    }
}

#[tokio::test]
async fn test_external_preview_shows_details_without_writing() {
    let (mock_base, _mock_handle) = spawn_mock_external_server().await;
    with_test_environment_with(mock_test_options(&mock_base), |mut env| async move {
        let user = with_new_random_test_user(&mut env).await;
        env.api.set_token(user.token.access_token.clone());

        let preview = preview_work(&env, "vocadb", "5001").await;
        assert_eq!(preview.title, "プレビューソング");
        assert_eq!(preview.release_year, Some(2018));
        assert_eq!(preview.local_work_id, None);
        let details = &preview.details;
        assert_eq!(details.entry_type.as_deref(), Some("Original"));
        assert_eq!(details.length_seconds, Some(215));
        assert_eq!(details.date.as_deref(), Some("2018-03-09"));
        assert_eq!(details.links[0].kind, "entry");
        assert_eq!(details.links[0].url, "https://vocadb.net/S/5001");
        assert!(details.links.iter().any(|l| l.label == "YouTube · Original" && l.url == "https://www.youtube.com/watch?v=abc"));
        assert!(details.links.iter().any(|l| l.label == "Lyrics" && l.url == "https://example.com/preview-song"));
        let credits: Vec<(&str, Vec<&str>, bool)> = details
            .credits
            .iter()
            .map(|c| (c.name.as_str(), c.roles.iter().map(String::as_str).collect(), c.imported))
            .collect();
        assert_eq!(
            credits,
            vec![
                ("ryo", vec!["Producer"], true),
                ("初音ミク", vec!["Vocalist"], true),
                ("Some Mixer", vec!["Mixer", "Support"], false),
            ]
        );
        assert_eq!(details.credits[0].url.as_deref(), Some("https://vocadb.net/Ar/2001"));
        assert_eq!(details.credits[2].url, None);

        // Nothing was written.
        let found: WorkSearchResp = env
            .api
            .get_query("/origin/work/search", &SearchReq { q: "プレビューソング".to_string(), limit: None, offset: None })
            .await
            .parse_resp()
            .await
            .unwrap();
        assert!(found.items.is_empty(), "{:?}", found.items);

        // After an import, the preview points at the work and its artists.
        let work = env
            .api
            .post("/origin/work/import", &WorkImportReq { provider: "vocadb".to_string(), external_id: "5001".to_string() })
            .await
            .parse_resp::<WorkImportResult>()
            .await
            .unwrap()
            .imported();
        assert_eq!(work.work.artists.len(), 2);
        let again = preview_work(&env, "vocadb", "5001").await;
        assert_eq!(again.local_work_id, Some(work.work.id));
        let ryo = work.work.artists.iter().find(|a| a.canonical_name == "ryo").unwrap();
        assert_eq!(again.details.credits[0].local_artist_id, Some(ryo.id));

        // A cover: its producer and singer aren't imported, and it points at its original.
        let cover = preview_work(&env, "vocadb", "5002").await;
        assert_eq!(cover.details.entry_type.as_deref(), Some("Cover"));
        assert!(cover.details.links.iter().any(|l| l.kind == "original" && l.url == "https://vocadb.net/S/5001"));
        assert!(cover.details.credits.iter().all(|c| !c.imported), "{:?}", cover.details.credits);

        // An artist.
        let req = ExternalPreviewReq { provider: "vocadb".to_string(), external_id: "2001".to_string() };
        let artist: ExternalArtistPreview = env.api.get_query("/origin/external/preview_artist", &req).await.parse_resp().await.unwrap();
        assert_eq!(artist.name, "ryo");
        assert_eq!(artist.local_artist_id, Some(ryo.id));
        assert_eq!(artist.details.entry_type.as_deref(), Some("Producer"));
        assert_eq!(artist.details.picture_url.as_deref(), Some("https://static.vocadb.net/img/artist/mainThumb/2001.jpg"));
        assert_eq!(artist.details.links[0].url, "https://vocadb.net/Ar/2001");
        assert!(artist.details.links.iter().any(|l| l.label == "Wikidata"));

        let req = ExternalPreviewReq { provider: "musicbrainz".to_string(), external_id: "art-mb-1".to_string() };
        let mb_artist: ExternalArtistPreview = env.api.get_query("/origin/external/preview_artist", &req).await.parse_resp().await.unwrap();
        assert_eq!(mb_artist.details.links[0].url, "https://musicbrainz.org/artist/art-mb-1");

        // Unknown entries and providers.
        let req = ExternalPreviewReq { provider: "vocadb".to_string(), external_id: "999999".to_string() };
        assert_is_err(env.api.get_query("/origin/external/preview", &req).await).await;
        let req = ExternalPreviewReq { provider: "nope".to_string(), external_id: "1".to_string() };
        assert_is_err(env.api.get_query("/origin/external/preview", &req).await).await;
    })
    .await;
}
