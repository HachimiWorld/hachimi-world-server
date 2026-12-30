mod common;

use crate::common::auth::{with_new_random_test_user, with_test_contributor_user};
use crate::common::publish::{create_approved_song_with_audio, read_test_mp3, ApprovedSong};
use crate::common::{CommonParse, TestEnvironment};
use chrono::{Duration, Utc};
use common::with_test_environment;
use hachimi_world_server::db::song::{Song, SongDao, SongId};
use hachimi_world_server::db::song_audio_variant::{SongAudioVariant, SongAudioVariantDao};
use hachimi_world_server::db::song_transcode_queue::{SongTranscodeQueueDao, SongTranscodeTask};
use hachimi_world_server::db::CrudDao;
use hachimi_world_server::mig::song_audio_variant_backfill::{enqueue, list_missing};
use hachimi_world_server::service::audio_variant::{process_next, sync_song_tx};
use hachimi_world_server::service::song::{self, PublicSongDetail};
use hachimi_world_server::service::vrc::v2;
use serde::Serialize;

#[derive(Serialize)]
struct IdQuery {
    id: SongId,
}

fn read_test_flac() -> Vec<u8> {
    std::fs::read("tests/fixtures/test-flac.flac").unwrap()
}

/// Uploads, publishes and approves songs like the clients do.
async fn new_songs(env: &mut TestEnvironment, audio: Vec<u8>, count: usize) -> Vec<ApprovedSong> {
    let uploader = with_new_random_test_user(env).await;
    let contributor = with_test_contributor_user(env).await;
    let mut songs = vec![];
    for _ in 0..count {
        let (owner, reviewer) = (&uploader.token.access_token, &contributor.token.access_token);
        songs.push(create_approved_song_with_audio(env, owner, reviewer, "Variant", audio.clone()).await);
    }
    songs
}

async fn new_flac_song(env: &mut TestEnvironment) -> ApprovedSong {
    new_songs(env, read_test_flac(), 1).await.remove(0)
}

/// Gives the song another file, as an approved modification does. `queue` is false for songs from before
/// there were variants.
async fn set_file(env: &TestEnvironment, id: SongId, name: &str, bytes: Vec<u8>, queue: bool) -> String {
    let url = env.file_host.upload(bytes.into(), &format!("songs/{name}")).await.unwrap().public_url;
    let mut tx = env.pool.begin().await.unwrap();
    let song = SongDao::get_by_id(&mut *tx, id).await.unwrap().unwrap();
    SongDao::update_by_id(&mut *tx, &Song { file_url: url.clone(), ..song }).await.unwrap();
    if queue {
        sync_song_tx(&mut tx, id, &url, Utc::now()).await.unwrap();
    }
    tx.commit().await.unwrap();
    url
}

async fn variants(env: &TestEnvironment) -> Vec<SongAudioVariant> {
    SongAudioVariantDao::list(&env.pool).await.unwrap()
}

async fn queue(env: &TestEnvironment) -> Vec<SongTranscodeTask> {
    SongTranscodeQueueDao::list(&env.pool).await.unwrap()
}

async fn detail(env: &TestEnvironment, song: &ApprovedSong) -> PublicSongDetail {
    song::clear_detail_cache(env.redis.clone(), song.id, &song.jmid).await;
    env.api.get_query("/song/detail_by_id", &IdQuery { id: song.id }).await.parse_resp().await.unwrap()
}

async fn claim(env: &TestEnvironment) -> Option<SongTranscodeTask> {
    let now = Utc::now();
    SongTranscodeQueueDao::claim(&env.pool, &["high"], now, now + Duration::minutes(15)).await.unwrap()
}

async fn make_due(env: &TestEnvironment) {
    sqlx::query("UPDATE song_transcode_queue SET available_time = now() - interval '1 second'").execute(&env.pool).await.unwrap();
}

#[tokio::test]
async fn test_a_published_mp3_needs_no_variant() {
    with_test_environment(|mut env| async move {
        let song = new_songs(&mut env, read_test_mp3(), 1).await.remove(0);
        assert!(queue(&env).await.is_empty() && variants(&env).await.is_empty());
        assert!(detail(&env, &song).await.audio_variants.is_empty());
        assert!(list_missing(&env.pool).await.unwrap().is_empty());
    }).await
}

#[tokio::test]
async fn test_a_flac_gets_an_mp3_that_clients_and_vrchat_use() {
    with_test_environment(|mut env| async move {
        let song = new_flac_song(&mut env).await;

        // Not yet made: VRChat can't play it
        assert!(detail(&env, &song).await.audio_variants.is_empty());
        assert!(v2::resolve_audio(&env.app_state, song.id).await.is_err());

        let done = process_next(&env.pool, env.file_host.as_ref()).await.unwrap().unwrap();
        assert!(done.is_ready && done.error.is_none());
        assert_eq!((done.song_id, done.display_id.as_str()), (song.id, song.jmid.as_str()));
        assert!(queue(&env).await.is_empty());
        assert!(process_next(&env.pool, env.file_host.as_ref()).await.unwrap().is_none());

        let data = detail(&env, &song).await;
        assert!(data.audio_url.ends_with(".flac"));
        let [ref high] = data.audio_variants[..] else { panic!("{:?}", data.audio_variants) };
        assert_eq!((high.quality.as_str(), high.bitrate_kbps), ("high", 320));
        assert!(high.url.ends_with(".mp3"));
        let key = env.file_host.key_from_public_url(&high.url).unwrap();
        let mp3 = env.file_host.download(&key).await.unwrap();
        assert_eq!(mp3.len() as i64, high.size_bytes);
        // 10 s at 320 kbit/s
        assert!((398_000..406_000).contains(&mp3.len()), "{} bytes", mp3.len());
        assert_eq!(v2::resolve_audio(&env.app_state, song.id).await.unwrap(), high.url);

        // The batch path assembles the same
        song::clear_detail_cache(env.redis.clone(), song.id, &song.jmid).await;
        let batch = song::get_public_detail_with_cache(env.redis.clone(), &env.pool, &[song.id]).await.unwrap();
        assert_eq!(batch[&song.id].audio_variants, data.audio_variants);

        // A modification that keeps the audio keeps the variant
        let before = variants(&env).await;
        let mut tx = env.pool.begin().await.unwrap();
        assert_eq!(sync_song_tx(&mut tx, song.id, &data.audio_url, Utc::now()).await.unwrap(), 0);
        tx.commit().await.unwrap();
        assert_eq!(variants(&env).await, before);
        assert!(queue(&env).await.is_empty());

        // An MP3 replaces the FLAC: the variant is gone
        let mp3 = set_file(&env, song.id, "b.mp3", read_test_mp3(), true).await;
        assert!(queue(&env).await.is_empty() && variants(&env).await.is_empty());
        assert_eq!(v2::resolve_audio(&env.app_state, song.id).await.unwrap(), mp3);
    }).await
}

#[tokio::test]
async fn test_replaced_audio_never_plays_the_old_variant() {
    with_test_environment(|mut env| async move {
        let song = new_flac_song(&mut env).await;

        process_next(&env.pool, env.file_host.as_ref()).await.unwrap().unwrap();
        assert_eq!(detail(&env, &song).await.audio_variants.len(), 1);

        // The old variant is gone at once, not only when the new one is ready
        let second = set_file(&env, song.id, "b.flac", read_test_flac(), true).await;
        assert!(variants(&env).await.is_empty());
        assert_eq!(queue(&env).await[0].source_url, second);
        assert!(v2::resolve_audio(&env.app_state, song.id).await.is_err());

        // Replaced by an old server, which knows nothing of variants: it is outdated, not used
        process_next(&env.pool, env.file_host.as_ref()).await.unwrap().unwrap();
        assert_eq!(detail(&env, &song).await.audio_variants.len(), 1);
        set_file(&env, song.id, "c.flac", read_test_flac(), false).await;
        assert!(detail(&env, &song).await.audio_variants.is_empty());
        assert!(v2::resolve_audio(&env.app_state, song.id).await.is_err());
        assert_eq!(list_missing(&env.pool).await.unwrap().len(), 1);
    }).await
}

#[tokio::test]
async fn test_failures_are_retried_later_and_given_up_at_last() {
    with_test_environment(|mut env| async move {
        let song = new_flac_song(&mut env).await;
        // Breaks off in the middle
        let half = read_test_flac()[..60_000].to_vec();
        set_file(&env, song.id, "a.flac", half, true).await;
        let done = process_next(&env.pool, env.file_host.as_ref()).await.unwrap().unwrap();
        assert!(!done.is_ready && done.error.is_some(), "{done:?}");
        // Not due yet
        assert!(process_next(&env.pool, env.file_host.as_ref()).await.unwrap().is_none());

        for attempt in 2..=5 {
            make_due(&env).await;
            process_next(&env.pool, env.file_host.as_ref()).await.unwrap().unwrap();
            let [ref row] = queue(&env).await[..] else { panic!() };
            assert_eq!((row.attempt_count, row.dead_time.is_some()), (attempt, attempt == 5));
            assert!(row.last_error.is_some());
        }
        make_due(&env).await;
        assert!(process_next(&env.pool, env.file_host.as_ref()).await.unwrap().is_none());

        // New audio gets new attempts
        set_file(&env, song.id, "b.flac", read_test_flac(), true).await;
        assert!(process_next(&env.pool, env.file_host.as_ref()).await.unwrap().unwrap().is_ready);
    }).await
}

#[tokio::test]
async fn test_a_worker_that_is_too_late_changes_nothing() {
    with_test_environment(|mut env| async move {
        new_flac_song(&mut env).await;

        // The first worker hangs until its claim is over, and a second one takes the task
        let mut slow = claim(&env).await.unwrap();
        assert!(claim(&env).await.is_none());
        make_due(&env).await;
        claim(&env).await.unwrap();
        let before = queue(&env).await;
        slow.dead_time = Some(Utc::now());
        assert!(!SongTranscodeQueueDao::update_claimed(&env.pool, &slow).await.unwrap());
        assert!(!SongTranscodeQueueDao::delete_claimed(&env.pool, &slow).await.unwrap());
        assert_eq!(queue(&env).await, before);
    }).await
}

#[tokio::test]
async fn test_audio_that_is_replaced_while_a_file_is_finished() {
    with_test_environment(|mut env| async move {
        let song = new_flac_song(&mut env).await;
        let second = env.file_host.upload(read_test_flac().into(), "songs/b.flac").await.unwrap().public_url;

        // An approval has the song locked, but has not yet come to the queue
        let mut tx = env.pool.begin().await.unwrap();
        let row = SongDao::get_by_id_for_update(&mut *tx, song.id).await.unwrap().unwrap();
        let worker = tokio::spawn({
            let (pool, file_host) = (env.pool.clone(), env.file_host.clone());
            async move { process_next(&pool, file_host.as_ref()).await }
        });
        // The worker has made its file and waits for the song
        for i in 0.. {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'"
            ).fetch_one(&env.pool).await.unwrap();
            if waiting > 0 { break; }
            assert!(i < 600 && !worker.is_finished(), "The worker doesn't wait for the song");
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        SongDao::update_by_id(&mut *tx, &Song { file_url: second.clone(), ..row }).await.unwrap();
        assert_eq!(sync_song_tx(&mut tx, song.id, &second, Utc::now()).await.unwrap(), 1);
        tx.commit().await.unwrap();

        // Neither fails, and the file of the first audio is not used
        let done = worker.await.unwrap().unwrap().unwrap();
        assert!(!done.is_ready && done.error.is_none(), "{done:?}");
        assert!(variants(&env).await.is_empty());
        let [ref task] = queue(&env).await[..] else { panic!() };
        assert_eq!((task.source_url.as_str(), task.attempt_count), (second.as_str(), 0));
        assert!(process_next(&env.pool, env.file_host.as_ref()).await.unwrap().unwrap().is_ready);
        assert_eq!(variants(&env).await[0].source_url, second);
    }).await
}

#[tokio::test]
async fn test_a_quality_of_a_newer_server_is_left_alone() {
    with_test_environment(|mut env| async move {
        let song = new_songs(&mut env, read_test_mp3(), 1).await.remove(0);
        SongTranscodeQueueDao::upsert(&env.pool, song.id, "future", "a.mp3", Utc::now()).await.unwrap();
        assert!(process_next(&env.pool, env.file_host.as_ref()).await.unwrap().is_none());
        assert_eq!(queue(&env).await[0].attempt_count, 0);
    }).await
}

#[tokio::test]
async fn test_a_file_that_kills_the_server_is_given_up() {
    with_test_environment(|mut env| async move {
        new_flac_song(&mut env).await;
        for _ in 0..5 {
            make_due(&env).await;
            claim(&env).await.unwrap();
        }
        make_due(&env).await;
        let done = process_next(&env.pool, env.file_host.as_ref()).await.unwrap().unwrap();
        assert!(!done.is_ready);
        assert!(queue(&env).await[0].dead_time.is_some());
    }).await
}

#[tokio::test]
async fn test_a_task_of_a_deleted_song_is_dropped() {
    with_test_environment(|mut env| async move {
        let song = new_flac_song(&mut env).await;
        SongDao::delete_by_id(&env.pool, song.id).await.unwrap();
        let done = process_next(&env.pool, env.file_host.as_ref()).await.unwrap().unwrap();
        assert!(!done.is_ready && done.error.is_some());
        assert!(queue(&env).await.is_empty() && variants(&env).await.is_empty());
    }).await
}

#[tokio::test]
async fn test_backfill_makes_what_is_missing_once() {
    with_test_environment(|mut env| async move {
        let mut ids = vec![];
        for song in &new_songs(&mut env, read_test_mp3(), 3).await[1..] {
            set_file(&env, song.id, &format!("{}.flac", song.id), read_test_flac(), false).await;
            ids.push(song.id);
        }
        let missing: Vec<SongId> = list_missing(&env.pool).await.unwrap().iter().map(|x| x.id).collect();
        assert_eq!(missing.len(), 2);
        assert!(ids.iter().all(|x| missing.contains(x)));

        assert_eq!(enqueue(&env.pool, &missing).await.unwrap(), 2);
        // Stopped here and started again: nothing is queued twice
        assert!(list_missing(&env.pool).await.unwrap().is_empty());
        assert_eq!(enqueue(&env.pool, &missing).await.unwrap(), 0);
        for _ in 0..2 {
            assert!(process_next(&env.pool, env.file_host.as_ref()).await.unwrap().unwrap().is_ready);
        }
        assert_eq!(variants(&env).await.len(), 2);
        assert!(list_missing(&env.pool).await.unwrap().is_empty());
        assert!(process_next(&env.pool, env.file_host.as_ref()).await.unwrap().is_none());
    }).await
}
