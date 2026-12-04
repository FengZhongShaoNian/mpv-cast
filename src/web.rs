use crate::app::AppState;
use crate::config::{expand_tilde, mime_for, APP_VERSION};
use crate::library::{normalize_root, MediaItem};
use crate::player::PlayItem;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::{get, post};
use axum::Router;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::time::Duration;
use tower::ServiceExt;
use tower_http::services::ServeFile;
use tracing::warn;

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const STYLE_CSS: &str = include_str!("../web/style.css");
const ICON_PNG: &[u8] = include_bytes!("../web/icon.png");
const ICON_512_PNG: &[u8] = include_bytes!("../web/icon-512.png");

const DLNA_CONTENT_FEATURES: &str =
    "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";

pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/library", get(api_library))
        .route(
            "/library/dirs",
            get(api_dirs).post(api_add_dir).delete(api_remove_dir),
        )
        .route("/fs/dirs", get(api_browse_dirs))
        .route("/scan", post(api_scan))
        .route("/status", get(api_status))
        .route("/state", get(api_state))
        .route("/play", post(api_play))
        .route("/player", post(api_player))
        .route("/thumb/{id}", get(api_thumb))
        .route("/stream/{id}", get(api_stream))
        .route("/qr", get(api_qr));

    Router::new()
        .route("/", get(index))
        .route("/index.html", get(index))
        .route("/static/app.js", get(static_js))
        .route("/static/style.css", get(static_css))
        .route("/icon.png", get(icon))
        .route("/icon-512.png", get(icon_512))
        .route("/manifest.webmanifest", get(manifest))
        .nest("/api", api)
        .route("/media/{id}", get(media_stream))
        .route("/thumb/{id}", get(api_thumb))
        .route("/ws", get(ws_handler))
        .merge(crate::dlna::routes())
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(state, auth_middleware))
}

async fn index() -> Response {
    no_cache(Html(INDEX_HTML)).into_response()
}

fn no_cache<R: IntoResponse>(resp: R) -> Response {
    let mut response = resp.into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-cache"),
    );
    response
}

async fn static_js() -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        APP_JS,
    )
        .into_response()
}

async fn static_css() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        STYLE_CSS,
    )
        .into_response()
}

async fn icon() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        ICON_PNG,
    )
        .into_response()
}

async fn icon_512() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        ICON_512_PNG,
    )
        .into_response()
}

async fn manifest(State(st): State<AppState>) -> Response {
    let start_url = if st.config.server.token.trim().is_empty() {
        "/".to_string()
    } else {
        format!(
            "/?token={}",
            urlencoding::encode(st.config.server.token.trim())
        )
    };
    let body = json!({
        "name": st.config.server.name,
        "short_name": "MPV Cast",
        "description": "Linux DLNA 投屏播放器与本地视频库",
        "start_url": start_url,
        "scope": "/",
        "display": "standalone",
        "background_color": "#0b0c0e",
        "theme_color": "#0b0c0e",
        "icons": [
            {"src": "/icon-512.png", "sizes": "512x512", "type": "image/png", "purpose": "any"},
            {"src": "/icon.png", "sizes": "120x120", "type": "image/png", "purpose": "any"}
        ]
    });
    (
        [(header::CONTENT_TYPE, "application/manifest+json")],
        body.to_string(),
    )
        .into_response()
}

#[derive(serde::Serialize)]
struct ItemView {
    id: String,
    title: String,
    file_name: String,
    folder: String,
    root: String,
    rel_dir: String,
    duration: f64,
    width: u32,
    height: u32,
    size: u64,
    mtime: i64,
    added_at: i64,
    video_codec: String,
    audio_codec: String,
    container: String,
    subtitle_count: u32,
    stream_url: String,
    dlna_url: String,
    thumb_url: String,
}

fn item_view(st: &AppState, item: &MediaItem) -> ItemView {
    let folder = if item.rel_dir.is_empty() {
        item.root.clone()
    } else {
        format!("{} / {}", item.root, item.rel_dir)
    };
    ItemView {
        id: item.id.clone(),
        title: item.title.clone(),
        file_name: item.file_name.clone(),
        folder,
        root: item.root.clone(),
        rel_dir: item.rel_dir.clone(),
        duration: item.duration,
        width: item.width,
        height: item.height,
        size: item.size,
        mtime: item.mtime,
        added_at: item.added_at,
        video_codec: item.video_codec.clone(),
        audio_codec: item.audio_codec.clone(),
        container: item.container.clone(),
        subtitle_count: item.subtitle_count,
        stream_url: format!("/api/stream/{}", item.id),
        dlna_url: format!("{}/media/{}", st.base_url, item.id),
        thumb_url: format!("/api/thumb/{}", item.id),
    }
}

async fn api_library(State(st): State<AppState>) -> Response {
    let scan = st.library.scan_state();
    let items: Vec<ItemView> = st
        .library
        .items()
        .iter()
        .map(|item| item_view(&st, item))
        .collect();
    Json(json!({
        "name": st.config.server.name,
        "version": APP_VERSION,
        "base_url": st.base_url,
        "local_ip": st.local_ip,
        "port": st.port,
        "items": items,
        "count": items.len(),
        "roots": st.library.roots().iter().map(|p| p.to_string_lossy().to_string()).collect::<Vec<_>>(),
        "scanning": scan.scanning,
        "scan_done": scan.done,
        "scan_total": scan.total,
        "library_version": st.library.version(),
        "dlna": crate::dlna::status_json(&st),
        "config_path": st.config_path.to_string_lossy(),
    }))
    .into_response()
}

async fn api_scan(State(st): State<AppState>) -> Response {
    st.library.start_scan();
    let scan = st.library.scan_state();
    Json(json!({"ok": true, "scanning": scan.scanning})).into_response()
}

#[derive(serde::Serialize)]
struct DirStatusView {
    path: String,
    name: String,
    exists: bool,
    video_count: usize,
}

fn dir_status_views(st: &AppState) -> Vec<DirStatusView> {
    let items = st.library.items();
    st.library
        .roots()
        .iter()
        .map(|root| DirStatusView {
            path: root.to_string_lossy().to_string(),
            name: root
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| root.to_string_lossy().to_string()),
            exists: root.is_dir(),
            video_count: items
                .iter()
                .filter(|item| item.path.starts_with(root))
                .count(),
        })
        .collect()
}

fn dirs_payload(st: &AppState) -> Value {
    let scan = st.library.scan_state();
    let roots: Vec<String> = st
        .library
        .roots()
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    json!({
        "dirs": dir_status_views(st),
        "roots": roots,
        "total": st.library.count(),
        "scanning": scan.scanning,
        "scan_done": scan.done,
        "scan_total": scan.total,
        "home": dirs::home_dir().map(|p| p.to_string_lossy().to_string()),
        "config_path": st.config_path.to_string_lossy(),
    })
}

async fn api_dirs(State(st): State<AppState>) -> Response {
    Json(dirs_payload(&st)).into_response()
}

#[derive(Deserialize)]
struct AddDirBody {
    path: String,
}

async fn api_add_dir(State(st): State<AppState>, Json(body): Json<AddDirBody>) -> Response {
    let _guard = st.library_admin.lock().await;
    let raw = body.path.trim();
    if raw.is_empty() {
        return bad_request("请输入文件夹路径");
    }
    let expanded = expand_tilde(raw);
    let path = match std::fs::canonicalize(&expanded) {
        Ok(path) => path,
        Err(err) => return bad_request(format!("无法访问文件夹 {}：{err}", expanded.display())),
    };
    if !path.is_dir() {
        return bad_request("路径不是文件夹");
    }
    if path == FsPath::new("/") {
        return bad_request("请选择具体的视频文件夹，而不是文件系统根目录");
    }
    if std::fs::read_dir(&path).is_err() {
        return forbidden("没有权限读取这个文件夹");
    }

    let mut dirs = st.library.roots();
    if dirs.iter().any(|dir| dir == &path) {
        return conflict("这个文件夹已经在视频库中了");
    }
    if let Some(parent) = dirs.iter().find(|dir| path.starts_with(dir)) {
        return conflict(format!(
            "这个文件夹已经包含在「{}」中，无需重复添加",
            parent.display()
        ));
    }

    let covered: Vec<PathBuf> = dirs
        .iter()
        .filter(|dir| dir.starts_with(&path))
        .cloned()
        .collect();
    dirs.retain(|dir| !dir.starts_with(&path));
    dirs.push(path.clone());
    dirs.sort();

    let note = if covered.is_empty() {
        None
    } else {
        Some(format!("已合并 {} 个被包含的子文件夹", covered.len()))
    };
    apply_dirs(&st, dirs, note).await
}

#[derive(Deserialize)]
struct DirQuery {
    path: Option<String>,
}

async fn api_remove_dir(State(st): State<AppState>, Query(query): Query<DirQuery>) -> Response {
    let _guard = st.library_admin.lock().await;
    let Some(raw) = query.path.filter(|p| !p.trim().is_empty()) else {
        return bad_request("缺少要移除的文件夹路径");
    };
    let expanded = expand_tilde(raw.trim());
    let target = normalize_root(&expanded);
    let mut dirs = st.library.roots();
    let before = dirs.len();
    dirs.retain(|dir| dir != &target && dir != &expanded);
    if dirs.len() == before {
        return not_found("这个文件夹不在视频库中");
    }
    apply_dirs(&st, dirs, None).await
}

async fn apply_dirs(st: &AppState, dirs: Vec<PathBuf>, note: Option<String>) -> Response {
    let dir_strings: Vec<String> = dirs
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    let mut config = (*st.config).clone();
    config.library.dirs = dir_strings;
    let save_result = config.save_to(&st.config_path);
    st.library.set_roots(dirs);

    let mut payload = dirs_payload(st);
    if let Some(note) = note {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("note".to_string(), Value::String(note));
        }
    }
    if let Some(obj) = payload.as_object_mut() {
        match &save_result {
            Ok(()) => {
                obj.insert("persisted".to_string(), Value::Bool(true));
            }
            Err(err) => {
                warn!("保存视频库配置失败: {err:#}");
                obj.insert("persisted".to_string(), Value::Bool(false));
                obj.insert(
                    "warning".to_string(),
                    Value::String(format!("配置写入失败，本次运行生效：{err:#}")),
                );
            }
        }
    }
    Json(payload).into_response()
}

#[derive(Deserialize)]
struct BrowseQuery {
    path: Option<String>,
    hidden: Option<bool>,
}

async fn api_browse_dirs(State(st): State<AppState>, Query(query): Query<BrowseQuery>) -> Response {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
    let raw = query
        .path
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| home.to_string_lossy().to_string());
    let expanded = expand_tilde(raw.trim());
    let target = match std::fs::canonicalize(&expanded) {
        Ok(path) => path,
        Err(err) => return bad_request(format!("无法访问 {}：{err}", expanded.display())),
    };
    if !target.is_dir() {
        return bad_request("路径不是文件夹");
    }
    let show_hidden = query.hidden.unwrap_or(false);
    let read_path = target.clone();
    let result = tokio::task::spawn_blocking(move || read_subdirs(&read_path, show_hidden)).await;
    let Ok(Ok((entries, truncated))) = result else {
        return forbidden("没有权限读取这个文件夹");
    };
    let parent = target
        .parent()
        .filter(|p| *p != FsPath::new(""))
        .map(|p| p.to_string_lossy().to_string());
    let roots: Vec<String> = st
        .library
        .roots()
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    let entries: Vec<Value> = entries
        .into_iter()
        .map(|(name, path)| {
            json!({
                "name": name,
                "path": path.to_string_lossy(),
            })
        })
        .collect();
    Json(json!({
        "current": target.to_string_lossy(),
        "parent": parent,
        "home": home.to_string_lossy(),
        "entries": entries,
        "truncated": truncated,
        "roots": roots,
    }))
    .into_response()
}

fn read_subdirs(
    dir: &FsPath,
    show_hidden: bool,
) -> std::io::Result<(Vec<(String, PathBuf)>, bool)> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().to_string();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            entries.push((name, path));
        }
    }
    entries.sort_by_key(|(name, _)| name.to_lowercase());
    let truncated = entries.len() > 500;
    entries.truncate(500);
    Ok((entries, truncated))
}

async fn api_state(State(st): State<AppState>) -> Response {
    Json(json!({ "player": st.player.snapshot() })).into_response()
}

async fn api_status(State(st): State<AppState>) -> Response {
    let scan = st.library.scan_state();
    Json(json!({
        "name": st.config.server.name,
        "version": APP_VERSION,
        "base_url": st.base_url,
        "local_ip": st.local_ip,
        "port": st.port,
        "config_path": st.config_path.to_string_lossy(),
        "uptime_secs": st.started_at.elapsed().as_secs(),
        "player": st.player.snapshot(),
        "library": {
            "count": st.library.count(),
            "version": st.library.version(),
            "scanning": scan.scanning,
            "scan_done": scan.done,
            "scan_total": scan.total,
            "roots": st.library.roots().iter().map(|p| p.to_string_lossy().to_string()).collect::<Vec<_>>(),
        },
        "dlna": crate::dlna::status_json(&st),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct PlayRequest {
    id: Option<String>,
    queue: Option<Vec<String>>,
    url: Option<String>,
    title: Option<String>,
    autoplay: Option<bool>,
}

async fn api_play(State(st): State<AppState>, Json(req): Json<PlayRequest>) -> Response {
    let autoplay = req.autoplay.unwrap_or(true);

    if let Some(url) = req.url.filter(|u| !u.trim().is_empty()) {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return bad_request("只支持 http/https 网络地址");
        }
        let title = req
            .title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| title_from_url(&url));
        let item = PlayItem {
            id: None,
            title,
            url,
            duration: None,
            source: "web".to_string(),
        };
        return match st.player.play_queue(vec![item], 0, autoplay, "web").await {
            Ok(()) => Json(json!({"ok": true, "state": st.player.snapshot()})).into_response(),
            Err(err) => server_error(err),
        };
    }

    let Some(id) = req.id else {
        return bad_request("缺少视频 id");
    };
    let all = st.library.items();
    let Some(target) = all.iter().find(|i| i.id == id).cloned() else {
        return not_found("视频不存在");
    };
    let by_id: HashMap<String, MediaItem> = all.into_iter().map(|i| (i.id.clone(), i)).collect();
    let mut queue_items: Vec<MediaItem> = Vec::new();
    if let Some(queue) = req.queue {
        for qid in queue {
            if let Some(item) = by_id.get(&qid) {
                queue_items.push(item.clone());
            }
        }
    }
    if queue_items.is_empty() {
        queue_items.push(target.clone());
    }
    let index = queue_items
        .iter()
        .position(|i| i.id == target.id)
        .unwrap_or(0);
    let items: Vec<PlayItem> = queue_items
        .into_iter()
        .map(|item| PlayItem {
            id: Some(item.id),
            title: item.title,
            url: item.path.to_string_lossy().to_string(),
            duration: Some(item.duration),
            source: "web".to_string(),
        })
        .collect();
    match st.player.play_queue(items, index, autoplay, "web").await {
        Ok(()) => Json(json!({"ok": true, "state": st.player.snapshot()})).into_response(),
        Err(err) => server_error(err),
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum PlayerAction {
    Play,
    Pause,
    Toggle,
    Stop,
    Seek { position: f64 },
    SeekBy { delta: f64 },
    Volume { volume: f64 },
    Mute { mute: bool },
    ToggleMute,
    Speed { speed: f64 },
    Next,
    Previous,
    Fullscreen,
    Restart,
}

async fn api_player(State(st): State<AppState>, Json(action): Json<PlayerAction>) -> Response {
    let result = match action {
        PlayerAction::Play => st.player.play().await,
        PlayerAction::Pause => st.player.pause().await,
        PlayerAction::Toggle => st.player.toggle_pause().await,
        PlayerAction::Stop => st.player.stop().await,
        PlayerAction::Seek { position } => st.player.seek_abs(position).await,
        PlayerAction::SeekBy { delta } => st.player.seek_rel(delta).await,
        PlayerAction::Volume { volume } => st.player.set_volume(volume).await,
        PlayerAction::Mute { mute } => st.player.set_mute(mute).await,
        PlayerAction::ToggleMute => st.player.toggle_mute().await,
        PlayerAction::Speed { speed } => st.player.set_speed(speed).await,
        PlayerAction::Next => st.player.next().await,
        PlayerAction::Previous => st.player.previous().await,
        PlayerAction::Fullscreen => st.player.toggle_fullscreen().await,
        PlayerAction::Restart => st.player.restart().await,
    };
    match result {
        Ok(()) => Json(json!({"ok": true, "state": st.player.snapshot()})).into_response(),
        Err(err) => server_error(err),
    }
}

async fn api_qr(State(st): State<AppState>) -> Response {
    let mut url = format!("{}/", st.base_url);
    if !st.config.server.token.trim().is_empty() {
        url.push_str(&format!(
            "?token={}",
            urlencoding::encode(st.config.server.token.trim())
        ));
    }
    match make_qr_svg(&url) {
        Ok(svg) => (
            [
                (header::CONTENT_TYPE, "image/svg+xml"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            svg,
        )
            .into_response(),
        Err(err) => server_error(err),
    }
}

fn make_qr_svg(text: &str) -> anyhow::Result<String> {
    let code = qrcode::QrCode::new(text.as_bytes())?;
    let width = code.width();
    let quiet = 4usize;
    let size = width + quiet * 2;
    let colors = code.to_colors();
    let mut svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {size} {size}" width="240" height="240" shape-rendering="crispEdges"><rect width="100%" height="100%" fill="#ffffff"/><g fill="#111318">"##
    );
    for (idx, color) in colors.iter().enumerate() {
        if *color == qrcode::Color::Dark {
            let x = idx % width + quiet;
            let y = idx / width + quiet;
            svg.push_str(&format!(r#"<rect x="{x}" y="{y}" width="1" height="1"/>"#));
        }
    }
    svg.push_str("</g></svg>");
    Ok(svg)
}

async fn api_thumb(State(st): State<AppState>, Path(id): Path<String>) -> Response {
    let Some(item) = st.library.get(&id) else {
        return not_found("视频不存在");
    };
    let Some(path) = st.thumbs.ensure(&item).await else {
        return not_found("缩略图不可用");
    };
    match tokio::fs::read(&path).await {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, "public, max-age=604800"),
            ],
            bytes,
        )
            .into_response(),
        Err(e) => {
            warn!("读取缩略图失败: {e}");
            not_found("缩略图不可用")
        }
    }
}

async fn api_stream(State(st): State<AppState>, Path(id): Path<String>, req: Request) -> Response {
    stream_file(&st, &id, req, false).await
}

async fn media_stream(
    State(st): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    stream_file(&st, &id, req, true).await
}

async fn stream_file(st: &AppState, id: &str, req: Request, dlna: bool) -> Response {
    let Some(item) = st.library.get(id) else {
        return not_found("视频不存在");
    };
    let download = req
        .uri()
        .query()
        .map(|q| q.split('&').any(|kv| kv == "download=1"))
        .unwrap_or(false);
    let method = req.method().clone();
    if !matches!(method, axum::http::Method::GET | axum::http::Method::HEAD) {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let mut response = match ServeFile::new(&item.path).oneshot(req).await {
        Ok(resp) => resp.map(Body::new),
        Err(err) => {
            warn!("读取视频失败 {}: {err}", item.path.display());
            return not_found("无法读取视频文件");
        }
    };
    let headers = response.headers_mut();
    if !headers.contains_key(header::CONTENT_TYPE) {
        if let Ok(value) = header::HeaderValue::from_str(&mime_for(&item.path)) {
            headers.insert(header::CONTENT_TYPE, value);
        }
    }
    headers.insert(
        header::ACCEPT_RANGES,
        header::HeaderValue::from_static("bytes"),
    );
    let disposition = if download { "attachment" } else { "inline" };
    let filename = urlencoding::encode(&item.file_name);
    if let Ok(value) =
        header::HeaderValue::from_str(&format!("{disposition}; filename*=UTF-8''{filename}"))
    {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    if dlna {
        headers.insert(
            "transferMode.dlna.org",
            header::HeaderValue::from_static("Streaming"),
        );
        headers.insert(
            "contentFeatures.dlna.org",
            header::HeaderValue::from_static(DLNA_CONTENT_FEATURES),
        );
    }
    response
}

async fn ws_handler(ws: WebSocketUpgrade, State(st): State<AppState>) -> Response {
    ws.on_upgrade(move |socket| ws_loop(socket, st))
}

async fn ws_loop(mut socket: WebSocket, st: AppState) {
    let mut rx = st.player.subscribe();
    let initial = json!({"type": "player", "state": st.player.snapshot()});
    if send_json(&mut socket, &initial).await.is_err() {
        return;
    }
    let scan = st.library.scan_state();
    let mut lib_version = st.library.version();
    let mut was_scanning = scan.scanning;
    let _ = send_json(
        &mut socket,
        &json!({
            "type": "library",
            "version": lib_version,
            "scanning": scan.scanning,
            "scan_done": scan.done,
            "scan_total": scan.total,
        }),
    )
    .await;

    let mut ticker = tokio::time::interval(Duration::from_millis(1500));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let state = rx.borrow_and_update().clone();
                if send_json(&mut socket, &json!({"type": "player", "state": state})).await.is_err() {
                    break;
                }
            }
            _ = ticker.tick() => {
                let version = st.library.version();
                let scan = st.library.scan_state();
                if version != lib_version || scan.scanning != was_scanning {
                    lib_version = version;
                    was_scanning = scan.scanning;
                    let msg = json!({
                        "type": "library",
                        "version": version,
                        "scanning": scan.scanning,
                        "scan_done": scan.done,
                        "scan_total": scan.total,
                    });
                    if send_json(&mut socket, &msg).await.is_err() {
                        break;
                    }
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Ping(payload))) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
        }
    }
}

async fn send_json(socket: &mut WebSocket, value: &Value) -> Result<(), axum::Error> {
    socket.send(Message::Text(value.to_string().into())).await
}

async fn auth_middleware(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let token = st.config.server.token.trim();
    if token.is_empty() {
        return next.run(req).await;
    }
    let path = req.uri().path();
    let protected = path.starts_with("/api") || path == "/ws";
    if !protected {
        return next.run(req).await;
    }
    let header_ok = req
        .headers()
        .get("x-mpvcast-token")
        .and_then(|v| v.to_str().ok())
        .map(|v| v == token)
        .unwrap_or(false);
    let query_ok = query_token(req.uri()).map(|v| v == token).unwrap_or(false);
    if header_ok || query_ok {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "需要访问口令（?token=...）"})),
        )
            .into_response()
    }
}

fn query_token(uri: &Uri) -> Option<String> {
    let query = uri.query()?;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "token" {
            return urlencoding::decode(value).ok().map(|v| v.into_owned());
        }
    }
    None
}

fn title_from_url(url: &str) -> String {
    let path = url.split('?').next().unwrap_or(url);
    let last = path.rsplit('/').next().unwrap_or(path);
    let decoded = urlencoding::decode(last)
        .map(|v| v.into_owned())
        .unwrap_or_else(|_| last.to_string());
    let stem = decoded.rsplit_once('.').map(|(a, _)| a).unwrap_or(&decoded);
    if stem.trim().is_empty() {
        "网络视频".to_string()
    } else {
        stem.to_string()
    }
}

fn not_found(message: &str) -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"error": message}))).into_response()
}

fn bad_request(message: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": message.into()})),
    )
        .into_response()
}

fn conflict(message: impl Into<String>) -> Response {
    (StatusCode::CONFLICT, Json(json!({"error": message.into()}))).into_response()
}

fn forbidden(message: impl Into<String>) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({"error": message.into()})),
    )
        .into_response()
}

fn server_error(err: anyhow::Error) -> Response {
    warn!("API 操作失败: {err:#}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": format!("{err:#}")})),
    )
        .into_response()
}
