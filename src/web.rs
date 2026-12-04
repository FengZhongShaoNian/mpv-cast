use crate::app::AppState;
use crate::config::{mime_for, APP_VERSION};
use crate::library::MediaItem;
use crate::player::PlayItem;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Request, State};
use axum::http::{header, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::{get, post};
use axum::Router;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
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

fn bad_request(message: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": message}))).into_response()
}

fn server_error(err: anyhow::Error) -> Response {
    warn!("API 操作失败: {err:#}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": format!("{err:#}")})),
    )
        .into_response()
}
