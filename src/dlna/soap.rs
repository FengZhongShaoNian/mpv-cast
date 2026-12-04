//! 极简 UPnP SOAP / DIDL-Lite 工具集。
use quick_xml::events::Event;
use quick_xml::Reader;
use std::collections::HashMap;

pub const SOAP_ENV: &str = "http://schemas.xmlsoap.org/soap/envelope/";
pub const ENCODING_STYLE: &str = "http://schemas.xmlsoap.org/soap/encoding/";

pub fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn attr_escape(input: &str) -> String {
    xml_escape(input)
}

pub fn local_name(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    s.rsplit(':').next().unwrap_or(&s).to_string()
}

/// 从 SOAP Body 中提取 `<ActionName>` 的直接子元素文本参数。
pub fn parse_action_args(xml: &str, action: &str) -> HashMap<String, String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut stack: Vec<String> = Vec::new();
    let mut args: HashMap<String, String> = HashMap::new();
    let mut current: Option<(String, String)> = None;
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = local_name(e.name().as_ref());
                let parent_is_action = stack.last().map(|s| s == action).unwrap_or(false);
                if parent_is_action {
                    current = Some((name.clone(), String::new()));
                }
                stack.push(name);
            }
            Ok(Event::Empty(e)) => {
                let name = local_name(e.name().as_ref());
                if stack.last().map(|s| s == action).unwrap_or(false) {
                    args.insert(name, String::new());
                }
            }
            Ok(Event::Text(e)) => {
                if let Some((_, value)) = current.as_mut() {
                    if let Ok(text) = e.unescape() {
                        value.push_str(&text);
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if let Some((_, value)) = current.as_mut() {
                    value.push_str(&String::from_utf8_lossy(&e.into_inner()));
                }
            }
            Ok(Event::End(e)) => {
                let name = local_name(e.name().as_ref());
                if let Some((cur_name, value)) = current.take() {
                    if cur_name == name {
                        args.insert(cur_name, value);
                    } else {
                        current = Some((cur_name, value));
                    }
                }
                stack.pop();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    args
}

#[derive(Clone, Debug, Default)]
pub struct DidlInfo {
    pub title: Option<String>,
    pub res: Option<String>,
    pub protocol_info: Option<String>,
    pub duration: Option<String>,
}

/// 解析手机投屏时携带的 DIDL-Lite 元数据（标题 / 资源地址 / 时长）。
pub fn parse_didl(metadata: &str) -> DidlInfo {
    let metadata = maybe_unescape(metadata);
    if !metadata.contains('<') {
        return DidlInfo::default();
    }
    let mut info = DidlInfo {
        title: extract_element_text(&metadata, "title"),
        res: extract_element_text(&metadata, "res"),
        ..Default::default()
    };
    // 解析第一个 <res> 的属性；duration 也可能来自 upnp:duration 之类的写法。
    let mut reader = Reader::from_str(&metadata);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut found_res = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = local_name(e.name().as_ref());
                if name == "res" && !found_res {
                    found_res = true;
                    for attr in e.attributes().flatten() {
                        let key = local_name(attr.key.as_ref()).to_ascii_lowercase();
                        let value = String::from_utf8_lossy(&attr.value).to_string();
                        match key.as_str() {
                            "protocolinfo" => info.protocol_info = Some(value),
                            "duration" => info.duration = Some(value),
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    info
}

fn extract_element_text(xml: &str, tag: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut depth = 0usize;
    let mut collecting = false;
    let mut out = String::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = local_name(e.name().as_ref());
                if collecting {
                    depth += 1;
                } else if name == tag {
                    collecting = true;
                    depth = 1;
                }
            }
            Ok(Event::Text(e)) => {
                if collecting {
                    if let Ok(text) = e.unescape() {
                        out.push_str(&text);
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if collecting {
                    out.push_str(&String::from_utf8_lossy(&e.into_inner()));
                }
            }
            Ok(Event::End(e)) => {
                if collecting {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        let name = local_name(e.name().as_ref());
                        if name == tag {
                            let text = out.trim().to_string();
                            return if text.is_empty() { None } else { Some(text) };
                        }
                        collecting = false;
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

fn maybe_unescape(input: &str) -> String {
    let mut out = input.to_string();
    for _ in 0..2 {
        if out.trim_start().starts_with("&lt;") {
            out = unescape_basic(&out);
        } else {
            break;
        }
    }
    out
}

fn unescape_basic(input: &str) -> String {
    input
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

pub fn response(service: &str, action: &str, inner: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="{SOAP_ENV}" s:encodingStyle="{ENCODING_STYLE}">
  <s:Body>
    <u:{action}Response xmlns:u="{service}">{inner}</u:{action}Response>
  </s:Body>
</s:Envelope>"#
    )
}

pub fn fault(code: u32, description: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="{SOAP_ENV}" s:encodingStyle="{ENCODING_STYLE}">
  <s:Body>
    <s:Fault>
      <faultcode>s:Client</faultcode>
      <faultstring>UPnPError</faultstring>
      <detail>
        <UPnPError xmlns="urn:schemas-upnp-org:control-1-0">
          <errorCode>{code}</errorCode>
          <errorDescription>{}</errorDescription>
        </UPnPError>
      </detail>
    </s:Fault>
  </s:Body>
</s:Envelope>"#,
        xml_escape(description)
    )
}

/// 秒 -> `HH:MM:SS`
pub fn format_time(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "00:00:00".to_string();
    }
    let total = seconds as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

/// `HH:MM:SS(.mmm)` / `MM:SS` / 秒数 -> 秒
pub fn parse_time(input: &str) -> Option<f64> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }
    if let Ok(v) = input.parse::<f64>() {
        return Some(v);
    }
    let parts: Vec<&str> = input.split(':').collect();
    let (h, m, s) = match parts.len() {
        3 => (
            parts[0].parse::<f64>().ok()?,
            parts[1].parse::<f64>().ok()?,
            parts[2].parse::<f64>().ok()?,
        ),
        2 => (
            0.0,
            parts[0].parse::<f64>().ok()?,
            parts[1].parse::<f64>().ok()?,
        ),
        _ => return None,
    };
    Some(h * 3600.0 + m * 60.0 + s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_didl() {
        let didl = r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/"><item id="1" parentID="0" restricted="1"><dc:title>测试 &amp; 视频</dc:title><res protocolInfo="http-get:*:video/mp4:*" duration="0:12:34">http://192.168.1.2/a.mp4</res></item></DIDL-Lite>"#;
        let info = parse_didl(didl);
        assert_eq!(info.title.as_deref(), Some("测试 & 视频"));
        assert_eq!(info.res.as_deref(), Some("http://192.168.1.2/a.mp4"));
        assert_eq!(info.duration.as_deref(), Some("0:12:34"));
    }

    #[test]
    fn parses_soap() {
        let body = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:SetAVTransportURI xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID><CurrentURI>http://x/y.mp4</CurrentURI><CurrentURIMetaData>&lt;DIDL-Lite&gt;&lt;item&gt;&lt;dc:title&gt;T&lt;/dc:title&gt;&lt;/item&gt;&lt;/DIDL-Lite&gt;</CurrentURIMetaData></u:SetAVTransportURI></s:Body></s:Envelope>"#;
        let args = parse_action_args(body, "SetAVTransportURI");
        assert_eq!(
            args.get("CurrentURI").map(String::as_str),
            Some("http://x/y.mp4")
        );
        assert!(args
            .get("CurrentURIMetaData")
            .unwrap()
            .contains("<dc:title>"));
    }

    #[test]
    fn time_roundtrip() {
        assert_eq!(format_time(3725.0), "01:02:05");
        assert_eq!(parse_time("01:02:05"), Some(3725.0));
        assert_eq!(parse_time("2:03"), Some(123.0));
    }
}
