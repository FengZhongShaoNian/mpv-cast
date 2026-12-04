//! 轻量级 DLNA/UPnP 实现：
//! * MediaRenderer（手机把视频投到电脑播放，并控制进度/音量）
//! * MediaServer（手机/电视直接浏览电脑上的视频库）
//!
//! 只实现投屏最常用的 AVTransport / RenderingControl / ConnectionManager /
//! ContentDirectory 四个服务，足够对接 BubbleUPnP、nPlayer、VLC、小米/华为等常见手机 App。
pub mod content;
pub mod event;
pub mod scpd;
pub mod soap;
pub mod ssdp;

use crate::app::AppState;
use crate::config::APP_VERSION;
use crate::player::PlayItem;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::Router;
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;
use tracing::debug;

const CONTENT_TYPE_XML: &str = "text/xml; charset=\"utf-8\"";
const UPNP_AVT: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const UPNP_RCS: &str = "urn:schemas-upnp-org:service:RenderingControl:1";
const UPNP_CMS: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";
const UPNP_CDS: &str = "urn:schemas-upnp-org:service:ContentDirectory:1";

#[derive(Clone, Default, Debug)]
pub struct CurrentTransport {
    pub uri: String,
    pub metadata: String,
    pub next_uri: String,
    pub next_metadata: String,
    pub title: String,
}

#[derive(Clone, Debug)]
pub struct Subscriber {
    pub sid: String,
    pub callback: String,
    pub device: String,
    pub service: String,
    pub expiry: Instant,
    pub seq: u32,
    pub initialized: bool,
    pub last_event: String,
}

pub struct DlnaState {
    pub renderer_udn: String,
    pub server_udn: String,
    pub renderer_name: String,
    pub server_name: String,
    current: StdMutex<CurrentTransport>,
    pub subs: StdMutex<HashMap<String, Subscriber>>,
}

impl DlnaState {
    pub fn new(config: &crate::config::Config) -> Arc<Self> {
        let base = config.server.name.trim().to_string();
        Arc::new(Self {
            renderer_udn: config.dlna.renderer_uuid.clone(),
            server_udn: config.dlna.server_uuid.clone(),
            renderer_name: base.clone(),
            server_name: format!("{base} 媒体库"),
            current: StdMutex::new(CurrentTransport::default()),
            subs: StdMutex::new(HashMap::new()),
        })
    }

    pub fn set_current(&self, uri: String, metadata: String, title: String) {
        let mut cur = self.current.lock().unwrap();
        cur.uri = uri;
        cur.metadata = metadata;
        cur.title = title;
        cur.next_uri.clear();
        cur.next_metadata.clear();
    }

    pub fn set_next(&self, uri: String, metadata: String) {
        let mut cur = self.current.lock().unwrap();
        cur.next_uri = uri;
        cur.next_metadata = metadata;
    }

    pub fn clear_current(&self) {
        *self.current.lock().unwrap() = CurrentTransport::default();
    }

    pub fn current(&self) -> CurrentTransport {
        self.current.lock().unwrap().clone()
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/renderer.xml", get(renderer_description))
        .route("/server.xml", get(server_description))
        .route("/scpd/{name}", get(scpd_handler))
        .route("/ctl/{device}/{service}", post(control_handler))
        .route("/event/{device}/{service}", any(event_handler))
}

async fn renderer_description(State(st): State<AppState>) -> Response {
    xml_response(device_description(RendererKind::Renderer, &st, &st.dlna))
}

async fn server_description(State(st): State<AppState>) -> Response {
    xml_response(device_description(RendererKind::Server, &st, &st.dlna))
}

async fn scpd_handler(Path(name): Path<String>) -> Response {
    let name = name.trim_end_matches(".xml");
    match scpd::by_name(name) {
        Some(xml) => xml_response(xml.to_string()),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[derive(Clone, Copy)]
enum RendererKind {
    Renderer,
    Server,
}

fn device_description(kind: RendererKind, st: &AppState, dlna: &DlnaState) -> String {
    let (device_type, udn, name, dlna_doc, services) = match kind {
        RendererKind::Renderer => (
            "urn:schemas-upnp-org:device:MediaRenderer:1",
            &dlna.renderer_udn,
            &dlna.renderer_name,
            "DMR-1.50",
            vec![
                service_entry(UPNP_AVT, "AVTransport", "renderer", true),
                service_entry(UPNP_RCS, "RenderingControl", "renderer", true),
                service_entry(UPNP_CMS, "ConnectionManager", "renderer", false),
            ],
        ),
        RendererKind::Server => (
            "urn:schemas-upnp-org:device:MediaServer:1",
            &dlna.server_udn,
            &dlna.server_name,
            "DMS-1.50",
            vec![
                service_entry(UPNP_CDS, "ContentDirectory", "server", false),
                service_entry(UPNP_CMS, "ConnectionManager", "server", false),
            ],
        ),
    };
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<root xmlns="urn:schemas-upnp-org:device-1-0" xmlns:dlna="urn:schemas-dlna-org:device-1-0">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <device>
    <deviceType>{device_type}</deviceType>
    <friendlyName>{friendly}</friendlyName>
    <manufacturer>mpvcast</manufacturer>
    <modelDescription>Linux DLNA casting player powered by mpv</modelDescription>
    <modelName>mpvcast</modelName>
    <modelNumber>{version}</modelNumber>
    <UDN>uuid:{udn}</UDN>
    <dlna:X_DLNADOC>{dlna_doc}</dlna:X_DLNADOC>
    <iconList>
      <icon><mimetype>image/png</mimetype><width>120</width><height>120</height><depth>24</depth><url>/icon.png</url></icon>
    </iconList>
    <serviceList>{services}</serviceList>
    <presentationURL>{base}/</presentationURL>
  </device>
</root>"#,
        device_type = device_type,
        friendly = soap::xml_escape(name),
        version = APP_VERSION,
        udn = soap::xml_escape(udn),
        dlna_doc = dlna_doc,
        services = services.join(""),
        base = soap::xml_escape(&st.base_url),
    )
}

fn service_entry(service_type: &str, short: &str, device: &str, has_events: bool) -> String {
    let event_url = if has_events {
        format!("/event/{device}/{short}")
    } else {
        String::new()
    };
    format!(
        r#"<service><serviceType>{service_type}</serviceType><serviceId>urn:upnp-org:serviceId:{short}</serviceId><SCPDURL>/scpd/{short}.xml</SCPDURL><controlURL>/ctl/{device}/{short}</controlURL><eventSubURL>{event_url}</eventSubURL></service>"#
    )
}

fn xml_response(body: String) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, CONTENT_TYPE_XML)
        .header("EXT", "")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn soap_ok(service: &str, action: &str, inner: String) -> Response {
    xml_response(soap::response(service, action, &inner))
}

fn soap_error(code: u32, message: &str) -> Response {
    Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .header(header::CONTENT_TYPE, CONTENT_TYPE_XML)
        .header("EXT", "")
        .body(Body::from(soap::fault(code, message)))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn args_inner(pairs: &[(&str, String)]) -> String {
    let mut out = String::new();
    for (k, v) in pairs {
        out.push_str(&format!("<{k}>{}</{k}>", soap::xml_escape(v)));
    }
    out
}

async fn control_handler(
    State(st): State<AppState>,
    Path((device, service)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(service_urn) = service_urn(&device, &service) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let soap_action = headers
        .get("SOAPACTION")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .to_string();
    let action = soap_action
        .split('#')
        .nth(1)
        .unwrap_or(soap_action.as_str())
        .to_string();
    if action.is_empty() {
        return soap_error(401, "缺少 SOAPACTION");
    }
    let body = String::from_utf8_lossy(&body);
    let args = soap::parse_action_args(&body, &action);
    debug!("DLNA {device}/{service} {action}");

    let result: Result<String, (u32, String)> = match (device.as_str(), service.as_str()) {
        ("renderer", "AVTransport") => av_transport(&st, &action, &args).await,
        ("renderer", "RenderingControl") => rendering_control(&st, &action, &args).await,
        ("renderer", "ConnectionManager") | ("server", "ConnectionManager") => {
            connection_manager(&st, &device, &action, &args)
        }
        ("server", "ContentDirectory") => content_directory(&st, &action, &args),
        _ => Err((401, "Invalid Action".to_string())),
    };
    match result {
        Ok(inner) => soap_ok(service_urn, &action, inner),
        Err((code, msg)) => soap_error(code, &msg),
    }
}

fn service_urn(device: &str, service: &str) -> Option<&'static str> {
    match (device, service) {
        ("renderer", "AVTransport") => Some(UPNP_AVT),
        ("renderer", "RenderingControl") => Some(UPNP_RCS),
        ("renderer", "ConnectionManager") => Some(UPNP_CMS),
        ("server", "ContentDirectory") => Some(UPNP_CDS),
        ("server", "ConnectionManager") => Some(UPNP_CMS),
        _ => None,
    }
}

fn arg<'a>(args: &'a HashMap<String, String>, key: &str) -> &'a str {
    args.get(key).map(String::as_str).unwrap_or("").trim()
}

async fn av_transport(
    st: &AppState,
    action: &str,
    args: &HashMap<String, String>,
) -> Result<String, (u32, String)> {
    match action {
        "SetAVTransportURI" => {
            let metadata = args.get("CurrentURIMetaData").cloned().unwrap_or_default();
            let didl = soap::parse_didl(&metadata);
            let mut uri = arg(args, "CurrentURI").to_string();
            if uri.is_empty() {
                if let Some(from_didl) = didl.res.clone() {
                    uri = from_didl;
                }
            }
            if uri.is_empty() {
                st.dlna.clear_current();
                let _ = st.player.stop().await;
                return Ok(String::new());
            }
            if !is_http_url(&uri) {
                return Err((714, "只支持 http/https 视频地址".to_string()));
            }
            let title = title_for_uri(st, &uri, &didl);
            let duration = didl.duration.as_deref().and_then(soap::parse_time);
            st.dlna
                .set_current(uri.clone(), metadata.clone(), title.clone());
            let item = PlayItem {
                id: None,
                title,
                url: uri,
                duration,
                source: "dlna".to_string(),
            };
            st.player
                .play_queue(vec![item], 0, st.config.dlna.autoplay, "dlna")
                .await
                .map_err(|e| (501, format!("播放失败：{e}")))?;
            Ok(String::new())
        }
        "SetNextAVTransportURI" => {
            let uri = arg(args, "NextURI").to_string();
            if !uri.is_empty() && !is_http_url(&uri) {
                return Err((714, "只支持 http/https 视频地址".to_string()));
            }
            let meta = args.get("NextURIMetaData").cloned().unwrap_or_default();
            st.dlna.set_next(uri, meta);
            Ok(String::new())
        }
        "Play" => {
            let current = st.dlna.current();
            let snapshot = st.player.snapshot();
            if current.uri.is_empty() && snapshot.queue.is_empty() {
                return Err((701, "当前没有可播放的媒体".to_string()));
            }
            if snapshot.source != "dlna" && !current.uri.is_empty() {
                let didl = soap::parse_didl(&current.metadata);
                let title = title_for_uri(st, &current.uri, &didl);
                let duration = didl.duration.as_deref().and_then(soap::parse_time);
                st.dlna
                    .set_current(current.uri.clone(), current.metadata.clone(), title.clone());
                let item = PlayItem {
                    id: None,
                    title,
                    url: current.uri,
                    duration,
                    source: "dlna".to_string(),
                };
                st.player
                    .play_queue(vec![item], 0, true, "dlna")
                    .await
                    .map_err(|e| (501, e.to_string()))?;
            } else {
                st.player.play().await.map_err(|e| (501, e.to_string()))?;
            }
            Ok(String::new())
        }
        "Pause" => {
            st.player.pause().await.map_err(|e| (501, e.to_string()))?;
            Ok(String::new())
        }
        "Stop" => {
            let _ = st.player.stop().await;
            Ok(String::new())
        }
        "Seek" => {
            let unit = arg(args, "Unit").to_ascii_uppercase();
            let target = arg(args, "Target");
            if unit == "TRACK_NR" {
                return Ok(String::new());
            }
            let Some(seconds) = soap::parse_time(target) else {
                return Err((711, "无法解析 Seek Target".to_string()));
            };
            st.player
                .seek_abs(seconds)
                .await
                .map_err(|e| (501, e.to_string()))?;
            Ok(String::new())
        }
        "Next" => {
            let cur = st.dlna.current();
            if !cur.next_uri.is_empty() {
                let didl = soap::parse_didl(&cur.next_metadata);
                let title = title_for_uri(st, &cur.next_uri, &didl);
                let duration = didl.duration.as_deref().and_then(soap::parse_time);
                let next_uri = cur.next_uri.clone();
                let next_meta = cur.next_metadata.clone();
                st.dlna
                    .set_current(next_uri.clone(), next_meta, title.clone());
                let item = PlayItem {
                    id: None,
                    title,
                    url: next_uri,
                    duration,
                    source: "dlna".to_string(),
                };
                st.player
                    .play_queue(vec![item], 0, true, "dlna")
                    .await
                    .map_err(|e| (501, e.to_string()))?;
            } else {
                st.player.next().await.map_err(|e| (501, e.to_string()))?;
            }
            Ok(String::new())
        }
        "Previous" => {
            st.player
                .previous()
                .await
                .map_err(|e| (501, e.to_string()))?;
            Ok(String::new())
        }
        "GetTransportInfo" => {
            let state = st.player.snapshot();
            let transport = transport_state(&state);
            Ok(args_inner(&[
                ("CurrentTransportState", transport.to_string()),
                ("CurrentTransportStatus", "OK".to_string()),
                ("CurrentSpeed", "1".to_string()),
            ]))
        }
        "GetPositionInfo" => {
            let state = st.player.snapshot();
            let cur = st.dlna.current();
            Ok(args_inner(&[
                ("Track", (state.index + 1).to_string()),
                ("TrackDuration", soap::format_time(state.duration)),
                ("TrackMetaData", cur.metadata.clone()),
                ("TrackURI", cur.uri.clone()),
                ("RelTime", soap::format_time(state.position)),
                ("AbsTime", soap::format_time(state.position)),
                ("RelCount", "2147483647".to_string()),
                ("AbsCount", "2147483647".to_string()),
            ]))
        }
        "GetMediaInfo" => {
            let state = st.player.snapshot();
            let cur = st.dlna.current();
            let tracks = state.queue.len().max(1);
            Ok(args_inner(&[
                ("NrTracks", tracks.to_string()),
                ("MediaDuration", soap::format_time(state.duration)),
                ("CurrentURI", cur.uri.clone()),
                ("CurrentURIMetaData", cur.metadata.clone()),
                ("NextURI", cur.next_uri.clone()),
                ("NextURIMetaData", cur.next_metadata.clone()),
                ("PlayMedium", "NETWORK".to_string()),
                ("RecordMedium", "NOT_IMPLEMENTED".to_string()),
                ("WriteStatus", "NOT_IMPLEMENTED".to_string()),
            ]))
        }
        "GetDeviceCapabilities" => Ok(args_inner(&[
            ("PlayMedia", "NETWORK".to_string()),
            ("RecMedia", "NOT_IMPLEMENTED".to_string()),
            ("RecQualityModes", "NOT_IMPLEMENTED".to_string()),
        ])),
        "GetTransportSettings" => Ok(args_inner(&[
            ("PlayMode", "NORMAL".to_string()),
            ("RecQualityMode", "NOT_IMPLEMENTED".to_string()),
        ])),
        "GetCurrentTransportActions" => Ok(args_inner(&[(
            "Actions",
            "Play,Pause,Stop,Seek,Next,Previous".to_string(),
        )])),
        "SetPlayMode" => Ok(String::new()),
        _ => Err((401, format!("Invalid Action: {action}"))),
    }
}

fn transport_state(state: &crate::player::PlayerState) -> &'static str {
    if !state.available || state.idle {
        "STOPPED"
    } else if state.paused {
        "PAUSED_PLAYBACK"
    } else {
        "PLAYING"
    }
}

async fn rendering_control(
    st: &AppState,
    action: &str,
    args: &HashMap<String, String>,
) -> Result<String, (u32, String)> {
    match action {
        "GetVolume" => {
            let state = st.player.snapshot();
            let volume = state.volume.round().clamp(0.0, 100.0) as u32;
            Ok(args_inner(&[("CurrentVolume", volume.to_string())]))
        }
        "SetVolume" => {
            let volume: f64 = arg(args, "DesiredVolume")
                .parse()
                .map_err(|_| (402, "无效的音量值".to_string()))?;
            st.player
                .set_volume(volume)
                .await
                .map_err(|e| (501, e.to_string()))?;
            Ok(String::new())
        }
        "GetMute" => {
            let state = st.player.snapshot();
            Ok(args_inner(&[(
                "CurrentMute",
                if state.muted { "1" } else { "0" }.to_string(),
            )]))
        }
        "SetMute" => {
            let value = arg(args, "DesiredMute");
            let mute = matches!(value, "1" | "true" | "yes" | "on");
            st.player
                .set_mute(mute)
                .await
                .map_err(|e| (501, e.to_string()))?;
            Ok(String::new())
        }
        "ListPresets" => Ok(args_inner(&[(
            "CurrentPresetNameList",
            "FactoryDefaults".to_string(),
        )])),
        "SelectPreset" => Ok(String::new()),
        _ => Err((401, format!("Invalid Action: {action}"))),
    }
}

fn source_protocols() -> String {
    [
        "video/mp4",
        "video/x-matroska",
        "video/webm",
        "video/x-msvideo",
        "video/quicktime",
        "video/mp2t",
        "video/mpeg",
        "video/ogg",
        "video/x-flv",
        "video/x-ms-wmv",
        "video/3gpp",
        "audio/mpeg",
        "audio/flac",
        "audio/wav",
        "audio/ogg",
        "image/jpeg",
        "image/png",
    ]
    .iter()
    .map(|m| format!("http-get:*:{m}:*"))
    .collect::<Vec<_>>()
    .join(",")
}

fn connection_manager(
    st: &AppState,
    device: &str,
    action: &str,
    _args: &HashMap<String, String>,
) -> Result<String, (u32, String)> {
    match action {
        "GetProtocolInfo" => {
            let (source, sink) = if device == "server" {
                (source_protocols(), String::new())
            } else {
                (String::new(), source_protocols())
            };
            Ok(args_inner(&[("Source", source), ("Sink", sink)]))
        }
        "GetCurrentConnectionIDs" => Ok(args_inner(&[("ConnectionIDs", "0".to_string())])),
        "GetCurrentConnectionInfo" => Ok(args_inner(&[
            ("RcsID", "-1".to_string()),
            ("AVTransportID", "0".to_string()),
            ("ProtocolInfo", String::new()),
            ("PeerConnectionManager", String::new()),
            ("PeerConnectionID", "-1".to_string()),
            (
                "Direction",
                if device == "server" {
                    "Output"
                } else {
                    "Input"
                }
                .to_string(),
            ),
            ("Status", "OK".to_string()),
        ])),
        _ => {
            let _ = st;
            Err((401, format!("Invalid Action: {action}")))
        }
    }
}

fn content_directory(
    st: &AppState,
    action: &str,
    args: &HashMap<String, String>,
) -> Result<String, (u32, String)> {
    match action {
        "GetSearchCapabilities" => Ok(args_inner(&[(
            "SearchCaps",
            "dc:title,upnp:class".to_string(),
        )])),
        "GetSortCapabilities" => Ok(args_inner(&[(
            "SortCaps",
            "dc:title,dc:date,upnp:class".to_string(),
        )])),
        "GetSystemUpdateID" => Ok(args_inner(&[("Id", st.library.version().to_string())])),
        "Browse" => {
            let object_id = arg(args, "ObjectID");
            let flag = arg(args, "BrowseFlag");
            let start: usize = arg(args, "StartingIndex").parse().unwrap_or(0);
            let count: usize = arg(args, "RequestedCount").parse().unwrap_or(0);
            let sort = arg(args, "SortCriteria");
            let result = content::browse(st, object_id, flag, start, count, sort)?;
            Ok(args_inner(&[
                ("Result", result.didl),
                ("NumberReturned", result.returned.to_string()),
                ("TotalMatches", result.total.to_string()),
                ("UpdateID", result.update_id.to_string()),
            ]))
        }
        "Search" => {
            let criteria = arg(args, "SearchCriteria");
            let start: usize = arg(args, "StartingIndex").parse().unwrap_or(0);
            let count: usize = arg(args, "RequestedCount").parse().unwrap_or(0);
            let sort = arg(args, "SortCriteria");
            let result = content::search(st, criteria, start, count, sort)?;
            Ok(args_inner(&[
                ("Result", result.didl),
                ("NumberReturned", result.returned.to_string()),
                ("TotalMatches", result.total.to_string()),
                ("UpdateID", result.update_id.to_string()),
            ]))
        }
        _ => Err((401, format!("Invalid Action: {action}"))),
    }
}

async fn event_handler(
    State(st): State<AppState>,
    Path((device, service)): Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if service_urn(&device, &service).is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    match method.as_str() {
        "SUBSCRIBE" => event::subscribe_response(&st, &device, &service, &headers),
        "UNSUBSCRIBE" => event::unsubscribe(&st, &headers),
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

fn title_for_uri(st: &AppState, uri: &str, didl: &soap::DidlInfo) -> String {
    if let Some(title) = didl.title.as_ref().filter(|t| !t.trim().is_empty()) {
        return title.trim().to_string();
    }
    let path = uri.split('?').next().unwrap_or(uri);
    if let Some(pos) = path.find("/media/") {
        let id = &path[pos + 7..];
        if !id.is_empty() && !id.contains('/') {
            if let Some(item) = st.library.get(id) {
                return item.title;
            }
        }
    }
    title_from_url(uri)
}

fn is_http_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn title_from_url(url: &str) -> String {
    let path = url.split('?').next().unwrap_or(url);
    let last = path.rsplit('/').next().unwrap_or(path);
    let decoded = urlencoding::decode(last)
        .map(|c| c.to_string())
        .unwrap_or_else(|_| last.to_string());
    let stem = decoded.rsplit_once('.').map(|(a, _)| a).unwrap_or(&decoded);
    if stem.trim().is_empty() {
        "手机投屏视频".to_string()
    } else {
        stem.to_string()
    }
}

pub fn status_json(st: &AppState) -> serde_json::Value {
    json!({
        "renderer": {
            "friendly_name": st.dlna.renderer_name.clone(),
            "udn": st.dlna.renderer_udn.clone(),
            "description_url": format!("{}/renderer.xml", st.base_url),
        },
        "server": {
            "friendly_name": st.dlna.server_name.clone(),
            "udn": st.dlna.server_udn.clone(),
            "description_url": format!("{}/server.xml", st.base_url),
        }
    })
}
