//! SSDP 发现：让手机/电视能在“投屏”列表里看到本机。
use crate::config::APP_VERSION;
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tracing::{debug, info, warn};

const SSDP_MULTICAST: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const SSDP_PORT: u16 = 1900;
const MAX_AGE: u32 = 1800;

#[derive(Clone, Debug)]
pub struct SsdpDevice {
    pub udn: String,
    pub device_type: String,
    pub services: Vec<String>,
    pub location: String,
}

#[derive(Clone, Debug)]
pub struct SsdpConfig {
    pub local_ip: String,
    pub devices: Vec<SsdpDevice>,
}

#[derive(Clone, Debug)]
struct Target {
    nt: String,
    usn: String,
    location: String,
}

/// 枚举本机非回环 IPv4 地址。
pub fn local_ipv4_addresses() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            match iface.addr {
                if_addrs::IfAddr::V4(v4) => {
                    if !v4.ip.is_loopback() && !v4.ip.is_link_local() {
                        out.push(v4.ip);
                    }
                }
                if_addrs::IfAddr::V6(_) => {}
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

pub fn detect_lan_ip() -> String {
    // 优先使用默认路由对应的地址，避免选到 docker0 / VPN 等虚拟网卡。
    let mut candidates: Vec<(String, Ipv4Addr)> = Vec::new();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            let name = iface.name.to_ascii_lowercase();
            if name.starts_with("docker")
                || name.starts_with("veth")
                || name.starts_with("br-")
                || name.starts_with("virbr")
                || name.starts_with("tun")
                || name.starts_with("tap")
            {
                continue;
            }
            if let if_addrs::IfAddr::V4(v4) = iface.addr {
                if !v4.ip.is_loopback() && !v4.ip.is_link_local() {
                    candidates.push((iface.name, v4.ip));
                }
            }
        }
    }
    if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
        // UDP connect 不会真正发包，但会让内核选出默认路由的源地址。
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(std::net::SocketAddr::V4(addr)) = sock.local_addr() {
                let ip = *addr.ip();
                if !ip.is_loopback() && !ip.is_link_local() {
                    if let Some((_, name)) = candidates.iter().find(|(_, cand)| *cand == ip) {
                        tracing::debug!("使用默认路由网卡 {name} ({ip})");
                    }
                    return ip.to_string();
                }
            }
        }
    }
    candidates
        .into_iter()
        .map(|(_, ip)| ip)
        .next()
        .map(|ip| ip.to_string())
        .or_else(|| {
            local_ipv4_addresses()
                .into_iter()
                .next()
                .map(|ip| ip.to_string())
        })
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

fn build_socket(interfaces: &[Ipv4Addr]) -> std::io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    {
        let _ = socket.set_reuse_port(true);
    }
    socket.bind(&SocketAddr::from(([0, 0, 0, 0], SSDP_PORT)).into())?;
    socket.set_nonblocking(true)?;
    socket.set_multicast_loop_v4(true)?;
    socket.set_multicast_ttl_v4(4)?;
    if let Some(first) = interfaces.first() {
        let _ = socket.set_multicast_if_v4(first);
    }
    let mut joined = 0;
    for ip in interfaces {
        if socket.join_multicast_v4(&SSDP_MULTICAST, ip).is_ok() {
            joined += 1;
        }
    }
    if joined == 0 {
        let _ = socket.join_multicast_v4(&SSDP_MULTICAST, &Ipv4Addr::UNSPECIFIED);
    }
    let std_socket: std::net::UdpSocket = socket.into();
    UdpSocket::from_std(std_socket)
}

fn targets(cfg: &SsdpConfig) -> Vec<Target> {
    let mut out = Vec::new();
    for dev in &cfg.devices {
        let udn = dev.udn.trim().trim_start_matches("uuid:").to_string();
        let uuid = format!("uuid:{udn}");
        out.push(Target {
            nt: uuid.clone(),
            usn: uuid.clone(),
            location: dev.location.clone(),
        });
        out.push(Target {
            nt: "upnp:rootdevice".to_string(),
            usn: format!("{uuid}::upnp:rootdevice"),
            location: dev.location.clone(),
        });
        out.push(Target {
            nt: dev.device_type.clone(),
            usn: format!("{uuid}::{}", dev.device_type),
            location: dev.location.clone(),
        });
        for svc in &dev.services {
            out.push(Target {
                nt: svc.clone(),
                usn: format!("{uuid}::{svc}"),
                location: dev.location.clone(),
            });
        }
    }
    out
}

pub async fn run(cfg: SsdpConfig, mut shutdown: watch::Receiver<bool>) {
    let mut interfaces = local_ipv4_addresses();
    // 把对外地址对应的网卡排在第一，multicast 发送优先走它。
    if let Ok(preferred) = cfg.local_ip.parse::<Ipv4Addr>() {
        if let Some(pos) = interfaces.iter().position(|ip| *ip == preferred) {
            interfaces.swap(0, pos);
        }
    }
    let socket = match build_socket(&interfaces) {
        Ok(s) => Arc::new(s),
        Err(err) => {
            warn!("SSDP 启动失败（端口 1900 可能被占用）: {err}");
            return;
        }
    };
    info!(
        "SSDP 已启动，局域网地址 {}，共广播 {} 个设备/服务",
        cfg.local_ip,
        cfg.devices.len()
    );

    for _ in 0..3 {
        send_alive(&socket, &cfg).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    let mut buf = vec![0u8; 8192];
    let mut ticker = tokio::time::interval(Duration::from_secs(600));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    send_byebye(&socket, &cfg).await;
                    info!("SSDP 已停止");
                    return;
                }
            }
            _ = ticker.tick() => {
                send_alive(&socket, &cfg).await;
            }
            result = socket.recv_from(&mut buf) => {
                match result {
                    Ok((n, src)) => {
                        let text = String::from_utf8_lossy(&buf[..n]);
                        handle_packet(&socket, &cfg, &text, src).await;
                    }
                    Err(err) => {
                        debug!("SSDP 接收错误: {err}");
                    }
                }
            }
        }
    }
}

async fn handle_packet(socket: &UdpSocket, cfg: &SsdpConfig, text: &str, src: SocketAddr) {
    let mut lines = text.lines();
    let Some(first) = lines.next() else { return };
    if !first.to_ascii_uppercase().starts_with("M-SEARCH") {
        return;
    }
    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let man = headers.get("man").cloned().unwrap_or_default();
    if !man.contains("ssdp:discover") {
        return;
    }
    let st = headers.get("st").cloned().unwrap_or_default();
    if st.is_empty() {
        return;
    }
    let mx = headers
        .get("mx")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1)
        .clamp(1, 5);
    if st.eq_ignore_ascii_case("ssdp:all") {
        // 稍微错开一点，避免和路由器/其他设备的响应撞在一起。
        tokio::time::sleep(Duration::from_millis(20 + mx * 5)).await;
        for target in targets(cfg) {
            send_response(socket, &target, &target.nt, src).await;
        }
    } else if let Some(target) = targets(cfg)
        .into_iter()
        .find(|t| t.nt.eq_ignore_ascii_case(&st) || t.usn.eq_ignore_ascii_case(&st))
    {
        send_response(socket, &target, &st, src).await;
    }
}

async fn send_response(socket: &UdpSocket, target: &Target, st: &str, src: SocketAddr) {
    let msg = format!(
        "HTTP/1.1 200 OK\r\n\
         CACHE-CONTROL: max-age={MAX_AGE}\r\n\
         DATE: {date}\r\n\
         EXT:\r\n\
         LOCATION: {location}\r\n\
         SERVER: Linux/1.0 UPnP/1.1 mpvcast/{version}\r\n\
         ST: {st}\r\n\
         USN: {usn}\r\n\
         BOOTID.UPNP.ORG: 1\r\n\
         CONFIGID.UPNP.ORG: 1\r\n\
         \r\n",
        date = http_date(),
        location = target.location,
        version = APP_VERSION,
        st = st,
        usn = target.usn,
    );
    if let Err(err) = socket.send_to(msg.as_bytes(), src).await {
        debug!("SSDP 响应发送失败: {err}");
    }
}

async fn send_alive(socket: &UdpSocket, cfg: &SsdpConfig) {
    let dest = SocketAddr::V4(SocketAddrV4::new(SSDP_MULTICAST, SSDP_PORT));
    for target in targets(cfg) {
        let msg = format!(
            "NOTIFY * HTTP/1.1\r\n\
             HOST: 239.255.255.250:1900\r\n\
             CACHE-CONTROL: max-age={MAX_AGE}\r\n\
             DATE: {date}\r\n\
             LOCATION: {location}\r\n\
             NT: {nt}\r\n\
             NTS: ssdp:alive\r\n\
             SERVER: Linux/1.0 UPnP/1.1 mpvcast/{version}\r\n\
             USN: {usn}\r\n\
             BOOTID.UPNP.ORG: 1\r\n\
             CONFIGID.UPNP.ORG: 1\r\n\
             \r\n",
            date = http_date(),
            location = target.location,
            nt = target.nt,
            version = APP_VERSION,
            usn = target.usn,
        );
        if let Err(err) = socket.send_to(msg.as_bytes(), dest).await {
            debug!("SSDP NOTIFY 发送失败: {err}");
        }
    }
}

async fn send_byebye(socket: &UdpSocket, cfg: &SsdpConfig) {
    let dest = SocketAddr::V4(SocketAddrV4::new(SSDP_MULTICAST, SSDP_PORT));
    for target in targets(cfg) {
        let msg = format!(
            "NOTIFY * HTTP/1.1\r\n\
             HOST: 239.255.255.250:1900\r\n\
             NT: {nt}\r\n\
             NTS: ssdp:byebye\r\n\
             USN: {usn}\r\n\
             BOOTID.UPNP.ORG: 1\r\n\
             CONFIGID.UPNP.ORG: 1\r\n\
             \r\n",
            nt = target.nt,
            usn = target.usn,
        );
        let _ = socket.send_to(msg.as_bytes(), dest).await;
    }
}

fn http_date() -> String {
    chrono::Utc::now()
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string()
}
