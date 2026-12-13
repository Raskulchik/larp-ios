mod config;
mod dbapi;
mod discord_rpc;
mod download;
mod jobs;
mod lyrics;
mod meta;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use jobs::{AppState, Job, job_id};
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Deserialize)]
struct DownloadReq {
    source: String,
    track_id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    artist: String,
}

#[derive(Serialize)]
struct Health {
    ok: bool,
    version: &'static str,
    port: u16,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let conf = config::Config::load()?;

    // Первый запуск: сохранить дефолтный конфиг, чтобы его было видно.
    if !std::path::Path::new(&config_file_path()).exists() {
        let _ = conf.save();
    }

    std::fs::create_dir_all(conf.files_dir())?;
    let (shared_count, skipped_count) = download::share_legacy_downloads(&conf);
    if shared_count > 0 || skipped_count > 0 {
        println!(
            "shared legacy daemon tracks with music-player-tui: {shared_count} linked, {skipped_count} skipped"
        );
    }

    // Общая с TUI-плеером база лайков/плейлистов.
    let db = larp_core::db::Database::open_at(&conf.db_path)
        .map_err(|e| anyhow::anyhow!("open shared db {}: {e}", conf.db_path.display()))?;
    println!("shared db: {}", conf.db_path.display());

    let state = AppState::new(conf.clone(), db);

    let app = Router::new()
        .route("/health", get(health))
        .route("/api/download", post(create_job))
        .route("/api/download-file", get(download_file))
        .route("/api/search", get(search))
        .route("/api/lyrics", get(lyrics::lyrics))
        .route("/api/jobs", get(list_jobs))
        .route("/api/jobs/:id", get(get_job))
        .route("/files/:name", get(serve_file))
        .route("/api/thumb", get(thumb))
        .route("/api/artwork", get(artwork))
        .route("/api/liked", get(dbapi::get_liked))
        .route("/api/like", post(dbapi::like_track))
        .route("/api/unlike", post(dbapi::unlike_track))
        .route("/api/liked/sync", post(dbapi::sync_liked))
        .route("/api/yandex-likes", get(dbapi::yandex_likes))
        .route("/api/rpc/state", post(rpc_state))
        .route("/api/stats/event", post(dbapi::stats_event))
        .route(
            "/api/playlists",
            get(dbapi::list_playlists).post(dbapi::create_playlist),
        )
        .route("/api/playlists/:id", delete(dbapi::delete_playlist))
        .route(
            "/api/playlists/:id/tracks",
            get(dbapi::get_playlist_tracks)
                .post(dbapi::add_playlist_track)
                .delete(dbapi::remove_playlist_track),
        )
        .layer(middleware::from_fn(logging))
        .with_state(state.clone());

    let addr = format!("{}:{}", conf.listen, conf.port);
    println!("larp-daemon v{} listening on http://{addr}", env!("CARGO_PKG_VERSION"));
    println!("download dir: {}", conf.files_dir().display());
    if !conf.yandex_token.is_empty() {
        println!("yandex token: configured");
    } else {
        println!("yandex token: NOT configured (so only soundcloud/ytmusic work)");
    }
    if !conf.ytdlp_cookies_browser.is_empty() {
        println!("yt-dlp cookies: from browser '{}'", conf.ytdlp_cookies_browser);
    } else if !conf.ytdlp_cookies.is_empty() {
        println!("yt-dlp cookies: from file {}", conf.ytdlp_cookies);
    } else {
        println!("yt-dlp cookies: NOT configured (YouTube Music / SoundCloud may need cookies from Firefox)");
    }
    let phantom = Duration::from_secs(conf.discord_phantom_timeout_secs);
    if conf.discord_phantom_timeout_secs > 0 {
        println!("[discord] phantom rpc check: clear activity after {}s of silence", phantom.as_secs());
        let state2 = state.clone();
        tokio::spawn(async move { monitor_phantom_rpc(state2, phantom).await });
    } else {
        println!("[discord] phantom rpc check: disabled");
    }

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

fn config_file_path() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".to_string()))
        .join(".config")
        .join("larp-daemon")
        .join("config.json")
}

/// Статус проигрывания с телефона для Discord Rich Presence.
#[derive(Debug, Deserialize)]
struct RpcStateReq {
    enabled: bool,
    #[serde(default)]
    playing: bool,
    #[serde(default)]
    title: String,
    #[serde(default)]
    artist: String,
    #[serde(default)]
    artwork_url: Option<String>,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    position_ms: Option<u64>,
}

async fn rpc_state(State(state): State<Arc<AppState>>, Json(req): Json<RpcStateReq>) -> Response {
    let Some(rpc) = state.discord.as_ref() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "discord rpc is disabled on daemon (нет discord_client_id)"})),
        )
            .into_response();
    };

    if !req.enabled || !req.playing {
        rpc.clear();
        state.rpc_active.store(false, Ordering::SeqCst);
        *state.rpc_last_seen.lock().unwrap() = None;
    } else {
        rpc.set_activity(
            &req.title,
            &req.artist,
            req.artwork_url.as_deref(),
            req.duration_ms,
            "Playing",
            req.position_ms,
            true,
        );
        state.rpc_active.store(true, Ordering::SeqCst);
        *state.rpc_last_seen.lock().unwrap() = Some(Instant::now());
    }
    Json(serde_json::json!({"ok": true})).into_response()
}

/// Периодически чистит «фантомную» активность: телефон замолчал на дольше таймаута
/// (приложение убито, Wi-Fi пропал) — значит, реально уже ничего не играет.
async fn monitor_phantom_rpc(state: Arc<AppState>, timeout: Duration) {
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let expired = state.rpc_active.load(Ordering::SeqCst)
            && state.rpc_last_seen.lock().unwrap().map_or(false, |t| t.elapsed() > timeout);
        if expired {
            state.rpc_active.store(false, Ordering::SeqCst);
            *state.rpc_last_seen.lock().unwrap() = None;
            if let Some(rpc) = state.discord.as_ref() {
                rpc.clear();
                eprintln!(
                    "[discord] phantom rpc cleared (no phone update for >{}s)",
                    timeout.as_secs()
                );
            }
        }
    }
}

async fn logging(req: axum::extract::Request, next: Next) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let start = Instant::now();
    let resp = next.run(req).await;
    let status = resp.status();
    let ms = start.elapsed().as_millis();
    if status.as_u16() >= 400 {
        eprintln!("{method} {uri} → {status} {ms}ms");
    } else {
        println!("{method} {uri} → {status} {ms}ms");
    }
    resp
}

async fn health(State(state): State<Arc<AppState>>) -> Json<Health> {
    Json(Health {
        ok: true,
        version: concat!("larp-daemon-", env!("CARGO_PKG_VERSION")),
        port: state.conf.port,
    })
}

async fn start_download(state: Arc<AppState>, req: DownloadReq) -> Result<jobs::Job, (StatusCode, String)> {
    if larp_core::api::Source::from_str(&req.source).is_none() {
        return Err((StatusCode::BAD_REQUEST, format!("unknown source {}", req.source)));
    }
    if req.track_id.trim().is_empty() {
        return Err((StatusCode::BAD_REQUEST, "track_id is empty".into()));
    }

    let id = job_id(&req.source, &req.track_id);
    let existing = state.get(&id).await;
    if let Some(job) = existing {
        if job.state == "done" || job.state == "running" {
            return Ok(job);
        }
    }

    let mut job = Job::new(
        id,
        req.source.clone(),
        req.track_id.clone(),
        req.title,
        req.artist,
    );
    state.upsert(job.clone()).await;
    if job.state != "done" {
        job.state = "queued".into();
        state.upsert(job.clone()).await;
    }
    download::spawn_download(state.clone(), job.clone());
    Ok(job)
}

async fn create_job(
    State(state): State<Arc<AppState>>,
    Json(req): Json<DownloadReq>,
) -> Response {
    match start_download(state, req).await {
        Ok(job) => Json(serde_json::json!({"ok": true, "job": job})).into_response(),
        Err((status, message)) => (
            status,
            Json(serde_json::json!({"ok": false, "error": message})),
        )
            .into_response(),
    }
}

/// Long-poll a download job and stream the resulting file in one response.
/// iOS uses a background URLSession download task for this endpoint, so the
/// phone can finish transferring the file while Larpi is suspended.
async fn download_file(
    State(state): State<Arc<AppState>>,
    Query(req): Query<DownloadReq>,
) -> Response {
    let job = match start_download(state.clone(), req).await {
        Ok(job) => job,
        Err((status, message)) => {
            return (
                status,
                Json(serde_json::json!({"ok": false, "error": message})),
            )
                .into_response();
        }
    };

    loop {
        match state.get(&job.id).await {
            Some(current) if current.state == "done" => {
                let name = jobs::file_name_for(&job.id);
                return serve_file(State(state), Path(name), HeaderMap::new()).await;
            }
            Some(current) if current.state == "error" => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({"ok": false, "error": current.message})),
                )
                    .into_response();
            }
            Some(_) => tokio::time::sleep(Duration::from_millis(750)).await,
            None => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
}

async fn list_jobs(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let jobs = state.all().await;
    let arr: Vec<serde_json::Value> = jobs
        .into_iter()
        .map(|j| serde_json::to_value(j).unwrap_or(serde_json::Value::Null))
        .collect();
    Json(serde_json::json!({"ok": true, "jobs": arr}))
}

#[derive(Deserialize)]
struct SearchReq {
    source: String,
    query: String,
}

/// Поиск через компьютер (не с телефона): телефону VPN не нужен,
/// токены и client_id живут на стороне демона.
async fn search(State(state): State<Arc<AppState>>, Query(q): Query<SearchReq>) -> Response {
    let result = match larp_core::api::Source::from_str(&q.source) {
        Some(larp_core::api::Source::YandexMusic) => {
            larp_core::api::search_yandex(&q.query, &state.conf.yandex_token).await
        }
        Some(larp_core::api::Source::SoundCloud) => larp_core::api::search_soundcloud(&q.query).await,
        Some(larp_core::api::Source::YouTubeMusic) => larp_core::api::search_ytmusic(&q.query).await,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"ok": false, "error": format!("unknown source {}", q.source)})),
            )
                .into_response();
        }
    };

    match result {
        Ok(tracks) => Json(serde_json::json!({"ok": true, "results": tracks})).into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"ok": false, "error": e.to_string()})),
        )
            .into_response(),
    }
}

async fn get_job(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.get(&id).await {
        Some(job) => Json(serde_json::json!({"ok": true, "job": job})).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"ok": false, "error": "no such job"})),
        )
            .into_response(),
    }
}

const CONTENT_TYPE_MP3: &str = "audio/mpeg";

#[derive(Deserialize)]
struct ThumbReq {
    #[serde(default)]
    url: String,
}

/// Прокси превьюшек (обложек): телефон часто не достаёт ни sndcdn, ни googleusercontent.
async fn thumb(Query(q): Query<ThumbReq>) -> Response {
    match meta::fetch_image(&q.url).await {
        Some((content_type, bytes)) => (
            [(header::CONTENT_TYPE, content_type)],
            axum::body::Body::from(bytes),
        )
            .into_response(),
        None => StatusCode::BAD_GATEWAY.into_response(),
    }
}

#[derive(Deserialize)]
struct ArtworkReq {
    #[serde(default)]
    source: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    fallback: String,
}

/// Уже крупная обложка? Тогда не дёргаем ytmeta.py ради каждой строки списка
/// (запуск Python + ytmusicapi не бесплатный). Логика та же, что в larp-music-player.
fn artwork_is_big(source: &str, url: &str) -> bool {
    match source {
        "ytmusic" => url.contains("w1080") || url.contains("hq720") || !url.contains('w'),
        "itunes" => url.contains("600x600bb"),
        "soundcloud" => url.contains("t500x500"),
        "yandex" => url.contains("1000x1000"),
        _ => false,
    }
}

/// Обложка трека, скачанная через ytmeta.py (крупная), с запасным вариантом —
/// обычным artwork_url из выдачи. Отдаёт сразу картинку.
async fn artwork(State(state): State<Arc<AppState>>, Query(q): Query<ArtworkReq>) -> Response {
    let has_fallback = !q.fallback.is_empty();
    let fallback_is_big = has_fallback && artwork_is_big(&q.source, &q.fallback);

    // Если в выдаче уже крупная обложка — сначала быстрый путь, иначе сначала ytmeta.
    let mut urls: Vec<String> = Vec::new();
    if fallback_is_big {
        urls.push(q.fallback.clone());
    }
    if !q.source.is_empty() && !q.id.is_empty() {
        if let Some(meta) = meta::get_meta(&q.source, &q.id, &state.conf).await {
            if let Some(url) = meta.artwork_url {
                if !urls.contains(&url) {
                    urls.push(url);
                }
            }
        }
    }
    if has_fallback && !fallback_is_big {
        urls.push(q.fallback);
    }

    for url in urls {
        if let Some((content_type, bytes)) = meta::fetch_image(&url).await {
            return (
                [(header::CONTENT_TYPE, content_type)],
                axum::body::Body::from(bytes),
            )
                .into_response();
        }
    }
    StatusCode::NOT_FOUND.into_response()
}

async fn serve_file(State(state): State<Arc<AppState>>, Path(name): Path<String>, headers: HeaderMap) -> Response {
    if !is_valid_file_name(&name) {
        return (StatusCode::BAD_REQUEST, "bad file name").into_response();
    }
    let job_id = &name[..32];
    let mapped_path = state
        .downloaded_track_path(job_id)
        .ok()
        .flatten()
        .filter(|path| path.is_file());
    let path = mapped_path.unwrap_or_else(|| state.conf.files_dir().join(&name));
    let meta = match tokio::fs::metadata(&path).await {
        Ok(m) => m,
        Err(_) => return (StatusCode::NOT_FOUND, "not found").into_response(),
    };
    if !meta.is_file() {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    let total = meta.len();
    let bytes = match tokio::fs::read(&path).await {
        Ok(b) => b,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    let mut status = StatusCode::OK;
    let mut start = 0u64;
    let mut end = total.saturating_sub(1);

    if let Some(range) = headers.get(header::RANGE) {
        if let Some(parsed) = parse_range(range, total) {
            start = parsed.0;
            end = parsed.1;
            status = StatusCode::PARTIAL_CONTENT;
        }
    }

    let len = (end - start + 1) as usize;
    let body_bytes = bytes[start as usize..start as usize + len].to_vec();

    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, CONTENT_TYPE_MP3)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, len.to_string());
    if status == StatusCode::PARTIAL_CONTENT {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{}", start, end, total),
        );
    }
    let mut resp = builder.body(axum::body::Body::from(body_bytes)).unwrap();

    resp.headers_mut().insert("Access-Control-Allow-Origin", HeaderValue::from_static("*"));
    resp
}

fn is_valid_file_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == 36 && name.ends_with(".mp3") && name[..32].bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_range(hv: &HeaderValue, total: u64) -> Option<(u64, u64)> {
    let v = hv.to_str().ok()?;
    let v = v.strip_prefix("bytes=")?;
    let (a, b) = v.split_once('-')?;

    if a.is_empty() {
        // suffix range: last N bytes
        let n: u64 = b.parse().ok()?;
        if n == 0 {
            return None;
        }
        let start = total.saturating_sub(n);
        return Some((start, total.saturating_sub(1)));
    }

    let start: u64 = a.parse().ok()?;
    if start >= total {
        return Some((start, start)); // пустой slice, 416 лучше, но для AVPlayer хватает
    }
    let end = if b.is_empty() {
        total.saturating_sub(1)
    } else {
        b.parse::<u64>().unwrap_or(total.saturating_sub(1)).min(total.saturating_sub(1))
    };
    Some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_name_check() {
        let name = crate::jobs::file_name_for(&format!("{:x}", md5::compute(b"ytmusic:abc")));
        assert!(is_valid_file_name(&name));
        assert!(!is_valid_file_name("../evil.mp3"));
        assert!(!is_valid_file_name(&name.replacen("mp3", "exe", 1)));
        assert!(!is_valid_file_name("not-a-hash.mp3"));
    }

    #[test]
    fn range_parse() {
        assert_eq!(parse_range(&HeaderValue::from_static("bytes=0-99"), 1000), Some((0, 99)));
        assert_eq!(parse_range(&HeaderValue::from_static("bytes=500-"), 1000), Some((500, 999)));
        assert_eq!(parse_range(&HeaderValue::from_static("bytes=-200"), 1000), Some((800, 999)));
        assert!(parse_range(&HeaderValue::from_static("bytes="), 1000).is_none());
    }
}
