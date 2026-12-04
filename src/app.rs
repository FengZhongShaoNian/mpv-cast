use crate::config::{cache_dir, Config};
use crate::dlna::{ssdp, DlnaState};
use crate::library::Library;
use crate::player::Player;
use crate::thumbs::Thumbnailer;
use crate::web;
use anyhow::{Context, Result};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::watch;
use tracing::{info, warn};

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub library: Arc<Library>,
    pub player: Player,
    pub thumbs: Arc<Thumbnailer>,
    pub dlna: Arc<DlnaState>,
    pub library_admin: Arc<tokio::sync::Mutex<()>>,
    pub http: reqwest::Client,
    pub base_url: String,
    pub local_ip: String,
    pub port: u16,
    pub started_at: Instant,
    pub shutdown_tx: Arc<watch::Sender<bool>>,
    pub config_path: PathBuf,
}

impl AppState {
    pub async fn build(config: Arc<Config>, config_path: PathBuf, port: u16) -> Result<AppState> {
        let cache = cache_dir();
        std::fs::create_dir_all(&cache)
            .with_context(|| format!("创建缓存目录失败: {}", cache.display()))?;

        let local_ip = if !config.server.public_url.trim().is_empty() {
            // public_url 由用户显式覆盖，local_ip 仅用于状态展示。
            ssdp::detect_lan_ip()
        } else if config.server.bind == "0.0.0.0" || config.server.bind == "::" {
            ssdp::detect_lan_ip()
        } else {
            config.server.bind.clone()
        };
        let base_url = if config.server.public_url.trim().is_empty() {
            format!("http://{local_ip}:{port}")
        } else {
            config.server.public_url.trim_end_matches('/').to_string()
        };

        let roots = config.root_paths();
        if roots.is_empty() {
            warn!("视频库还没有配置文件夹，可在网页中点击「文件夹」添加");
        }
        let library = Arc::new(Library::new(
            roots,
            cache.join("library.json"),
            cache.join("thumbs"),
            config.library.extensions.clone(),
            config.library.ffprobe_path.clone(),
            config.library.follow_links,
        )?);
        if config.library.scan_on_start {
            library.start_scan();
        }

        let player = Player::new(config.player.clone(), &cache);
        if let Err(err) = player.start().await {
            warn!("播放器初始化失败（视频库和网页仍可使用）: {err:#}");
        }
        let thumbs = Arc::new(Thumbnailer::new(
            config.library.ffmpeg_path.clone(),
            cache.join("thumbs"),
        ));
        let http = reqwest::Client::builder()
            .user_agent(format!("mpvcast/{}", crate::config::APP_VERSION))
            .timeout(std::time::Duration::from_secs(4))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let (shutdown_tx, _) = watch::channel(false);
        let dlna = DlnaState::new(&config);

        Ok(AppState {
            config,
            library,
            player,
            thumbs,
            dlna,
            library_admin: Arc::new(tokio::sync::Mutex::new(())),
            http,
            base_url,
            local_ip,
            port,
            started_at: Instant::now(),
            shutdown_tx: Arc::new(shutdown_tx),
            config_path,
        })
    }
}

pub struct ServerInfo {
    pub local_url: String,
    pub shutdown: Arc<watch::Sender<bool>>,
}

pub async fn serve(
    config: Config,
    config_path: PathBuf,
    ready: Option<std::sync::mpsc::Sender<ServerInfo>>,
) -> Result<()> {
    let addr = format!("{}:{}", config.server.bind, config.server.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("无法监听 {addr}（端口可能被占用）"))?;
    let port = listener.local_addr()?.port();
    let bind = config.server.bind.clone();
    let config = Arc::new(config);
    let state = AppState::build(config.clone(), config_path, port).await?;
    let local_host = if bind == "0.0.0.0" || bind == "::" {
        "127.0.0.1".to_string()
    } else {
        bind
    };
    let mut local_url = format!("http://{local_host}:{port}");
    if !config.server.token.trim().is_empty() {
        local_url.push_str(&format!(
            "/?token={}",
            urlencoding::encode(config.server.token.trim())
        ));
    }

    info!("");
    info!("  MPV Cast 已启动");
    info!("  本机控制台: {local_url}");
    info!("  手机访问:   {}/", state.base_url);
    info!("  DLNA 播放器: {}", state.dlna.renderer_name);
    info!("  DLNA 媒体库: {}", state.dlna.server_name);
    info!("");

    if let Some(tx) = ready {
        let _ = tx.send(ServerInfo {
            local_url: local_url.clone(),
            shutdown: state.shutdown_tx.clone(),
        });
    }

    if config.dlna.enabled {
        spawn_dlna(&state);
    }
    tokio::spawn(crate::dlna::event::event_pump(state.clone()));

    let app = web::router(state.clone());
    let mut shutdown_rx = state.shutdown_tx.subscribe();
    let shutdown = async move {
        if *shutdown_rx.borrow() {
            return;
        }
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = async {
                while shutdown_rx.changed().await.is_ok() {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
            } => {},
        }
    };

    axum::serve(listener, app.into_make_service())
        .with_graceful_shutdown(shutdown)
        .await?;

    info!("正在关闭播放器...");
    state.player.shutdown().await;
    let _ = state.shutdown_tx.send(true);
    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
    Ok(())
}

fn spawn_dlna(st: &AppState) {
    use crate::dlna::ssdp::{SsdpConfig, SsdpDevice};
    let devices = vec![
        SsdpDevice {
            udn: st.dlna.renderer_udn.clone(),
            device_type: "urn:schemas-upnp-org:device:MediaRenderer:1".to_string(),
            services: vec![
                "urn:schemas-upnp-org:service:AVTransport:1".to_string(),
                "urn:schemas-upnp-org:service:RenderingControl:1".to_string(),
                "urn:schemas-upnp-org:service:ConnectionManager:1".to_string(),
            ],
            location: format!("{}/renderer.xml", st.base_url),
        },
        SsdpDevice {
            udn: st.dlna.server_udn.clone(),
            device_type: "urn:schemas-upnp-org:device:MediaServer:1".to_string(),
            services: vec![
                "urn:schemas-upnp-org:service:ContentDirectory:1".to_string(),
                "urn:schemas-upnp-org:service:ConnectionManager:1".to_string(),
            ],
            location: format!("{}/server.xml", st.base_url),
        },
    ];
    let cfg = SsdpConfig {
        local_ip: st.local_ip.clone(),
        devices,
    };
    let shutdown = st.shutdown_tx.subscribe();
    tokio::spawn(async move {
        ssdp::run(cfg, shutdown).await;
    });
}
