# Monitoring

Grafana dashboards and alert rules for the server's Prometheus metrics, kept next to the code that
exports them: a change to a metric should change its dashboard and alerts in the same PR.

| File | What |
|---|---|
| `dashboards/hachimi-world-growth.json` | Growth & retention (PostgreSQL, default 90d): totals, persisted DAU/WAU/MAU, D1/D7 retention, DAU/MAU stickiness, daily new users/content/plays, platform/version breakdowns, and VRChat daily plays by scene |
| `dashboards/hachimi-world-service.json` | Real-time service health (Prometheus, default 24h): live DAU (including VRChat) & platform gauges, HTTP QPS/latency/5xx/4xx/business errors, processing & DB histograms, web preview plays, VRChat gateway metrics, and container CPU/RSS |
| `dashboards/content-check.json` | Content check: policy in use, outcomes, block and error rates, TypeSafe response time, blocks by question, tokens and cost; content held back for a recheck |
| `alerts/content-check.yaml` | Content check alerts: checks failing, blocking a lot, slow; content waiting long for its recheck, or published unchecked |

Nothing here is secret. Contact points such as Discord webhooks stay in Grafana.

## Loading into Grafana

Provisioning: mount the directories into the Grafana container and Grafana loads them on start.

```yaml
# Grafana service in docker compose
volumes:
  - ./monitoring/alerts:/etc/grafana/provisioning/alerting:ro
  - ./monitoring/dashboards:/var/lib/grafana/dashboards/hachimi:ro
  - ./grafana-dashboards.yaml:/etc/grafana/provisioning/dashboards/hachimi.yaml:ro
```

```yaml
# grafana-dashboards.yaml
apiVersion: 1
providers:
  - name: hachimi
    type: file
    options: { path: /var/lib/grafana/dashboards/hachimi }
```

Provisioned dashboards and alert rules are read-only in the UI. To change one, edit it in the UI,
export it, replace the file here and open a PR; or edit the file directly.

Without provisioning, import the dashboard JSON in the UI (Dashboards → New → Import) and create the
alert rules from the queries in the YAML.

## What the files assume

- **Dashboards** pick data sources through template variables (`datasource` for Prometheus, and
  `pg_datasource` for PostgreSQL where used), so they work with any data source UID. When exporting
  from the UI, keep panels on `${datasource}` / `${pg_datasource}` rather than fixed UIDs.
- **Alert rules** can't use variables: they query the data source with UID `prometheus`. Give the
  Prometheus data source that UID, or change `datasourceUid` in the YAML.
- Alert rules carry `service: hachimi-world-server` and `severity`. Route them to a contact point with
  a notification policy in Grafana.

## Adding a histogram

The exporter renders a histogram without configured buckets as a summary, which can't be combined
across the instances that run side by side during a rollout. Give every new histogram its buckets in
`src/web/web_metrics.rs` (`prometheus_builder`).

## HTTP, client & DAU metrics

| Metric | Type | Labels | Notes |
|---|---|---|---|
| `http_requests_total` | counter | `method`, `path`, `status` | `path` is the matched route template (`<unmatched>` fallback) |
| `http_requests_duration_seconds` | histogram, 0.005–10 s | `method`, `path`, `status` | |
| `http_business_errors_total` | counter | `path`, `code` | Business errors that return HTTP 200 (`WebError::Business`); `code` is sanitized snake_case (`other` fallback) |
| `client_requests_total` | counter | `platform` | Closed platform set (`android`, `ios`, `jvm`, `wasm`, `js`, `browser`, `other`); versions are never put in Prometheus labels |
| `daily_active_users` | gauge | — | Signed-in active users on the current `Asia/Shanghai` date (all authenticated `/api/*` traffic). Polled from Redis HLL every 60 s by every replica; read with `max` |
| `daily_active_user` | gauge | — | Signed-in users who played a song on the current `Asia/Shanghai` date (`/play_history/touch`). Polled every 60 s; read with `max` |
| `daily_active_anonymous_user` | gauge | — | Distinct anonymous play IDs on the current `Asia/Shanghai` date (`/play_history/touch_anonymous`). Polled every 60 s; read with `max` |
| `daily_active_users_by_platform` | gauge | `platform` | Signed-in active users by closed platform on the current `Asia/Shanghai` date. Polled every 60 s; read with `max` |

All application histograms (`http_requests_duration_seconds`, `content_check_duration_seconds`,
`upload_image_duration_secs`, `avatar_processing_duration_secs`, `image_validation_duration_secs`,
`image_scale_down_to_webp_duration_secs`, `song_cover_prepare_duration_secs`,
`recommend_get_from_db_duration_seconds`, and `recommend_random_get_from_db_duration_seconds`) have
explicit buckets configured in `src/web/web_metrics.rs`.

Daily snapshots are persisted in PostgreSQL (`user_daily_activity` and the derived `daily_metrics`
table, rolled up daily at `00:05 Asia/Shanghai`). Client version breakdowns live in PostgreSQL
(`daily_metrics.version_breakdown`) rather than Prometheus labels to keep metric cardinality bounded.

## Content check metrics

| Metric | Type | Labels |
|---|---|---|
| `content_check_total` | counter | `subject`, `outcome` (`pass`, `block`, `error`) |
| `content_check_blocked_total` | counter | `subject`, `question` |
| `content_check_duration_seconds` | histogram, 0.05–5 s | `subject`, `outcome` |
| `content_check_input_tokens_total` | counter | `subject` |
| `content_check_policy_info` | gauge, 1 while checks are on | `version`, `model` |
| `content_check_reused_total` | counter | `subject`, `outcome` (`pass`, `block`) |

`error` means TypeSafe failed or its answer didn't match the policy; the content was let through. A
check of content already judged under the same policy and model reuses that answer: it counts in
`content_check_reused_total` only, not in the others, which are about calls to TypeSafe. The
alerts need a minimum number of checks before they fire, because profile edits are few; with no
checks at all there's no data, which counts as OK.

### Rechecks

Content that must not pass unchecked, so far comments, is held back when its check fails, and a
background worker checks it again (`service::content_review`). After 24 hours it is published
unchecked.

| Metric | Type | Labels |
|---|---|---|
| `content_review_settled_total` | counter | `subject`, `outcome` (`pass`, `block`, `gave_up`, `unchecked`) |
| `content_review_pending` | gauge | `subject` |
| `content_review_oldest_pending_seconds` | gauge | `subject` |

`gave_up` is content published unchecked after 24 hours, and `unchecked` content published because
checks are off. The gauges are read from the database
every 30 seconds by every replica, so they are the same everywhere: read them with `max`. The
rechecks themselves are calls to TypeSafe and also count in the content check metrics.

### Song publish checks

Song publish/modify reviews are checked asynchronously by `service::song_publish_check` and never
auto-approved when checks fail or time out.

| Metric | Type | Labels |
|---|---|---|
| `song_publish_check_settled_total` | counter | `type` (`create`, `modify`), `outcome` (`passed`, `auto_approved`, `flagged`, `failed`, `skipped`) |
| `song_publish_check_pending` | gauge | — |
| `song_publish_check_oldest_pending_seconds` | gauge | — |

The two gauges are read from the database by every replica (at most once per poll interval), so
they report the same global value everywhere: aggregate them with `max`, not `sum`.

## Web preview play metrics

| Metric | Type | Labels |
|---|---|---|
| `web_preview_plays_total` | counter | `outcome` (`recorded`, `cooldown_skipped`), `referrer_kind` (`search`, `bilibili`, `social`, `direct`, `other`, `none`) |

Recorded by `POST /api/song/preview_play` (website `/song/*` 60-second preview player). Valid plays
are written to `song_plays` as `web_preview.song_page` with an isolated 5-minute IP+song cooldown,
and intentionally do not update App's `daily_active_anonymous_user` (`dau_anonymous:hll`) gauge.

## VRChat gateway metrics

| Metric | Type | Labels | Notes |
|---|---|---|---|
| `vrc_http_requests_total` | counter | `world`, `endpoint`, `status` | Request count per `/vrc/*` endpoint (`channels`, `channel.list`, `channel.refresh`, `channel.audio`, `random.next`, `random.audio`, `queue.*`, `contributors`) |
| `vrc_plays_total` | counter | `world`, `scene`, `outcome` | Async playback attribution: `scene` is `channel.hot` / `channel.recommend` / `channel.recent` / `random` / `queue`; `outcome` is `recorded` / `cooldown_skipped` / `dropped_backpressure` / `error` |
| `vrc_cover_copy_total` | counter | `world`, `kind`, `outcome` | R2 `CopyObject` cover sync: `kind` is `channel` / `random` / `queue`; `outcome` is `ok` / `skipped_no_key` / `skipped_disallowed_prefix` / `error` |
| `daily_active_vrchat_user` | gauge | `world` | Daily active VRChat listeners per world (`Asia/Shanghai`, isolated Redis HLL `dau_vrchat:hll:{world}:{YYYY-MM-DD}`). Read with `max by (world)` |
| `vrc_queue_active_rooms` | gauge | `world` | Active QR-queue rooms per world (pool capacity: 128). Read with `max by (world)` |

Internal `/api/vrc/*` latency is also captured by `http_requests_duration_seconds{path=~"/api/vrc/.*"}`,
and attributed plays are persisted in `song_plays` with `source_type LIKE 'vrchat.%'`.
