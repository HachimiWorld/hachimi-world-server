# Changelog

## Unreleased

### New

- Audio variants: other encodings of a song's audio, made in the background from the uploaded file, which stays as it is. The only quality so far is `high`, a 320 kbit/s MP3 of every song that was uploaded as something else (FLAC, AAC); MP3s have none
  - Added `audio_variants` (`[{ quality, url, bitrate_kbps, size_bytes }]`, `@since 261230`) to `PublicSongDetail`. Clients must ignore unknown qualities. Empty in lists that also clear `audio_url`
  - Both generations of the VRChat gateway play the `high` variant of songs that are no MP3. Songs that were left out because VRChat can't be trusted with their format appear once their variant exists
  - New tables `song_audio_variants` (finished files) and `song_transcode_queue` (files still to be made). Tasks are written in the transaction that approves a song or a modification; one file is made at a time per server, with up to 5 attempts
  - After every old server is gone, run `mig_261230_backfill_song_audio_variants --apply` to queue the existing songs. The servers make the files
- VRChat gateway v2: more for worlds that show every song on a wall. Published worlds need no change
  - Two new values at the end of every song in `/vrc/v2/catalog`: `release_time` (unix seconds) and `tags` (names)
  - Songs that are marked as explicit are now in `/vrc/v2/catalog` and played by `/vrc/v2/audio`, also in published worlds. The catalog has their ids in `explicit`, so that a world can filter them. `hot` and `recent` still leave them out
  - `vrc/v2/cover-atlas/{index}.jpg` on the file host: 256 covers of 128 px on one 2048 x 2048 picture, song `id` on atlas `(id - 1) / 256` in cell `(id - 1) % 256`. An atlas is made again when one of its covers changes; the catalog has the rev of every atlas in `cover_atlas_revs`
- VRChat gateway v2 (`/vrc/v2/*`, `@since 261227`): songs are addressed by id instead of by shared, rotating slots, so an address always means the same song. The first generation is unchanged; published worlds use it.
  - `/vrc/v2/catalog` (GET): all playable songs as compact lists keyed by id, plus the order of the `hot` and `recent` lists (up to 50 ids). Rebuilt in the background once older than `vrc.v2_catalog_refresh_secs` (default 300)
  - `/vrc/v2/audio?id=` (GET): `302` to the audio file; `404` as soon as a song is hidden or private. Plays are recorded as `vrchat.song`; an unknown `world` is counted as `other` instead of being rejected
  - `vrc/v2/cover/{id}.jpg` on the file host: a copy of each song's JPEG cover, updated when the cover changes and deleted when the song is no longer public. Covers are named by song id, so servers with different databases must not share a bucket
- Added `is_creator` (`bool`, `@since 261218`) to `PublicUserProfile`, `CommentUser`, `MomentUser`, `MentionActor`, and `message_center::Liker`, true iff the user is not banned and currently has `creators.public_song_count > 0` (hydrated live in parallel without caching creator status in `user_profile:uid=*`)
- Embedded & auto-return CAPTCHA support (`/auth/captcha/*`)
  - `/auth/captcha/generate` (GET): now also returns `site_key` and `already_passed` (`@since 261217`) so Web clients can embed Turnstile inline and mock environments can skip redundant challenge dialogs
  - `/auth/captcha/status` (GET, `@since 261217`): polls `captcha_key` lifecycle status (`pending` | `passed` | `failed` | `expired`) for Desktop / external-browser fallback flows
  - `/auth/captcha` page supports `?embed=1&theme=dark|light`, Web `postMessage`, Android/iOS WebView bridges, and Desktop `127.0.0.1` loopback callbacks
- Recommended creators discovery endpoint backed by an explicit-column read-only DAO, a strategy-agnostic hourly Redis derived snapshot (`CreatorCatalogSnapshot`), pluggable `CreatorRecommendStrategy`, and real-time ban/hidden filtering
  - `/recommend/creators` (GET, optional login): `limit` (1..=30, default 8), `seed` (optional client refresh seed, up to 64 bytes). Admits every non-banned user with at least 1 public non-hidden song (`songs.uploader_uid`), excludes the signed-in viewer, gently downweights already-followed creators (0.65×), guarantees a first-screen slot for newcomers (first upload within 30 days, tagged `reason: "newcomer"`), and returns up to 3 representative songs per creator (`items`: `user`, `public_song_count`, `songs`, optional `reason`). Errors: `invalid_limit`, `invalid_seed`
  - `/play_history/touch` and `/play_history/touch_anonymous` now also accept `source: "home.creators"` (with optional `source_extra.profile_uid`) to attribute plays originating from the Home creator strip
- Daily active user (DAU) persistence and daily metrics rollup, aligned to `Asia/Shanghai` natural days
  - New tables `user_daily_activity` (per-user daily presence with `did_play`, closed `platform` set, and normalized `major.minor` `client_version` for `HachimiWorld-*` UAs) and `daily_metrics` (derived daily rollup of `dau`, `play_dau`, `anonymous_play_dau`, `new_users`, `total_plays`, `new_songs`, `new_comments`, `new_moments`, `platform_breakdown`, `version_breakdown`)
  - Signed-in activity is now tracked across all authenticated `/api/*` requests with L1 in-memory + L2 Redis deduplication (writing PostgreSQL before setting the Redis dedup marker) so each user writes to PostgreSQL at most once per day (plus one `did_play` upgrade on first play)
  - Background jobs: 60-second Redis HLL gauge poller (`daily_active_users`, `daily_active_user`, `daily_active_anonymous_user`, `daily_active_users_by_platform`) and daily `00:05 Asia/Shanghai` rollup job (plus startup catch-up for yesterday)
  - New Prometheus counters `http_business_errors_total{path,code}` (tracks HTTP 200 `WebError::Business` responses) and `client_requests_total{platform}` (strictly closed 7-value platform label)
  - `src/bin/mig_261217_backfill_daily_activity`: idempotently backfills historical `user_daily_activity` (from `song_plays`) and `daily_metrics`. Dry run by default; pass `--apply` to persist (optional `--from` / `--to` `YYYY-MM-DD`)
- Website 60-second preview playback tracking (`PlayChannel::WebPreview`)
  - `/song/preview_play` (POST, public): records an effective 60-second website preview play for a visible public song (`song_id`, optional closed `referrer_kind`: `search` | `bilibili` | `social` | `direct` | `other`; unknown/unrecognized values normalize to `other`, omitted leaves `source_extra` null, raw URLs are never stored). Writes `song_plays` as `web_preview.song_page`, deduplicates per IP + song for 5 minutes in an isolated `web_preview` cooldown scope without touching App's `dau_anonymous` HLL, returns `{ recorded }`, and exports `web_preview_plays_total` (`outcome`, `referrer_kind`)
- Async machine content checks for song publishing (`/publish/publish`), song edits (`/publish/modify`), and pending review edits (`/publish/review/modify`):
  - Adds 3 subjects: `song.metadata` (title, subtitle, description, tags, credits, links, free-text origins), `song.lyrics`, and `song.cover` (image). **Rolling deploy note**: as long as `content_check.policy_dir` defines `defaults.text` and `defaults.image`, roll out the new server binary *first* (new instances will use the defaults for the 3 new subjects) and only add per-subject entries such as `subjects.song.lyrics` *after* all older instances are retired, because older instances reject unknown subjects in `decision.yaml` on startup.
  - Check state is stored directly on `song_publishing_review` (`revision`, `check_status`, `check_data`). Submissions save immediately as `STATUS_PENDING` and are checked in the background via `Notify` wakeups, polling fallback, and `RedLock`. Flagged or failed checks stay in the manual review queue and never expose `blocked_by` or check status to ordinary authors.
  - Non-audio `TYPE_MODIFY` submissions on unhidden songs auto-approve atomically via `service::publish::approve_review` when all checks pass, sending the exact same approval notification and email as manual review so machine moderation stays transparent to authors.
  - Lyrics preprocessing strips `[mm:ss(.fff)]` and `<mm:ss(.fff)>` time tags while keeping header tags (`[ti:]`, `[ar:]`, `[al:]`, `[by:]`, `[tool:]`), skips blank/placeholder-only lyrics, checks lyrics up to `3,500` characters, and routes lyrics over `3,500` characters directly to manual review.
  - `/publish/review/page_contributor` (`content_check: PublishReviewContentCheckSummary`) and `/publish/review/detail` for contributors (`content_check: PublishReviewContentCheckDetail`) expose check status and flagged fields/reasons; author responses keep `content_check` omitted.
  - Emits Prometheus metrics `song_publish_check_settled_total` (`type`, `outcome`), `song_publish_check_pending`, and `song_publish_check_oldest_pending_seconds`.

### Changed

- Extended song sitemap generation (`src/service/sitemap.rs`) with Google Image Sitemap entries (`xmlns:image="http://www.google.com/schemas/sitemap-image/1.1"` and `<image:image><image:loc>...</image:loc></image:image>`): `SongDao::list_sitemap_entries` now selects `cover_art_url`, `.webp` covers are mapped to their companion `.webp.jpg` via `service::upload::derived_jpeg_key` (matching the website's `og:image`, `<img src>`, and JSON-LD `primaryImageOfPage`), XML text is escaped before writing, and `pages_changed_at` is bumped to `2026-12-27` so existing song pages are recrawled after deploying the website SEO updates.
- VRChat gateway: `GET /vrc/channel/list` now re-selects the `hot` and `recent` channels by itself once their list is older than `vrc.channel_auto_refresh_secs` (default 1800, `0` turns it off), so worlds no longer depend on visitors calling `/vrc/channel/refresh`. If the selection has not changed, the bank, `list_rev` and covers stay as they are. `recommend` is only replaced on request.
- Hardened verification-code email delivery and registration validation:
  - Verification-code emails now place the 6-digit code at the start of the subject (`{code} 是你的基米天堂验证码`), run SMTP via `spawn_blocking` with a 10-second timeout, and record `auth_email_send_duration_seconds` (`provider_bucket`, `outcome`) with explicit Prometheus buckets.
  - `POST /auth/send_email_code` trims and pre-validates email syntax, enforces atomic per-IP (10m) and per-email (24h) quotas via `EXPIRE ... NX`, persists the code before SMTP delivery, and rolls back the cooldown + code if SMTP returns an error.
  - `POST /auth/register/email`, `/auth/login/email`, and `/auth/reset_password` trim email/code inputs; registration runs format checks before touching CAPTCHA/OTP, preserves a solved CAPTCHA until user creation commits, and retries generated usernames on collision.
- Blocked disposable / temporary email domains (backed by the `disposable-emails` 72k-domain blocklist with subdomain walking and allowlist protection for mainstream providers) on `POST /auth/send_email_code` and `POST /auth/register/email`, returning error code `disposable_email`.
- `POST /auth/refresh_token` now updates non-empty `device_info` labels in place (trimmed and capped at 128 characters; blank values preserve the stored label) instead of rejecting with `inconsistent_device`, so client upgrades migrating to real device models never invalidate active sessions.
- Completed Step 2 of `creators` table materialization (requires Step 1 deployed on all running instances first):
  - Migration `20261218050000_materialize_creators_stats` (DDL only): drops `NOT NULL` on `creators.jmid_prefix`, adds derived creator statistics columns (`public_song_count`, `total_play_count`, `first_release_time`, `latest_release_time`, `stats_updated_at`), and upgrades `idx_creators_user_id` to a unique index for `ON CONFLICT (user_id)`.
  - `src/bin/mig_261218_backfill_creators_stats`: idempotently backfills legacy random-JMID uploaders (`jmid_prefix = NULL, active = false`) and initial derived statistics on `creators` (reads `db` from `$CONFIG_PATH`, dry run by default; pass `--apply` to persist).
  - Projected SQL `active` as `Creator.jmid_prefix_active` alongside derived stats fields, removed `CrudDao::update_by_id` on `CreatorDao` to prevent cross-domain overwrites, added atomic `claim_pending_jmid_prefix` and `release_pending_jmid_prefix` (preserving legacy creators' rows on rejection while cleaning up 0-song first-time applicants), and added batch/active creator query methods (`list_by_user_ids`, `list_active_public_creators`).
  - Hooked idempotent transactional `COUNT(*)` recomputation (`CreatorDao::recompute_song_stats_for_user`) into `service::publish::approve_review` (`TYPE_CREATE`) and `service::song::set_hidden` (covering both governance hide/restore and modify-approval restore), plus an hourly `pg_try_advisory_xact_lock`-guarded background reconciliation job (`service::creator::start_stats_reconcile_job`) that refreshes `total_play_count` from `song_plays`, self-heals drift while skipping unchanged rows, and exports `creators_stats_reconcile_runs_total` and explicit-bucket `creators_stats_reconcile_duration_seconds`.
- Prepared `creators.jmid_prefix` for rolling-deploy nullability (Step 1 of `creators` table materialization; no SQL schema migration yet): `Creator.jmid_prefix` is now decoded as `Option<String>` via `jmid_prefix as "jmid_prefix?"`, `/publish/jmid/{mine,get_next}` and `/publish/change_jmid` treat `NULL` prefixes as not yet specified, reserving a prefix updates an existing `NULL`-prefix row in place via `CreatorDao::reserve_jmid_prefix`, and approval activates via `CreatorDao::activate_jmid_prefix`. Deploy this binary to all instances before applying Step 2's `DROP NOT NULL` + backfill migration.
- Submitting `POST /publish/modify` on a song that already has a pending `TYPE_MODIFY` review now merges into that pending review in place (`revision += 1`, appends an `ACTION_MODIFY` history entry, resets `check_status = 'pending'`, and returns the reused `review_id`) instead of creating duplicate pending modify reviews.
- `POST /publish/review/modify` no longer sends immediate contributor reminder emails for potentially auto-approvable `TYPE_MODIFY` edits (non-audio, unhidden, content checks enabled), reducing email noise before auto-approval.
- Refactored `service::captcha` challenge state tracking to support status polling, retryable challenge attempts, atomic single-use consumption on login, and post-commit invalidation on registration/password reset.

### Fixed

- DAU Prometheus gauges and Redis HLL keys: switched natural-day cutover from UTC to `Asia/Shanghai`, added 35-day TTLs to all `dau*` HLL keys, and replaced write-only gauge updates with a 60-second poller so gauges reset at `00:00 Asia/Shanghai` and stay consistent across restarts and replicas
- Configured explicit Prometheus histogram buckets for all remaining histograms (`upload_image_duration_secs`, `avatar_processing_duration_secs`, `image_validation_duration_secs`, `image_scale_down_to_webp_duration_secs`, `song_cover_prepare_duration_secs`, `recommend_get_from_db_duration_seconds`, `recommend_random_get_from_db_duration_seconds`) so they export as combinable histograms instead of summaries, and replaced the raw URI fallback in `track_metrics` with `<unmatched>`
- Enabled `tracing-subscriber`'s `env-filter` (`RUST_LOG` now works, defaulting to `info`), added `method`, `client_platform`, and `uid` fields to `http_request` spans with `INFO`-level completion logs (excluding `/health`), and structured `WebError::Internal` error log fields

## 261216

### New

- `@` mentions in comments (songs, moments and posts) and moments, plus a dedicated mentions inbox in the message center
  - `/comment/create` and `/moment/create` accept an optional `mentions` list (`[{ uid, offset, length }]`, UTF-16 code units in the trimmed `content`). Limits: 5 distinct users / 10 spans per comment; 10 distinct users / 20 spans per moment. Invalid, overlapping or split-surrogate spans fail with `invalid_mentions`; exceeding the limits fails with `too_many_mentions`. Non-existent, banned or renamed targets are silently dropped at write time without failing the post. Both `CommentItem` and `MomentItem` now include `mentions` (`[{ uid, offset, length, username }]`, resolved to the target's current username). Mentions are stored as JSONB on `comments` / `moments` and recorded in the new `received_mentions` table only after content review publishes the item; replying to someone while also mentioning them deduplicates into the replies channel, and self-mentions are ignored. Deleting or hiding the source hides its mention inbox entries in the same transaction
  - `/message/summary` now returns `mention_unread` and `mention_read_time` (and folds `mention_unread` into `total_unread`); `/message/mark_read` accepts `channel: "mention"`
  - `/message/received_mentions` (GET, login): opaque cursor pagination (`cursor`, `limit` 1..=50, default 20). Response: `items` (`id`, `create_time`, `actor`, `source` tagged by `kind`: `comment` or `moment`), `next_cursor` (null when there is no more). Errors: `invalid_cursor`
- Fine-grained playback source tracking on `song_plays` (`source_type` namespaced as `<channel>.<scene>` plus compact `source_extra` JSONB) and a shared `service::song_play::record_play` helper for internal callers (VRChat gateway, FM radio, web preview) with configurable cooldown scopes
  - `/play_history/touch` and `/play_history/touch_anonymous` (POST): accept optional `source` (within the `app` namespace, e.g. `home.recommend`, `home.hot_weekly`, `home.recent`, `category`, `search`, `playlist`, `queue`, `share`, `recent_play`, `likes`, `user_space`, `moment`, `comment`, `origin`; omitted or unrecognized values fall back to `app.unknown`) and optional `source_extra` (`playlist_id`, `tag_id`, `profile_uid`, `moment_id`, `origin_work_id`, `trigger`: `manual` | `auto`)
- Linking an origin artist to a MusicBrainz or VocaDB artist, as works already can
  - `/origin/external/search_artists` (GET, login): `provider`, `q`, `limit` (1..=25, default 10), the same as `/origin/external/search`. Response: `items`, each `provider`, `external_id`, `name`, `disambiguation` (MusicBrainz's note telling namesakes apart, or VocaDB's other names), `artist_type` (the provider's own kind, such as `Person`, `Group` or `Producer`), `country` (MusicBrainz only), `local_artist_id` (the artist that already has it, or null). Errors: `invalid_input`, `provider_not_found`, `provider_unavailable`
  - `/origin/artist/link_external` (POST, contributor): `artist_id`, `provider`, `external_id`. Adds the external artist's IDs (including its Wikidata QID) and names to the artist. An unverified artist takes the external name, keeps the typed one as an alias, and becomes verified; a verified one keeps its name. Wikidata labels and an avatar the artist lacks follow in the background, as on import. Response: the artist's detail. Errors: `external_id_conflict` (another artist already has one of those IDs; merge the two instead), `not_found`, `invalid_input`, `provider_not_found`, `provider_unavailable`
- Previewing an external entry before linking or importing it. Nothing is written. What was fetched is kept for 10 minutes, and linking or importing the same entry in that time reuses it instead of fetching again
  - `/origin/external/preview` (GET, login): `provider`, `external_id` (as a search returned it). Response, tagged by `type`: `choose_works` with `choices` (as `/origin/work/import`), or `preview` with `preview`:
    - `provider`, `external_id`, `title`, `names` (`locale`, `name`), `release_year`, `reference_url`
    - `external_ids` (`provider`, `external_id`): the IDs an import adds
    - `local_work_id`: the work that already has one of them, or null
    - `details`:
      - `links` (`kind`, `label`, `url`), the entry's own page first. `kind` is `entry`, `work` or `recording` (MusicBrainz), `original` (the original of a VocaDB derivative), or `web` (a link the provider lists)
      - `disambiguation`
      - `entry_type`: the provider's own name for the kind of entry, such as `Song`, `Original`, `Cover` or `Person`
      - `length_seconds`
      - `date`: as the provider gives it, possibly partial
      - `facts` (`key`, `value`). Keys: `recording`, `cover_recording`, `language`, `iswc`, `isrc`, `country`, `area`, `gender`, `end_date`
      - `credits` (`name`, `roles`, `imported`, `url`, `local_artist_id`): everyone the entry credits. `imported` is false for those an import leaves out, such as supporting credits or a cover's performers
      - `picture_url`: VocaDB artists only
    - Errors: `not_found`, `invalid_input`, `provider_not_found`, `provider_unavailable`
  - `/origin/external/preview_artist` (GET, login): the same for an artist from `/origin/external/search_artists`. Response: `provider`, `external_id`, `name`, `names`, `external_ids`, `local_artist_id`, `details`


### Changed

- The notification and email for a song's first approval now use one of eight celebratory messages (喜报, 入藏证书, 贺电 and others) instead of a plain "作品已通过审核". The choice follows the review ID, so the notification and the email match. The email subject stays plain ("您的作品《…》已收录") so it isn't taken for marketing; the message's title heads the body. The reviewer's comment is labelled 附言 there instead of 审核留言. Rejections and modification results are unchanged
- A work imported or linked from a MusicBrainz recording now keeps that recording's performers after the work's composers and lyricists, when the recording is an original performance. Before, a work with known creators listed only them, so a song like 華爛漫 -Flowers- showed its composer jun but not TЁЯRA. A cover's performers are still never attributed to the work. Existing works keep their artists until they are linked again
- `/origin/external/search` with `musicbrainz` now searches the way the MusicBrainz website does (its `dismax` mode), so its results match what the website shows. Before, every word had to appear in the title or the credit as written, so "明日方舟 Little Wish 塞壬唱片" found nothing: the recording credits "Monster Siren Records, Sincere & WS Music" rather than the artist's name 塞壬唱片, and 明日方舟 is on none of its fields. Words that are on none of a recording's fields now only lower its rank. Search results cached by the old query are no longer used

### Fixed

- `service::song_play::set_plays_cache` wrote play counts to `song:likes:{id}` instead of `song:plays:{id}`, which missed the play-count cache and could overwrite the likes cache
- Origin artists never got their avatar from Wikidata: every Wikimedia Commons lookup failed to decode, because Commons sends one metadata value as a number. Enrichment now reads it, and fetches a 500 px thumbnail instead of the original image. Enrichment runs only once per Wikidata QID, so existing artists need `mig_261207_backfill_origin_artist_avatars` (dry run by default, `--apply` to store; reads `db`, `s3` and `origin.user_agent`) after deploying
- Importing from MusicBrainz failed with `provider_unavailable` whenever one lookup got a 503 or timed out. Every MusicBrainz request, lookups included, now retries a 503 or a timeout twice (after 1.5 s and 3 s) instead of only search retrying a 503 once

## 261206

### New

- Changing the account email, under `/auth/email`. All endpoints except `/revert_change` require login. Two ways:
  - With a code from the current email and one from the new email, applied at once. The current email gets a notice
  - For users who can't read their current email any more: with the password and a code from the new email, applied after 7 days. The current email gets 3 reminders (at once, after 3 days and after 6 days) with a link that cancels the change. Once applied it gets a notice with a link that undoes it for 30 days. Following either link sets a new password and logs out every device. Allowed once in 30 days, one at a time; a background job applies due changes every minute
  - `/auth/email/info` (GET): `email`, `pending` (`new_email`, `effective_time`, `create_time`, or null), `next_request_time` (when a change without the current email can be requested again, or null)
  - `/auth/email/send_old_code` (POST): sends a code to the current email. Errors with `too_many_requests`
  - `/auth/email/send_new_code` (POST): body `new_email`. Sending is limited to once a minute per user. Errors: `invalid_email`, `same_email`, `email_existed`, `too_many_requests`
  - `/auth/email/change` (POST): `new_email`, `old_code`, `new_code`. Errors: the ones above, `invalid_old_code`, `invalid_new_code`. Cancels a pending change
  - `/auth/email/request_change` (POST): `new_email`, `new_code`, `password`. Response: the pending change. Errors: the ones above, `pending_exists`, `too_frequent`, `password_not_match`, `too_many_attempts` (5 wrong passwords in an hour), `invalid_new_code`
  - `/auth/email/cancel_change` (POST): cancels the pending change, if any
  - `/auth/email/revert_change` (POST, no login): `token` (from the link), `new_password`. Errors: `invalid_password`, `invalid_token` (unknown, used or expired), `old_email_taken`
  - The link is the new optional config `account.email_change_revert_url` followed by the token. Defaults to `https://hachimi.world/account/revert-email/?token=`
  - Changes are kept in the new `email_change_requests` table
- Moments: short posts any logged-in user who isn't banned can write, under `/moment`, and the square, under `/feed`
  - `/moment/upload_image` (POST, multipart, the file as the only field): PNG, JPEG, WebP, AVIF or GIF (first frame only), up to 8 MB. Stored as WebP at most 2048 on the long side, with a thumbnail at most 480. Response: `image_id` (post it within an hour), `url`, `thumb_url`, `width`, `height`. Checked as `moment.image` on upload: errors with `image_rejected` if blocked; one that can't be checked is kept and checked again with the moment. Up to 30 image checks an hour per user, then `rate_limited`. Other errors: `image_too_large`, `invalid_image`, `user_banned`
  - `/moment/create` (POST): `content` (up to 500 characters, may be empty), `image_ids` (up to 9), `attachments` (`[{ type, data }]`; for now up to 1, `song` or `playlist` with `data` `{ "id": <id> }`; the playlist must be public). At least one of the three. Response: `moment`, or null if it waits for content checks; if it's blocked then, its author gets a `moment.rejected` notification. Two a minute and 50 a day per user. Errors: `moment_empty`, `content_too_long`, `too_many_images`, `too_many_attachments`, `image_not_found`, `unknown_attachment`, `invalid_attachment`, `moment_rejected`, `rate_limited`, `user_banned`
  - `/moment/delete` (POST): `moment_id`, the user's own. `/moment/like`, `/moment/unlike` (POST): `moment_id`
  - `/moment/detail` (GET): `moment_id`. `/moment/list_by_user` (GET): `user_id`, `cursor` (`next_cursor` of the previous page), `limit` (1..=50). Response: `items`, `next_cursor` (null when there's no more). Errors with `invalid_cursor`. Hidden moments are shown only to their authors
  - A moment: `id`, `author` (`uid`, `username`, `avatar_url`), `content`, `images` (`url`, `thumb_url`, `width`, `height`), `attachments` (`type`, `data`: a song's public detail, a playlist's metadata, or null when it can't be seen any more), `like_count`, `liked`, `comment_count`, `is_hidden`, `create_time`
  - `/feed/square` (GET): everyone's moments, newest first, leaving out banned users'. Query: `cursor` (`next_cursor` of the previous page), `limit` (1..=50). Response: `items` (`{ time, kind, data }`, where `kind` says what `data` is; only `moment` for now, skip kinds you don't know), `next_cursor`
  - Comments on moments: `target_type` `moment` in `/comment/*`, checked as `moment.comment`
  - Reports on moments: `target_type` `moment`, with the content actions `hide` and `restore`. `UgcPreview` has the new type `moment` (`id`, `content`, `image_thumb_urls`)
  - Notification intents: `moment.view` (`moment_id`), `moment.comment.view` (`moment_id`, `comment_id`)
  - New content check subjects `moment.text`, `moment.image` and `moment.comment`. Without their own policies they use `default.text` and `default.image`
  - Kept in the new `moments` and `moment_likes` tables
- Origin database: originals and their artists as entries of their own, under `/origin`, so derivatives point at one shared original instead of free text
  - Entries have a status: `0` unverified (made from typed text), `1` verified, `2` merged (redirects to `merged_into_id`; reads of a merged ID return the target). Names are kept in every language with aliases; display names prefer zh-CN
  - Reading (login optional): `/work/search`, `/artist/search` (Meilisearch, across languages and aliases; unverified entries with no public song are left out), `/work/detail`, `/work/list_songs`, `/artist/detail`, `/artist/list_works`, `/artist/list_songs`
  - External sources (login required): `/external/providers`, `/external/search` (`provider` `musicbrainz` or `vocadb`, `q`, `limit`; each item has `local_work_id` when already imported, and `disambiguation`, the provider's note such as "live"), `/work/import` (`provider`, `external_id`; idempotent across sources through shared external IDs; returns `{type: "imported", work}`, or `{type: "choose_works", choices}` when a MusicBrainz recording is linked to several works, such as a medley: nothing is written, and the client imports the chosen `work:<mbid>` entries one by one; `/work/link_external` answers the same way). Re-importing an entry already stored changes nothing. When a Wikidata ID first comes to an artist, its Wikidata labels and a freely licensed avatar from Wikimedia Commons are added in the background, once: later imports don't bring back labels or an avatar a contributor removed. Errors: `provider_unavailable`, `provider_not_found`, `not_found`
  - Contributors: `/work/list`, `/artist/list` (`status`, most songs first, with a cursor), `/work/create`, `/artist/create`, `/work/update`, `/artist/update`, `/work/verify`, `/artist/verify`, `/work/merge`, `/artist/merge`, `/work/link_external` (`work_id`, `provider`, `external_id`; an unverified work takes the external title and artists, keeping the old title as an alias when it differs; a verified one only gains what it lacks; errors with `external_id_conflict` when the entry belongs to another work). An unverified artist left with no work, external ID or merged artist by an update or link is deleted. Merging a verified entry into an unverified one verifies it (and, for works, its artists). Names sent back unchanged by an update keep their source. Two primary names for one locale are `invalid_input`
  - Publishing: `CreationTypeInfo.origin_work_id`, and `origin_infos` for more than one original (supersedes `origin_info` when non-empty). Typed text that matches an existing entry is bound at submit time; on approval the rest creates unverified entries. Typed text is cleaned first: marks wrapping the whole title (《》, 「」, quotes and the like) come off, and an artist that only says there is none (`N/A`, `未知`, `-`) counts as no artist. What the song shows stays as typed. Song detail and the songs index gain `origin_work_id` / `origin_work` and the originals' names in every language
  - Kept in the new tables `origin_works`, `origin_artists` and their `_names`, `_external_ids` and `origin_work_artists`; `song_count` on both is derived. New Meilisearch indexes `origin_works` and `origin_artists`, filled on start when empty
  - New config section `origin`. `origin.user_agent` is required and has no default: the server won't start without it. MusicBrainz, VocaDB and Wikimedia identify clients by it, so use your own name and a way to reach you. Optional: `musicbrainz_enabled`, `vocadb_enabled`, `wikidata_avatar_enabled` (default true), `musicbrainz_min_interval_ms` (1050), `vocadb_min_interval_ms` (250); see `config-example.yaml`
  - `src/bin/mig_backfill_origin_works`: binds existing public derivatives' typed originals to entries. Dry run by default, `--apply` to commit. Each cluster commits on its own under the shared origin lock, so the site keeps running; a run that stops halfway is finished by running it again. Cleans the text the same way; rows whose artist is missing or a placeholder are skipped

### Changes

- Playlists come back in a fixed order. Before, it changed from request to request in `/playlist/favorite/page` (now newest favorite first), `/playlist/list_public_by_user` (now newest playlist first, as `/playlist/list` already was) and `/playlist/search` (now as `sort_by` asks, or by relevance)
- `comments.id` is `GENERATED ALWAYS`. Deploy only once every instance runs the previous release, which stopped inserting comment ids itself
- `content_checks.target_id` and `content_reviews.target_id` are written as null, not 0, for content not saved yet, and the 0s left are turned into null. Deploy only once every instance runs the previous release, which reads null
- Built with Rust 1.99.1 (was 1.96.0)
- PostgreSQL 17.11 instead of 17.6. A minor release: change the image tag and restart, the data directory is used as is
- Meilisearch 1.56 instead of 1.32. Its data directory can't be opened by the new version as is. Either start it on an empty volume, and the server rebuilds the songs, users and playlists indexes from Postgres on its next start, or start it once with `--upgrade-db` after taking a snapshot
- Valkey 9.1 instead of Redis 8.4, with no code or config change (`redis.address` stays the same; keep the compose service name, or point it at the new one). Valkey can't read Redis 8's data files, so start it on an empty volume. Only caches, locks and short-lived state are lost: codes being sent and uploads in progress have to be redone, and the day's DAU count starts over
- Comments get their id from the database when saved, not before their content check. `content_checks.target_id` and `content_reviews.target_id` are nullable: empty until the content is saved, and for good if it's blocked. This release still writes 0 for empty, as older instances can't read null; the next one writes null and turns the 0s into null. Comments queued by older instances are still published, with a new id. Deploying while older instances still run is safe; the next release makes `comments.id` `GENERATED ALWAYS`, so deploy this one fully first

## 261031

### New

- Daily sitemap generation, enabled by the new optional `sitemap` config (`site_url`, `path_secret`, `trigger_token`). Uploads `sitemap/<path_secret>/index.xml` and `songs-<n>.xml` to s3; hachimi.world serves them under `/sitemap/<path_secret>/`.
- `/sitemap/generate` (POST)
  - Generates and uploads the sitemaps now; returns the generation record (`status` is `failure` if it failed). Errors with `generation_running` if one is in progress
  - Requires `Authorization: Bearer <sitemap.trigger_token>`
- `/sitemap/generation/list` (GET)
  - Generation records, scheduled and manual, most recent first. Query: `page_index`, `page_size` (1..=50). Response: `data`, `page_index`, `page_size`, `total`
  - Requires `Authorization: Bearer <sitemap.trigger_token>`
- System notifications. Producers call `service::notification::send_notification` inside their own transaction. Notifications older than 180 days are hidden and deleted hourly. All endpoints require login, and `notification_id` is a UUIDv7 string
  - Notification fields: `notification_id`, `type`, `title`, `body`, `content_intent` (`{ action, data }` or null), `read_time` (null if unread), `create_time`
  - `/notification/list` (GET): newest first. Query: `before_id` (last id of the previous page), `limit` (1..=50, default 20). Response: `items`, `has_more`
  - `/notification/detail` (GET): query `notification_id`. Doesn't mark it read
  - `/notification/unread_count` (GET): `unread_count`
  - `/notification/mark_read` (POST): body `notification_id`. Response: `notification_id`, `read_time` (the first read time), `unread_count`
  - `/notification/mark_all_read` (POST): response `marked_count`, `unread_count`
  - Errors: `invalid_notification_id`, `notification_unavailable` (not yours, doesn't exist or expired)
- Message center for received likes and new followers. Each keeps one read time per user and kind; opening it marks everything up to now read. Before the first read, the last 30 days count as unread. All endpoints require login
  - `/message/summary` (GET): `total_unread`, `system_unread`, `like_unread`, `follow_unread`, `like_read_time`, `follow_read_time`
  - `/message/mark_read` (POST): body `channel` (`like` or `follow`). Response: `read_time`. Errors with `invalid_channel`
  - `/message/received_likes` (GET): the user's songs liked by others, most recently liked first, with `like_count`, `latest_like_time` and up to 3 `latest_likers`. Query: `before_time` and `before_song_id` (from the previous page's last item), `limit` (1..=50, default 20). Response: `items`, `has_more`. Errors with `invalid_cursor`
- Song comments, two levels deep: comments on a song, and replies under them (a reply to a reply stays under the same top-level comment and names who it replies to). Up to 500 characters each, and up to 30 comments per user per hour. A hidden song's comments are only visible to its uploader
  - `/comment/list` (GET): top-level comments on a song by time, each with its first 3 replies and `reply_count` (visible replies). Query: `target_type` (`song`), `target_id` (the song id), `order` (`newest`, the default, or `oldest`), `after_time` and `after_comment_id` (from the previous page's last thread), `limit` (1..=50, default 20). Response: `total` (visible comments and replies), `threads`, `has_more`. Errors: `invalid_order`, `invalid_cursor`. Comments hidden by a report are hidden from their author too. A deleted or hidden comment that still has visible replies shows with `removed: true` and no content
  - `/comment/hot` (GET): the most liked top-level comments on a song, for showing above the rest: up to 10 with at least 3 likes each, most liked first, in the same shape. Query: `target_type`, `target_id`. Response: `threads`. They also appear in `/comment/list`
  - `/comment/replies` (GET): replies under a top-level comment, oldest first. Query: `root_id`, `page_index`, `page_size`. Response: `total`, `replies`
  - `/comment/create` (POST, login): `target_type`, `target_id`, `content`, `reply_to_id` (optional). Response: `comment`, or null when the content check failed and it waits to be checked again, seen by no one, its author included, until it passes. Errors: `invalid_target_type`, `target_not_found`, `comment_not_found`, `comment_empty`, `comment_too_long`, `comment_rejected`, `rate_limited`, `user_banned`
  - `/comment/delete` (POST, login): `comment_id`. For the comment's author or the song's uploader. Errors: `comment_not_found`, `permission_denied`
  - `/comment/like`, `/comment/unlike` (POST, login): `comment_id`
  - Comments are checked like bios, under the subject `song.comment`; without its own policy it uses the text default. A blocked comment isn't saved, and blocked attempts count toward the hourly limit. A comment whose check fails waits in `content_reviews`, kept whole in `payload`, and is checked again by a background worker after 1, 5, 15 and 30 minutes, then hourly. It's saved to `comments` with its id and time once it passes, and dropped if blocked; one that still can't be checked after 24 hours is published. Waiting comments count toward the hourly limit
  - Metrics for held-back content: `content_review_settled_total` (`subject`, `outcome`), and the gauges `content_review_pending` and `content_review_oldest_pending_seconds`. New alerts in `monitoring/alerts/content-check.yaml` fire when content has waited over an hour for its recheck and when content is published unchecked; the content check dashboard shows them
  - `like_count` and `visible_reply_count` on `comments` are derived counts, kept in step in the same transaction as what they count. `cargo run --bin recount_comments` lists any that drifted, and fixes them with `--apply`
  - Comments can be reported (`target_type` `comment`), with the content actions `hide` and `restore`. The author gets `governance.content_hidden` or `governance.content_restored` with `content_intent` `{ action: "song.comment.view", data: { song_display_id, comment_id } }`
- Comments on posts, with `target_type` `post` and the same endpoints and rules as song comments. A post's author can delete comments under it and gets them under replies in the message center. Their content check subject is `post.comment`. A hidden comment's notification has `content_intent` `{ action: "post.comment.view", data: { post_id, comment_id } }`. Previews gain the `post` type (`id`, `title`, `cover_url`)
- Report targets have a `preview` in their kind's shape, tagged by `type`: `song` (`title`, `cover_url`, `display_id`), `playlist` (`name`, `cover_url`), `user` (`username`, `avatar_url`) or `comment` (`content`, and `on`, the preview of what it's on, or null). `/report/queue` and `/report/case` return it in `target.preview`
- Message center: replies. Comments replying to the user, and comments on their songs, by others
  - `/message/received_replies` (GET): newest first. Each item has the `comment`, its `target` (`target_type`, `target_id`, `preview`) and `replied_content` (the user's comment it replies to, or null). Query: `before_time` and `before_comment_id` (from the previous page's last comment), `limit` (1..=50, default 20). Response: `items`, `has_more`. Errors with `invalid_cursor`
  - `/message/summary`: new `reply_unread` (counted up to 100) and `reply_read_time`, and `total_unread` includes replies. `/message/mark_read` accepts the channel `reply`
- Reports. Each reported song, playlist or user has one case, reused forever: reports on it merge into the case, and a new report reopens a resolved case unless the last decision chose to ignore further reports. All endpoints require login
  - `/report/submit` (POST): `target_type` (`song`, `playlist`, `user`), `target_id`, `reason` (`spam`, `abuse`, `illegal`, `nsfw`, `copyright`, `other`), `detail` (required for `other`, ≤ 500 chars). Response: `report_id`, `already_reviewed`. Up to 20 reports per user per hour. Errors: `invalid_target_type`, `target_not_found`, `cannot_report_self`, `invalid_reason`, `detail_required`, `detail_too_long`, `already_reported`, `rate_limited`, `user_banned`
  - `/report/queue` (GET, committee and contributors): cases by `status` (`pending` by default, or `resolved`), most recently reported first, with the target, `pending_count` and pending reports per reason. Query: `before_time` and `before_id` (from the previous page's last item), `limit` (1..=50, default 20). Response: `items`, `has_more`
  - `/report/case` (GET, committee and contributors): query `target_type`, `target_id`. Response: `case`, `pending_reports` (with reporters), `actions` (past decisions, newest first, with `content_actions` and `author_reason`), `verdicts` (choosable now), `content_actions` (`{ action, verdict, penalty }` choosable now; penalties need `author_reason`). Errors with `case_not_found`
    - With pending reports: `agree` (when there is a content action to take or the target is already hidden), `disagree`, `ignore`. Without: `disagree` to restore a hidden target, `ignore` to take reports again after ignoring them
    - Content actions are declared by the target's kind: `hide` (song, playlist; a penalty, with `agree`), `restore` (hidden song or playlist; with `disagree`), `reset_avatar`, `reset_bio`, `reset_username` (user; penalties, with `agree`, several at once)
  - `/report/resolve` (POST, contributors): `target_type`, `target_id`, `verdict`, `content_actions`, `author_reason` (shown to the owner, ≤ 500 chars, required for penalties), `note` (internal), `ignore_reports`, `up_to_report_id` (reports after it stay pending). Reporters of the handled reports get `governance.report_resolved`; the owner gets `governance.content_hidden`, `governance.content_restored` or `governance.profile_reset`. Response: `action_id`, `status`, `pending_count`. Errors: `invalid_verdict`, `invalid_content_action`, `content_action_required`, `author_reason_required`, `author_reason_too_long`
  - `/report/hidden_reason` (GET): query `target_type`, `target_id`. For the owner of a song or playlist: `hidden`, `reason`, `hide_time`
  - `/committee/me` (GET): `can_view`, `can_resolve`
  - `/committee/members` (GET, committee and contributors), `/committee/appoint` and `/committee/revoke` (POST, contributors; body `uid`). Errors: `user_not_found`, `already_member`, `not_member`
- Review results now also send the uploader a system notification, in the same transaction as the review: `publish.review_approved`, `publish.review_rejected`, `publish.modify_approved`, `publish.modify_rejected`. `content_intent` is `{ action: "creation.review.view", data: { review_id } }`
- Content checks for usernames and bios, configured by the new **required** `content_check` config (`enabled`, `policy_dir`, `model`, `typesafe.api_key` / `base_url` / `timeout_ms`; see `config/content-check-example/`). Add it before deploying, with `enabled: false` to keep checks off; when false, nothing else in it is read. When enabled, startup tries the key, the model and the policy against TypeSafe: a rejection (such as a bad key or an unknown model) stops the server, while a timeout or an outage only logs a warning. A changed username or non-empty bio is judged by TypeSafe's Jev against the policy; a blocked one isn't saved. Unchanged fields aren't checked. When the check fails, the content passes. The server won't start with a policy whose files don't agree
  - `/user/update_profile` errors: `username_rejected`, `bio_rejected` (the reason isn't given)
  - Playlists are checked too: a new or changed name and a non-empty description on `/playlist/create` and `/playlist/update`, and the cover on `/playlist/set_cover`. The policy needs the subjects `playlist.name`, `playlist.description` and `playlist.cover` (an image), or the server won't start. Errors: `name_rejected`, `description_rejected`, `cover_rejected`; covers share the image limit of 10 checks per user per hour, counted apart from avatars, and error with `rate_limited` past it
  - Every check is recorded in `content_checks`, and each policy version once in `content_policies`
  - Content already judged under the same policy and model (same subject and sha256, by anyone) reuses that answer instead of asking TypeSafe again; the record's `reused_from` names the check it reused. Checks whose call failed aren't reused. A reused image check doesn't count toward the hourly image limit, so a file blocked before is blocked at once even past the limit. A new policy version or model judges everything afresh. Reuses are counted in `content_check_reused_total`
  - A policy can give one default per kind (`defaults.text`, `defaults.image` in `decision.yaml`, with questions in `questions/default.text.json` and `questions/default.image.json`), used by every subject without its own entry under `subjects`. Subjects are now optional when a default covers them; checks and metrics are still recorded per subject
  - Prometheus metrics: `content_check_total{subject, outcome}` (`pass`, `block`, `error`; an error passes the content), `content_check_blocked_total{subject, question}`, `content_check_duration_seconds{subject, outcome}` (a histogram with buckets from 0.05 to 5 seconds), `content_check_input_tokens_total{subject}`, and `content_check_policy_info{version, model}` set to 1 while checks are on

### Changes

- Playlists without a cover uploaded by their owner now show the cover of their most recently added song that isn't hidden, in `cover_url` everywhere a playlist is returned. It's picked again when a song is added or removed; a song hidden or changed later doesn't update it until then. A playlist with no such song still has no cover
  - Deploy only after the release that added `custom_cover` runs on every server. Run the migrations, which mark every cover set before as the owner's, then `mig_261019_fill_playlist_default_covers` (dry run by default, `--apply` to update) to fill in existing playlists
- New `playlists.custom_cover` column, set when the owner uploads a cover with `/playlist/set_cover`. It's the first step of default playlist covers: covers uploaded before it are marked, and default covers turned on, in the next release, once every server sets it
- Register, login, `/auth/refresh_token` and the anonymous play history and recommendation endpoints no longer fail with an internal error when the request has neither `X-Real-IP` nor `CF-Connecting-IP`, for example on a local server without a proxy. They use the connection's IP instead
- The `/api` rate limit counts per user when the request has a valid access token, and per IP otherwise (it was per IP for everyone). It is looser now, 10 requests per second with bursts of 60, and set by the new optional `server.rate_limit` config (`per_second`, `burst_size`)
- Usernames can be longer. `/user/update_profile` now measures width instead of characters: a CJK character (and most emoji) counts as 2 and others as 1, up to 20, so 10 Chinese characters or 20 Latin letters; at most 32 characters. Usernames with control characters such as line breaks, or with nothing visible, are rejected. All errors are still `invalid_username`
- `/user/profile` shows a changed username, bio or avatar right away; before, the cached profile could stay up to 50 minutes old. When updating the search index fails after `/user/update_profile` or `/user/set_avatar` saved, the request no longer errors; the failure is logged
- Songs and playlists can be hidden by a report decision (`is_hidden`). A hidden one is only visible to its owner: `/song/detail` and `/song/detail_by_id` return `not_found` to others (send the token to get your own), and it is left out of search, lists, recommendations and the sitemap. Approving a modification of a hidden song shows it again
  - `/playlist/detail`: new `unavailable_songs` (`song_id`, `order_index`, `add_time`) for songs that were deleted or hidden; `playlist_info.is_hidden`; `songs_count` now counts them too
  - `/song/likes/page_my_likes`: new `unavailable` (`song_id`, `liked_time`) for liked songs that were deleted or hidden
  - `PublicSongDetail.is_hidden`, `PlaylistItem.is_hidden`
- `/publish/review/approve`, `/publish/change_jmid`
  - Failing to update the search index or clear song caches after the change is saved is logged instead of failing the request
- Notification emails (review results, new submissions, review comments and submission updates) go through a transactional outbox: they are written in the same transaction as the change and sent by a background relay, with retries for up to 8 attempts. A mail failure no longer fails the request, and an email is never sent for a change that was rolled back. Verification code emails are still sent directly
- `/version/publish`
  - New optional request fields:
    - `size: Option<i64>` package size in bytes, must be positive
    - `sha256: Option<String>` 64 hex characters, stored lowercase
- `/version/latest`, `/version/latest_batch`, `/version/page`
  - New response fields:
    - `size: Option<i64>`
    - `sha256: Option<String>`
- `/version/page`
  - Versions whose `release_time` is in the future are no longer returned, and `total` no longer counts them, matching `/version/latest`

## 260701

### New

- `/user/following`
- `/user/followers`
- `/user/follow`
- `/user/unfollow`

### Changes

- `/user/profile`
  - New response fields:
    - `follower_count: i64`
    - `following_count: i64`
    - `is_following: Some<bool>`
    - `is_followed_by: Some<bool>`

- `/auth/device/list`
  - New response fields:
    - `token_id: String`
