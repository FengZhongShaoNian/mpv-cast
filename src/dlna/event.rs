//! GENA 事件订阅。很多手机控制端依赖 LastChange 事件同步播放状态。
use crate::app::AppState;
use crate::dlna::soap;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use reqwest::Method;
use std::time::{Duration, Instant};
use tracing::debug;

const EVENT_TIMEOUT_SECS: u64 = 1800;

pub fn subscribe_response(
    st: &AppState,
    device: &str,
    service: &str,
    headers: &HeaderMap,
) -> Response {
    let sid_header = headers
        .get("SID")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string());
    let timeout = headers
        .get("TIMEOUT")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_timeout)
        .unwrap_or(EVENT_TIMEOUT_SECS);

    // 续订
    if let Some(sid) = sid_header {
        let mut subs = st.dlna.subs.lock().unwrap();
        if let Some(sub) = subs.get_mut(&sid) {
            sub.expiry = Instant::now() + Duration::from_secs(timeout);
            return subscription_ok(&sid, timeout);
        }
        return (StatusCode::PRECONDITION_FAILED, "unknown SID").into_response();
    }

    let nt = headers
        .get("NT")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !nt.eq_ignore_ascii_case("upnp:event") {
        return (StatusCode::PRECONDITION_FAILED, "NT must be upnp:event").into_response();
    }
    let callback = match headers.get("CALLBACK").and_then(|v| v.to_str().ok()) {
        Some(v) => match extract_callback(v) {
            Some(cb) => cb,
            None => return (StatusCode::PRECONDITION_FAILED, "invalid CALLBACK").into_response(),
        },
        None => return (StatusCode::PRECONDITION_FAILED, "missing CALLBACK").into_response(),
    };

    let sid = format!("uuid:{}", uuid::Uuid::new_v4());
    {
        let mut subs = st.dlna.subs.lock().unwrap();
        subs.insert(
            sid.clone(),
            crate::dlna::Subscriber {
                sid: sid.clone(),
                callback,
                device: device.to_string(),
                service: service.to_string(),
                expiry: Instant::now() + Duration::from_secs(timeout),
                seq: 0,
                initialized: false,
                last_event: String::new(),
            },
        );
    }

    // 订阅成功后异步发送初始事件，不阻塞 HTTP 响应。
    let st2 = st.clone();
    let sid2 = sid.clone();
    let device2 = device.to_string();
    let service2 = service.to_string();
    tokio::spawn(async move {
        let body = build_event_body(&st2, &device2, &service2);
        let Some((callback, seq)) = subscriber_target(&st2, &sid2) else {
            return;
        };
        send_notify(&st2, &callback, &sid2, seq, &body).await;
        if let Some(sub) = st2.dlna.subs.lock().unwrap().get_mut(&sid2) {
            sub.initialized = true;
            sub.last_event = body;
            sub.seq = 1;
        }
    });

    subscription_ok(&sid, timeout)
}

pub fn unsubscribe(st: &AppState, headers: &HeaderMap) -> Response {
    let Some(sid) = headers.get("SID").and_then(|v| v.to_str().ok()) else {
        return (StatusCode::PRECONDITION_FAILED, "missing SID").into_response();
    };
    let removed = st.dlna.subs.lock().unwrap().remove(sid.trim()).is_some();
    if removed {
        StatusCode::OK.into_response()
    } else {
        (StatusCode::PRECONDITION_FAILED, "unknown SID").into_response()
    }
}

fn subscription_ok(sid: &str, timeout: u64) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("SID", sid)
        .header("TIMEOUT", format!("Second-{timeout}"))
        .header(header::CONTENT_LENGTH, "0")
        .body(axum::body::Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn parse_timeout(value: &str) -> Option<u64> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("Second-infinite") {
        return Some(86400);
    }
    value
        .strip_prefix("Second-")
        .and_then(|v| v.parse::<u64>().ok())
        .map(|v| v.clamp(60, 86400))
}

fn extract_callback(value: &str) -> Option<String> {
    let start = value.find('<')?;
    let end = value[start..].find('>')? + start;
    let url = value[start + 1..end].trim();
    if url.starts_with("http://") || url.starts_with("https://") {
        Some(url.to_string())
    } else {
        None
    }
}

fn subscriber_target(st: &AppState, sid: &str) -> Option<(String, u32)> {
    let subs = st.dlna.subs.lock().unwrap();
    subs.get(sid).map(|s| (s.callback.clone(), s.seq))
}

/// 状态变化时向订阅者推送 LastChange。
pub async fn event_pump(st: AppState) {
    let mut interval = tokio::time::interval(Duration::from_millis(900));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let avt = build_event_body(&st, "renderer", "AVTransport");
        let rcs = build_event_body(&st, "renderer", "RenderingControl");

        let mut jobs: Vec<(String, String, String, u32, String)> = Vec::new();
        {
            let mut subs = st.dlna.subs.lock().unwrap();
            let now = Instant::now();
            subs.retain(|_, s| s.expiry > now);
            for sub in subs.values_mut() {
                if !sub.initialized {
                    continue;
                }
                let body = match sub.service.as_str() {
                    "AVTransport" => &avt,
                    "RenderingControl" => &rcs,
                    _ => continue,
                };
                if sub.last_event != *body {
                    sub.last_event = body.clone();
                    let seq = sub.seq;
                    sub.seq = sub.seq.wrapping_add(1);
                    jobs.push((
                        sub.callback.clone(),
                        sub.sid.clone(),
                        sub.device.clone(),
                        seq,
                        body.clone(),
                    ));
                }
            }
        }
        for (callback, sid, _device, seq, body) in jobs {
            send_notify(&st, &callback, &sid, seq, &body).await;
        }
    }
}

async fn send_notify(st: &AppState, callback: &str, sid: &str, seq: u32, body: &str) {
    let method = match Method::from_bytes(b"NOTIFY") {
        Ok(m) => m,
        Err(_) => return,
    };
    let result = st
        .http
        .request(method, callback)
        .header("CONTENT-TYPE", "text/xml; charset=\"utf-8\"")
        .header("NT", "upnp:event")
        .header("NTS", "upnp:propchange")
        .header("SID", sid)
        .header("SEQ", seq.to_string())
        .timeout(Duration::from_secs(3))
        .body(body.to_string())
        .send()
        .await;
    match result {
        Ok(resp) => debug!("GENA NOTIFY {sid} seq={seq} -> {}", resp.status()),
        Err(err) => debug!("GENA NOTIFY {sid} 失败: {err}"),
    }
}

pub fn build_event_body(st: &AppState, _device: &str, service: &str) -> String {
    let state = st.player.snapshot();
    let current = st.dlna.current();
    let event_xml = match service {
        "AVTransport" => {
            let transport = if !state.available
                || state.idle
                || (current.uri.is_empty() && state.queue.is_empty())
            {
                "STOPPED"
            } else if state.paused {
                "PAUSED_PLAYBACK"
            } else {
                "PLAYING"
            };
            let duration = soap::format_time(state.duration);
            let tracks = state.queue.len().max(1);
            let current_track = state.index + 1;
            format!(
                r#"<Event xmlns="urn:schemas-upnp-org:metadata-1-0/AVT/"><InstanceID val="0"><TransportState val="{transport}"/><TransportStatus val="OK"/><CurrentTransportActions val="Play,Pause,Stop,Seek,Next,Previous"/><CurrentTrack val="{track}"/><CurrentTrackDuration val="{duration}"/><CurrentMediaDuration val="{duration}"/><CurrentTrackURI val="{uri}"/><CurrentTrackMetaData val="{meta}"/><AVTransportURI val="{uri}"/><AVTransportURIMetaData val="{meta}"/><NextAVTransportURI val="{next_uri}"/><NextAVTransportURIMetaData val="{next_meta}"/><NumberOfTracks val="{tracks}"/><CurrentPlayMode val="NORMAL"/></InstanceID></Event>"#,
                transport = transport,
                track = current_track,
                duration = duration,
                uri = soap::attr_escape(&current.uri),
                meta = soap::attr_escape(&current.metadata),
                next_uri = soap::attr_escape(&current.next_uri),
                next_meta = soap::attr_escape(&current.next_metadata),
                tracks = tracks,
            )
        }
        "RenderingControl" => format!(
            r#"<Event xmlns="urn:schemas-upnp-org:metadata-1-0/RCS/"><InstanceID val="0"><PresetNameList val="FactoryDefaults"/><Volume channel="Master" val="{volume}"/><Mute channel="Master" val="{mute}"/></InstanceID></Event>"#,
            volume = state.volume.round() as i64,
            mute = if state.muted { 1 } else { 0 },
        ),
        _ => String::new(),
    };
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property><LastChange>{}</LastChange></e:property></e:propertyset>"#,
        soap::xml_escape(&event_xml)
    )
}
