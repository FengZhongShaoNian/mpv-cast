mod app;
mod config;
mod dlna;
mod gui;
mod library;
mod player;
mod thumbs;
mod web;

use anyhow::{Context, Result};
use clap::Parser;
use config::{default_config_path, Config};
use std::path::PathBuf;
use std::time::Duration;
use tracing::warn;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "mpvcast",
    version,
    about = "Linux DLNA 投屏播放器与本地视频库（基于 mpv）",
    long_about = "在电脑上运行 mpvcast：手机可以通过 DLNA 把视频投到这台电脑播放，也可以在同一 Wi-Fi 下用手机浏览器浏览视频库，选择在手机上播放或指定在电脑上播放，并远程控制进度、音量。"
)]
struct Cli {
    /// 配置文件路径（默认 ~/.config/mpvcast/config.toml）
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// 覆盖 HTTP 端口
    #[arg(short, long)]
    port: Option<u16>,

    /// 覆盖监听地址（默认 0.0.0.0）
    #[arg(long)]
    bind: Option<String>,

    /// 覆盖 DLNA / 页面显示名称
    #[arg(short, long)]
    name: Option<String>,

    /// 添加视频目录（可重复；会替换配置文件中的目录）
    #[arg(short = 'd', long = "dir")]
    dirs: Vec<String>,

    /// 覆盖 mpv 可执行文件路径
    #[arg(long)]
    mpv: Option<String>,

    /// 覆盖 ffprobe 路径
    #[arg(long)]
    ffprobe: Option<String>,

    /// 关闭 DLNA 投屏功能
    #[arg(long)]
    no_dlna: bool,

    /// 不打开原生窗口，只运行 Web 服务
    #[arg(long)]
    no_gui: bool,

    /// 启动后尝试用系统浏览器打开控制页（不使用原生窗口时）
    #[arg(long)]
    open: bool,
}

fn main() -> Result<()> {
    init_tracing();
    let cli = Cli::parse();

    let config_path = cli.config.clone().unwrap_or_else(default_config_path);
    let mut config = Config::load(Some(&config_path))
        .with_context(|| format!("加载配置失败: {}", config_path.display()))?;

    if let Some(port) = cli.port {
        config.server.port = port;
    }
    if let Some(bind) = cli.bind {
        config.server.bind = bind;
    }
    if let Some(name) = cli.name {
        config.server.name = name;
    }
    if !cli.dirs.is_empty() {
        config.library.dirs = cli.dirs;
    }
    if let Some(mpv) = cli.mpv {
        config.player.mpv_path = mpv;
    }
    if let Some(ffprobe) = cli.ffprobe {
        config.library.ffprobe_path = ffprobe;
    }
    if cli.no_dlna {
        config.dlna.enabled = false;
    }
    if cli.no_gui {
        config.gui.enabled = false;
    }

    // 命令行覆盖只在本次运行生效，不回写配置文件。
    let display = has_display();
    let native_gui = config.gui.enabled && display && cfg!(feature = "gui");
    if config.gui.enabled && !display {
        warn!("未检测到图形环境，将以纯 Web 服务模式运行");
    }

    if native_gui {
        run_gui_mode(config, config_path)
    } else {
        run_server_mode(config, config_path, cli.open)
    }
}

fn run_gui_mode(config: Config, config_path: PathBuf) -> Result<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    let width = config.gui.width;
    let height = config.gui.height;
    let server_config = config.clone();
    std::thread::Builder::new()
        .name("mpvcast-server".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    eprintln!("创建异步运行时失败: {err}");
                    return;
                }
            };
            if let Err(err) = runtime.block_on(app::serve(server_config, config_path, Some(tx))) {
                eprintln!("服务启动失败: {err:#}");
            }
        })
        .context("创建服务线程失败")?;

    let info = rx
        .recv_timeout(Duration::from_secs(25))
        .context("服务启动超时，请检查端口是否被占用")?;

    match gui::run(&info.local_url, info.shutdown.clone(), width, height) {
        Ok(()) => {}
        Err(err) => {
            warn!("原生窗口启动失败，改用浏览器: {err:#}");
            open_browser(&info.local_url);
            // 服务线程仍在运行，保持进程存活直到用户按 Ctrl+C。
            loop {
                std::thread::park();
            }
        }
    }
    let _ = info.shutdown.send(true);
    std::thread::sleep(Duration::from_millis(400));
    Ok(())
}

fn run_server_mode(config: Config, config_path: PathBuf, open: bool) -> Result<()> {
    let port = config.server.port;
    let token = config.server.token.clone();
    let bind = config.server.bind.clone();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("创建异步运行时失败")?;
    if open {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1200));
            let host = if bind == "0.0.0.0" || bind == "::" {
                "127.0.0.1".to_string()
            } else {
                bind
            };
            let mut url = format!("http://{host}:{port}");
            if !token.trim().is_empty() {
                url.push_str(&format!("/?token={}", urlencoding::encode(token.trim())));
            }
            open_browser(&url);
        });
    }
    runtime.block_on(app::serve(config, config_path, None))
}

fn open_browser(url: &str) {
    for program in ["xdg-open", "gio"] {
        let mut cmd = std::process::Command::new(program);
        if program == "gio" {
            cmd.arg("open");
        }
        let status = cmd
            .arg(url)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if status.is_ok() {
            return;
        }
    }
    println!("请在浏览器中打开: {url}");
}

fn has_display() -> bool {
    ["WAYLAND_DISPLAY", "DISPLAY"].iter().any(|key| {
        std::env::var(key)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
    })
}

fn init_tracing() {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,mpvcast=debug"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}
