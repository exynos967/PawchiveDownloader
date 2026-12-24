//! Embedded lightweight WebUI and JSON API powered by Axum.
//! Shares the exact same `Arc<Core>` as the CLI and desktop app (so the
//! watchlist scheduler, SQLite queue, rate limiter and settings stay unified).

use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use pawchive_downloader_lib::core::Core;
use pawchive_downloader_lib::jobs::engine::JobAction;
use pawchive_downloader_lib::jobs::model::{JobOverrides, JobRequest, PostRef};
use pawchive_downloader_lib::net::connection;
use pawchive_downloader_lib::net::http::validate_proxy_url;
use pawchive_downloader_lib::pawchive::urls::{parse_page_url, PageRef, Site};
use pawchive_downloader_lib::settings::{self, usable_download_dir};
use pawchive_downloader_lib::store::records::watch_key;

const INDEX_HTML: &str = include_str!("index.html");

#[derive(Clone)]
struct AppState {
    core: Arc<Core>,
    token: Option<String>,
}

type ApiResult<T> = Result<Json<T>, (StatusCode, Json<Value>)>;

fn err(status: StatusCode, message: impl Into<String>) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "error": message.into() })))
}

async fn auth_middleware(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let Some(expected) = state
        .token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    else {
        return next.run(req).await;
    };
    let provided = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .or_else(|| {
            req.headers()
                .get("x-auth-token")
                .and_then(|v| v.to_str().ok())
        });
    if provided == Some(expected) {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Unauthorized: invalid or missing access token" })),
        )
            .into_response()
    }
}

async fn index_page() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn auth_status(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "authRequired": state
            .token
            .as_deref()
            .map(str::trim)
            .is_some_and(|t| !t.is_empty()),
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn get_overview(State(state): State<AppState>) -> Json<Value> {
    let core = &state.core;
    let settings = core.settings();
    let counts = core.store.counts();
    let watch = core.watcher.list();
    let watch_new: usize = watch.iter().map(|e| e.new_posts.len()).sum();
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "dataDir": core.data_dir.to_string_lossy(),
        "downloadDir": settings.download_dir,
        "queue": core.queue_status(),
        "jobs": core.engine.summaries(),
        "counts": counts,
        "watchCount": watch.len(),
        "watchNew": watch_new,
        "watchChecking": core.watcher.checking.load(std::sync::atomic::Ordering::Relaxed),
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueUrlsPayload {
    text: String,
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    until: Option<String>,
    #[serde(default)]
    options: JobOverrides,
}

async fn queue_urls(
    State(state): State<AppState>,
    Json(body): Json<QueueUrlsPayload>,
) -> ApiResult<Value> {
    let lines: Vec<&str> = body
        .text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if lines.is_empty() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "请输入至少一个创作者或作品链接",
        ));
    }

    let mut requests = Vec::new();
    let mut grouped_posts: BTreeMap<(String, String), Vec<PostRef>> = BTreeMap::new();
    let mut invalid = Vec::new();

    for raw in lines {
        match parse_page_url(raw) {
            PageRef::Creator {
                service,
                creator_id,
                query,
                ..
            } => {
                requests.push(JobRequest::Creator {
                    service,
                    creator_id,
                    query,
                    post_ids: None,
                    since: body.since.clone().filter(|s| !s.trim().is_empty()),
                    until: body.until.clone().filter(|s| !s.trim().is_empty()),
                    options: body.options.clone(),
                });
            }
            PageRef::Post {
                service,
                creator_id,
                post_id,
            } => {
                grouped_posts
                    .entry((service.clone(), creator_id.clone()))
                    .or_default()
                    .push(PostRef {
                        service,
                        creator_id,
                        post_id,
                    });
            }
            _ => invalid.push(raw.to_string()),
        }
    }

    for ((service, creator_id), refs) in grouped_posts {
        let title = if refs.len() == 1 {
            Some(format!("{service}/{creator_id}/post/{}", refs[0].post_id))
        } else {
            Some(format!("{service}/{creator_id} ({} posts)", refs.len()))
        };
        requests.push(JobRequest::Refs {
            title,
            creator: None,
            refs,
            options: body.options.clone(),
        });
    }

    if requests.is_empty() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            format!("未识别到有效链接: {}", invalid.join(", ")),
        ));
    }

    let created = state.core.engine.create_all(requests);
    let ids: Vec<String> = created.iter().map(|(id, _)| id.clone()).collect();
    let duplicates = created.iter().filter(|(_, dup)| *dup).count();
    Ok(Json(json!({
        "queued": ids.len(),
        "duplicates": duplicates,
        "ids": ids,
        "invalid": invalid,
    })))
}

async fn get_job_items(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Json<Value> {
    let items = state.core.engine.items(&id);
    Json(json!({ "items": items }))
}

#[derive(Deserialize)]
struct JobActionPayload {
    action: JobAction,
}

async fn post_job_action(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<JobActionPayload>,
) -> Json<Value> {
    state.core.engine.act(&id, body.action);
    Json(json!({ "ok": true }))
}

async fn post_retry_item(
    State(state): State<AppState>,
    AxumPath((job_id, item_id)): AxumPath<(String, String)>,
) -> Json<Value> {
    state.core.engine.retry_item(&job_id, &item_id);
    Json(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct ActionAllPayload {
    action: String,
}

async fn post_jobs_action_all(
    State(state): State<AppState>,
    Json(body): Json<ActionAllPayload>,
) -> ApiResult<Value> {
    match body.action.as_str() {
        "pause" => state.core.engine.act_all(JobAction::Pause),
        "resume" => state.core.engine.act_all(JobAction::Resume),
        "cancel" => state.core.engine.act_all(JobAction::Cancel),
        "retry" => state.core.engine.act_all(JobAction::Retry),
        "clear_finished" => state.core.engine.clear_finished(),
        other => {
            return Err(err(
                StatusCode::BAD_REQUEST,
                format!("unknown action: {other}"),
            ))
        }
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct HistoryQuery {
    #[serde(default)]
    q: String,
}

async fn get_history(
    State(state): State<AppState>,
    Query(query): Query<HistoryQuery>,
) -> Json<Value> {
    let needle = query.q.trim().to_lowercase();
    let entries: Vec<_> = state
        .core
        .store
        .list_history()
        .into_iter()
        .filter(|e| {
            if needle.is_empty() {
                return true;
            }
            e.title.to_lowercase().contains(&needle)
                || e.subtitle.to_lowercase().contains(&needle)
                || e.creator
                    .as_ref()
                    .is_some_and(|c| c.name.to_lowercase().contains(&needle))
        })
        .collect();
    Json(json!({ "entries": entries }))
}

async fn delete_history_entry(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Value> {
    state
        .core
        .store
        .remove_history(&[id])
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClearHistoryPayload {
    #[serde(default)]
    also_known_files: bool,
}

async fn clear_history(
    State(state): State<AppState>,
    Json(body): Json<ClearHistoryPayload>,
) -> ApiResult<Value> {
    state
        .core
        .store
        .clear_history(body.also_known_files)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RedownloadPayload {
    #[serde(default)]
    force: bool,
}

async fn redownload_history(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<RedownloadPayload>,
) -> ApiResult<Value> {
    let entry = state
        .core
        .store
        .get_history(&id)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "history entry not found"))?;
    if entry.refs.is_empty() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "该历史记录没有可重新下载的作品引用",
        ));
    }
    let options = JobOverrides {
        mode: Some(entry.mode),
        skip_downloaded: body.force.then_some(false),
        download_dir: usable_download_dir(&entry.folder).then_some(entry.folder),
        ..Default::default()
    };
    let req = JobRequest::Refs {
        title: Some(entry.title),
        creator: entry.creator,
        refs: entry.refs,
        options,
    };
    let job_id = state.core.engine.create(req);
    Ok(Json(json!({ "id": job_id })))
}

async fn get_watch(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "entries": state.core.watcher.list(),
        "checking": state.core.watcher.checking.load(std::sync::atomic::Ordering::Relaxed),
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WatchAddPayload {
    #[serde(default, alias = "text")]
    url: String,
    #[serde(default = "default_true")]
    auto_download: bool,
}

fn default_true() -> bool {
    true
}

async fn post_watch_add(
    State(state): State<AppState>,
    Json(body): Json<WatchAddPayload>,
) -> ApiResult<Value> {
    let lines: Vec<&str> = body
        .url
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if lines.is_empty() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "请输入至少一个有效的创作者链接",
        ));
    }

    let mut targets: Vec<(String, String, String)> = Vec::new();
    let mut seen_in_batch = HashSet::new();
    let mut invalid = Vec::new();

    for raw in lines {
        match parse_page_url(raw) {
            PageRef::Creator {
                service,
                creator_id,
                ..
            }
            | PageRef::Post {
                service,
                creator_id,
                ..
            } => {
                let key = watch_key(&service, &creator_id);
                if seen_in_batch.insert(key.clone()) {
                    targets.push((service, creator_id, key));
                }
            }
            _ => invalid.push(raw.to_string()),
        }
    }

    if targets.is_empty() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            format!("未识别到有效的创作者链接: {}", invalid.join(", ")),
        ));
    }

    let single_mode = targets.len() == 1;
    let mut resolved_single_name: Option<String> = None;
    if single_mode {
        let (service, creator_id, _) = &targets[0];
        let cancel = state.core.cancel.child_token();
        resolved_single_name = Some(
            state
                .core
                .client
                .get_creator(service, creator_id, &cancel)
                .await
                .map(|c| c.name)
                .unwrap_or_else(|_| creator_id.clone()),
        );
    }

    let mut added_targets: Vec<(String, String, String)> = Vec::new();
    let mut existing = 0usize;
    let now = chrono::Utc::now().timestamp_millis();
    let auto_download = body.auto_download;

    state
        .core
        .watcher
        .update(|entries| {
            let mut have: HashSet<String> = entries.iter().map(|e| e.key.clone()).collect();
            for (service, creator_id, key) in &targets {
                if have.insert(key.clone()) {
                    let display_name = resolved_single_name
                        .clone()
                        .unwrap_or_else(|| creator_id.clone());
                    let mut entry = pawchive_downloader_lib::store::records::WatchEntry::new(
                        service,
                        creator_id,
                        &display_name,
                        now,
                    );
                    entry.auto_download = auto_download;
                    entries.push(entry);
                    added_targets.push((service.clone(), creator_id.clone(), key.clone()));
                } else {
                    existing += 1;
                }
            }
        })
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    // For batch imports (>1), resolve real creator display names politely in the
    // background so the HTTP request returns immediately without proxy timeouts.
    let resolving_names = !single_mode && !added_targets.is_empty();
    if resolving_names {
        let core = Arc::clone(&state.core);
        let pending = added_targets.clone();
        tokio::spawn(async move {
            let cancel = core.cancel.child_token();
            for (service, creator_id, key) in pending {
                if cancel.is_cancelled() {
                    break;
                }
                if let Ok(creator) = core
                    .client
                    .get_creator(&service, &creator_id, &cancel)
                    .await
                {
                    let name = creator.name;
                    let _ = core.watcher.update(|entries| {
                        if let Some(e) = entries.iter_mut().find(|e| e.key == key) {
                            e.name = name;
                        }
                    });
                }
            }
        });
    }

    let first_key = targets.first().map(|t| t.2.clone()).unwrap_or_default();
    let first_name = resolved_single_name
        .unwrap_or_else(|| targets.first().map(|t| t.1.clone()).unwrap_or_default());
    Ok(Json(json!({
        "added": added_targets.len(),
        "existing": existing,
        "invalid": invalid,
        "resolvingNames": resolving_names,
        "key": first_key,
        "name": first_name,
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WatchTogglePayload {
    key: String,
    auto_download: bool,
}

async fn post_watch_toggle(
    State(state): State<AppState>,
    Json(body): Json<WatchTogglePayload>,
) -> ApiResult<Value> {
    state
        .core
        .watcher
        .update(|entries| {
            if let Some(e) = entries.iter_mut().find(|e| e.key == body.key) {
                e.auto_download = body.auto_download;
            }
        })
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize, Default)]
struct WatchCheckPayload {
    #[serde(default)]
    keys: Option<Vec<String>>,
}

async fn post_watch_check(
    State(state): State<AppState>,
    Json(body): Json<WatchCheckPayload>,
) -> Json<Value> {
    let single = body.keys.as_ref().is_some_and(|k| k.len() == 1);
    if single {
        let cancel = state.core.cancel.child_token();
        let report = state.core.watcher.check(body.keys, &cancel).await;
        return Json(json!({ "started": false, "report": report }));
    }
    if state
        .core
        .watcher
        .checking
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        return Json(json!({ "started": false, "alreadyRunning": true }));
    }
    let core = Arc::clone(&state.core);
    let keys = body.keys;
    tokio::spawn(async move {
        let cancel = core.cancel.child_token();
        let report = core.watcher.check(keys, &cancel).await;
        core.log.info(format!(
            "Watchlist check done: checked={}, found={}, failed={}",
            report.checked, report.found, report.failed
        ));
    });
    Json(json!({ "started": true }))
}

#[derive(Deserialize)]
struct WatchQueuePayload {
    key: String,
}

async fn post_watch_queue_new(
    State(state): State<AppState>,
    Json(body): Json<WatchQueuePayload>,
) -> ApiResult<Value> {
    let entry = state
        .core
        .watcher
        .list()
        .into_iter()
        .find(|e| e.key == body.key)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "watch entry not found"))?;
    let ids: Vec<String> = entry.new_posts.iter().map(|p| p.id.clone()).collect();
    if ids.is_empty() {
        return Ok(Json(json!({ "queued": false })));
    }
    let job_id = state.core.watcher.queue(&entry, ids.clone());
    let key = entry.key.clone();
    let _ = state.core.watcher.update(|list| {
        if let Some(e) = list.iter_mut().find(|x| x.key == key) {
            e.mark_seen(Some(&ids));
        }
    });
    Ok(Json(json!({ "queued": job_id.is_some(), "jobId": job_id })))
}

async fn delete_watch(
    State(state): State<AppState>,
    AxumPath(key): AxumPath<String>,
) -> ApiResult<Value> {
    state
        .core
        .watcher
        .update(|entries| entries.retain(|e| e.key != key))
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(json!({ "ok": true })))
}

async fn get_settings(State(state): State<AppState>) -> Json<Value> {
    Json(serde_json::to_value(state.core.settings()).unwrap_or_default())
}

async fn put_settings(State(state): State<AppState>, Json(patch): Json<Value>) -> ApiResult<Value> {
    let _guard = state.core.settings_edit.lock();
    let current = state.core.settings();
    let mut next = settings::merge(&current, &patch);
    // Keep headless-safe defaults
    next.keep_awake = false;
    next.bridge_enabled = false;
    next.check_updates = false;

    if next.proxy.mode == pawchive_downloader_lib::net::http::ProxyMode::Custom
        && !next.proxy.url.is_empty()
    {
        validate_proxy_url(&next.proxy.url)
            .map_err(|r| err(StatusCode::BAD_REQUEST, format!("代理地址无效: {r}")))?;
    }
    if let Some(dir) = patch.get("downloadDir").and_then(Value::as_str) {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            let p = std::path::Path::new(trimmed);
            if !p.is_absolute() {
                return Err(err(StatusCode::BAD_REQUEST, "下载目录必须是绝对路径"));
            }
            std::fs::create_dir_all(p)
                .map_err(|e| err(StatusCode::BAD_REQUEST, format!("无法创建下载目录: {e}")))?;
            next.download_dir = trimmed.to_string();
        }
    }

    let saved = state
        .core
        .apply_settings(next)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(serde_json::to_value(saved).unwrap_or_default()))
}

async fn post_connection_check(State(state): State<AppState>) -> Json<Value> {
    let proxy = state.core.settings().proxy;
    let sites: Vec<(&'static str, String)> = Site::ALL
        .iter()
        .map(|s| (s.id(), format!("{}/posts", s.api_base())))
        .collect();
    let results = connection::check(&proxy, &sites).await;
    Json(json!({ "sites": results }))
}

#[derive(Deserialize)]
struct LogsQuery {
    #[serde(default)]
    limit: Option<usize>,
}

async fn get_logs(State(state): State<AppState>, Query(q): Query<LogsQuery>) -> Json<Value> {
    let mut entries = state.core.log.entries();
    let limit = q.limit.unwrap_or(300).min(1500);
    if entries.len() > limit {
        entries.drain(0..entries.len() - limit);
    }
    Json(json!({ "entries": entries }))
}

async fn clear_logs(State(state): State<AppState>) -> Json<Value> {
    state.core.log.clear();
    Json(json!({ "ok": true }))
}

#[derive(Serialize)]
struct EmptyOk {
    ok: bool,
}

async fn post_forget_known(State(state): State<AppState>) -> ApiResult<EmptyOk> {
    state
        .core
        .store
        .forget_known()
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(EmptyOk { ok: true }))
}

pub fn build_router(core: Arc<Core>, token: Option<String>) -> Router {
    let state = AppState { core, token };
    let api = Router::new()
        .route("/overview", get(get_overview))
        .route("/jobs/queue", post(queue_urls))
        .route("/jobs/action-all", post(post_jobs_action_all))
        .route("/jobs/{id}/items", get(get_job_items))
        .route("/jobs/{id}/action", post(post_job_action))
        .route("/jobs/{id}/items/{item_id}/retry", post(post_retry_item))
        .route("/history", get(get_history))
        .route("/history/clear", post(clear_history))
        .route("/history/{id}", delete(delete_history_entry))
        .route("/history/{id}/redownload", post(redownload_history))
        .route("/watch", get(get_watch))
        .route("/watch/add", post(post_watch_add))
        .route("/watch/toggle", post(post_watch_toggle))
        .route("/watch/check", post(post_watch_check))
        .route("/watch/queue-new", post(post_watch_queue_new))
        .route("/watch/{key}", delete(delete_watch))
        .route("/settings", get(get_settings).put(put_settings))
        .route("/library/forget", post(post_forget_known))
        .route("/connection/check", post(post_connection_check))
        .route("/logs", get(get_logs))
        .route("/logs/clear", post(clear_logs))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    Router::new()
        .route("/", get(index_page))
        .route("/api/auth/status", get(auth_status))
        .nest("/api", api)
        .with_state(state)
}

pub async fn serve(
    core: Arc<Core>,
    host: &str,
    port: u16,
    token: Option<String>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<(), String> {
    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .map_err(|e| format!("invalid bind address '{host}:{port}': {e}"))?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("failed to bind {addr}: {e}"))?;

    let app = build_router(Arc::clone(&core), token);
    println!("Pawchive WebUI listening on http://{addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(|e| format!("web server error: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pawchive_downloader_lib::core::CoreOptions;

    async fn spawn_test_server(
        token: Option<&str>,
    ) -> (
        String,
        tempfile::TempDir,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(CoreOptions {
            data_dir: dir.path().to_path_buf(),
            log_file: None,
            origin_override: Some("http://127.0.0.1:1".into()),
            in_memory: true,
            fast_timing: true,
        })
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel = core.cancel.clone();
        let app = build_router(core, token.map(str::to_string));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                    cancel.cancel();
                })
                .await;
        });
        (format!("http://{addr}"), dir, tx, handle)
    }

    #[tokio::test]
    async fn auth_middleware_and_core_endpoints_work() {
        let (base, _dir, tx, handle) = spawn_test_server(Some("s3cr3t")).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // Root HTML page & auth status are publicly reachable
        let root = client.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(root.status(), StatusCode::OK);
        assert!(root
            .text()
            .await
            .unwrap()
            .contains("Pawchive Downloader WebUI"));

        let st: Value = client
            .get(format!("{base}/api/auth/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st["authRequired"], json!(true));

        // Protected endpoints reject missing/wrong token
        let unauth = client
            .get(format!("{base}/api/overview"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Bearer token works
        let ov = client
            .get(format!("{base}/api/overview"))
            .bearer_auth("s3cr3t")
            .send()
            .await
            .unwrap();
        assert_eq!(ov.status(), StatusCode::OK);
        let ov_json: Value = ov.json().await.unwrap();
        assert!(ov_json["jobs"].is_array());
        assert_eq!(ov_json["watchCount"], json!(0));

        // X-Auth-Token header also works for GET/PUT settings round-trip
        let put_res = client
            .put(format!("{base}/api/settings"))
            .header("x-auth-token", "s3cr3t")
            .json(&json!({
                "concurrency": 4,
                "watchIntervalMinutes": 60,
                "minFreeSpaceMb": 2048,
                "autoRetryMinutes": 15,
                "filter": { "extensions": ["png"], "keywords": ["comic"], "maxPosts": 10 }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(put_res.status(), StatusCode::OK);
        let saved: Value = put_res.json().await.unwrap();
        assert_eq!(saved["concurrency"], json!(4));
        assert_eq!(saved["watchIntervalMinutes"], json!(60));
        assert_eq!(saved["minFreeSpaceMb"], json!(2048));
        assert_eq!(saved["autoRetryMinutes"], json!(15));
        assert_eq!(saved["filter"]["extensions"], json!(["png"]));
        assert_eq!(saved["filter"]["keywords"], json!(["comic"]));

        // Invalid custom proxy URL is rejected with 400
        let bad_proxy = client
            .put(format!("{base}/api/settings"))
            .bearer_auth("s3cr3t")
            .json(&json!({ "proxy": { "mode": "custom", "url": "ftp://bad" } }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_proxy.status(), StatusCode::BAD_REQUEST);

        // Invalid queue URL returns 400
        let bad_q = client
            .post(format!("{base}/api/jobs/queue"))
            .bearer_auth("s3cr3t")
            .json(&json!({ "text": "https://example.com/nope" }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_q.status(), StatusCode::BAD_REQUEST);

        // History, Watch, Logs return 200
        for path in ["/api/history?q=test", "/api/watch", "/api/logs?limit=50"] {
            let r = client
                .get(format!("{base}{path}"))
                .bearer_auth("s3cr3t")
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "path {path}");
        }

        // Batch watchlist import (multi-line, comments, duplicates, invalid line)
        let batch_text = "\
            # my favorite creators\n\
            https://pawchive.pw/fanbox/user/6738645\n\
            https://pawchive.pw/fanbox/user/10246839\n\
            https://pawchive.pw/fanbox/user/6738645\n\
            https://example.com/not-a-creator\n";
        let add_res = client
            .post(format!("{base}/api/watch/add"))
            .bearer_auth("s3cr3t")
            .json(&json!({ "url": batch_text, "autoDownload": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(add_res.status(), StatusCode::OK);
        let add_json: Value = add_res.json().await.unwrap();
        assert_eq!(add_json["added"], json!(2));
        assert_eq!(add_json["existing"], json!(0));
        assert_eq!(add_json["invalid"].as_array().unwrap().len(), 1);

        // Re-importing the same batch is idempotent (all counted as existing)
        let dup_res: Value = client
            .post(format!("{base}/api/watch/add"))
            .bearer_auth("s3cr3t")
            .json(&json!({ "url": batch_text, "autoDownload": false }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(dup_res["added"], json!(0));
        assert_eq!(dup_res["existing"], json!(2));

        let watch_list: Value = client
            .get(format!("{base}/api/watch"))
            .bearer_auth("s3cr3t")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(watch_list["entries"].as_array().unwrap().len(), 2);

        let _ = tx.send(());
        let _ = handle.await;
    }
}
