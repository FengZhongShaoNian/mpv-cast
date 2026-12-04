use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "mpvcast";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const DEFAULT_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "webm", "avi", "mov", "m4v", "ts", "m2ts", "mts", "wmv", "flv", "mpg", "mpeg",
    "ogv", "3gp", "rmvb", "rm", "vob", "asf", "divx", "f4v",
];

pub const SUBTITLE_EXTENSIONS: &[&str] = &["srt", "ass", "ssa", "vtt"];

/// 全部配置。字段带 `#[serde(default)]`，因此旧配置文件缺字段也能正常加载。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub library: LibraryConfig,
    pub player: PlayerConfig,
    pub dlna: DlnaConfig,
    pub gui: GuiConfig,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// 监听地址。"0.0.0.0" 表示对局域网开放。
    pub bind: String,
    pub port: u16,
    /// 在 DLNA / Web UI 中显示的名字。
    pub name: String,
    /// 可选：给控制 API 加一个访问口令（例如在公共 Wi-Fi 下）。留空表示不校验。
    pub token: String,
    /// 对外访问地址的覆盖值（例如反向代理），留空则自动探测局域网 IP。
    pub public_url: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct LibraryConfig {
    /// 视频目录，支持 `~`。
    pub dirs: Vec<String>,
    /// 参与扫描的扩展名（小写，不带点）。
    pub extensions: Vec<String>,
    pub scan_on_start: bool,
    pub follow_links: bool,
    pub ffprobe_path: String,
    /// 生成缩略图使用的 ffmpeg；留空则在 PATH 中查找。
    pub ffmpeg_path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PlayerConfig {
    pub mpv_path: String,
    /// 追加给 mpv 的命令行参数。
    pub extra_args: Vec<String>,
    pub hwdec: String,
    pub start_fullscreen: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct DlnaConfig {
    pub enabled: bool,
    /// 手机投屏后立即播放。false 时等待控制端发送 Play。
    pub autoplay: bool,
    /// MediaRenderer 的 UDN（uuid），首次运行自动生成并写回配置。
    pub renderer_uuid: String,
    /// MediaServer 的 UDN（uuid）。
    pub server_uuid: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct GuiConfig {
    /// 是否尝试打开原生窗口。无桌面环境会自动回退为纯服务模式。
    pub enabled: bool,
    pub width: u32,
    pub height: u32,
}

impl Default for Config {
    fn default() -> Self {
        let host = hostname();
        let dirs = default_video_dirs();
        Self {
            server: ServerConfig {
                bind: "0.0.0.0".to_string(),
                port: 8080,
                name: format!("{host} · MPV Cast"),
                token: String::new(),
                public_url: String::new(),
            },
            library: LibraryConfig {
                dirs,
                extensions: DEFAULT_EXTENSIONS.iter().map(|s| s.to_string()).collect(),
                scan_on_start: true,
                follow_links: false,
                ffprobe_path: "ffprobe".to_string(),
                ffmpeg_path: "ffmpeg".to_string(),
            },
            player: PlayerConfig {
                mpv_path: "mpv".to_string(),
                extra_args: Vec::new(),
                hwdec: "auto-safe".to_string(),
                start_fullscreen: false,
            },
            dlna: DlnaConfig {
                enabled: true,
                autoplay: true,
                renderer_uuid: String::new(),
                server_uuid: String::new(),
            },
            gui: GuiConfig {
                enabled: true,
                width: 1280,
                height: 840,
            },
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Config::default().server
    }
}
impl Default for LibraryConfig {
    fn default() -> Self {
        Config::default().library
    }
}
impl Default for PlayerConfig {
    fn default() -> Self {
        Config::default().player
    }
}
impl Default for DlnaConfig {
    fn default() -> Self {
        Config::default().dlna
    }
}
impl Default for GuiConfig {
    fn default() -> Self {
        Config::default().gui
    }
}

impl Config {
    /// 加载配置；不存在时生成一份带注释的默认配置。
    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        let path = explicit
            .map(Path::to_path_buf)
            .unwrap_or_else(default_config_path);
        let mut cfg = if path.exists() {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("读取配置失败: {}", path.display()))?;
            toml::from_str::<Config>(&text)
                .with_context(|| format!("解析配置失败: {}", path.display()))?
        } else {
            Config::default()
        };

        let mut changed = false;
        if cfg.dlna.renderer_uuid.trim().is_empty() {
            cfg.dlna.renderer_uuid = uuid::Uuid::new_v4().to_string();
            changed = true;
        }
        if cfg.dlna.server_uuid.trim().is_empty() {
            cfg.dlna.server_uuid = uuid::Uuid::new_v4().to_string();
            changed = true;
        }
        cfg.server.token = cfg.server.token.trim().to_string();
        cfg.normalize_dirs();
        if !path.exists() || changed {
            cfg.save_to(&path)?;
        }
        Ok(cfg)
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = toml::to_string_pretty(self).context("序列化配置失败")?;
        let text = format!(
            "# mpvcast 配置文件\n\
             # 修改后重启生效。视频目录支持 ~，可以写多个。\n\
             # 手机投屏使用 DLNA：在手机视频 App 的“投屏”里选择下面的设备名。\n\n{body}"
        );
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    fn normalize_dirs(&mut self) {
        let mut out = Vec::new();
        for d in &self.library.dirs {
            let expanded = expand_tilde(d);
            if expanded.as_os_str().is_empty() {
                continue;
            }
            let s = expanded.to_string_lossy().to_string();
            if !out.contains(&s) {
                out.push(s);
            }
        }
        self.library.dirs = out;
    }

    /// 返回配置中的全部视频目录（包括暂时不存在/未挂载的目录）。
    /// 扫描时会跳过不存在的目录，这样 NAS 掉线时配置不会被悄悄丢弃。
    pub fn root_paths(&self) -> Vec<PathBuf> {
        self.library
            .dirs
            .iter()
            .map(|d| expand_tilde(d))
            .filter(|p| !p.as_os_str().is_empty())
            .collect()
    }
}

pub fn expand_tilde(input: &str) -> PathBuf {
    if input == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    }
    if let Some(rest) = input.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(input)
}

pub fn default_config_path() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn config_dir() -> PathBuf {
    if let Ok(v) = std::env::var("MPVCAST_CONFIG_DIR") {
        if !v.trim().is_empty() {
            return PathBuf::from(v);
        }
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(APP_NAME)
}

pub fn cache_dir() -> PathBuf {
    if let Ok(v) = std::env::var("MPVCAST_CACHE_DIR") {
        if !v.trim().is_empty() {
            return PathBuf::from(v);
        }
    }
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from(".cache"))
        .join(APP_NAME)
}

fn default_video_dirs() -> Vec<String> {
    if let Some(v) = dirs::video_dir() {
        if v.exists() {
            return vec![v.to_string_lossy().to_string()];
        }
    }
    if let Some(home) = dirs::home_dir() {
        let p = home.join("Videos");
        let _ = std::fs::create_dir_all(&p);
        return vec![p.to_string_lossy().to_string()];
    }
    vec![]
}

pub fn hostname() -> String {
    if let Ok(h) = std::fs::read_to_string("/etc/hostname") {
        let h = h.trim();
        if !h.is_empty() {
            return h.to_string();
        }
    }
    std::env::var("HOSTNAME").unwrap_or_else(|_| "Linux".to_string())
}

/// 给媒体文件选择浏览器/DLNA 都能识别的 MIME。
pub fn mime_for(path: &Path) -> String {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "ts" | "m2ts" | "mts" => "video/mp2t",
        "wmv" | "asf" => "video/x-ms-wmv",
        "flv" => "video/x-flv",
        "mpg" | "mpeg" | "vob" => "video/mpeg",
        "ogv" => "video/ogg",
        "3gp" => "video/3gpp",
        "rmvb" | "rm" => "application/vnd.rn-realmedia-vbr",
        "divx" => "video/divx",
        "f4v" => "video/x-f4v",
        _ => mime_guess::from_path(path)
            .first_raw()
            .unwrap_or("application/octet-stream"),
    }
    .to_string()
}

pub fn is_video_ext(ext: &str, allowed: &[String]) -> bool {
    let lower = ext.to_ascii_lowercase();
    allowed.iter().any(|e| e.eq_ignore_ascii_case(&lower))
}
