use crate::config::{is_video_ext, SUBTITLE_EXTENSIONS};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};
use walkdir::{DirEntry, WalkDir};

const CACHE_VERSION: u32 = 5;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MediaItem {
    pub id: String,
    pub path: PathBuf,
    /// 所属视频库根目录的显示名。
    pub root: String,
    /// 相对于根目录的子目录，使用 `/` 分隔，根目录为空串。
    pub rel_dir: String,
    pub file_name: String,
    pub title: String,
    pub size: u64,
    pub mtime: i64,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub video_codec: String,
    pub audio_codec: String,
    pub container: String,
    pub subtitle_count: u32,
    pub added_at: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScanState {
    pub scanning: bool,
    pub done: usize,
    pub total: usize,
}

#[derive(Serialize, Deserialize)]
struct CacheFile {
    cache_version: u32,
    roots: Vec<String>,
    items: Vec<MediaItem>,
}

struct LibData {
    items: Vec<MediaItem>,
    by_id: HashMap<String, usize>,
}

pub struct Library {
    roots: RwLock<Vec<PathBuf>>,
    cache_file: PathBuf,
    options: ScanOptions,
    data: RwLock<LibData>,
    scanning: AtomicBool,
    scan_running: StdMutex<bool>,
    scan_epoch: AtomicU64,
    scan_done: AtomicUsize,
    scan_total: AtomicUsize,
    version: AtomicU64,
}

#[derive(Clone)]
struct ScanOptions {
    extensions: Vec<String>,
    ffprobe: String,
    follow_links: bool,
}

impl Library {
    pub fn new(
        roots: Vec<PathBuf>,
        cache_file: PathBuf,
        thumb_dir: PathBuf,
        extensions: Vec<String>,
        ffprobe: String,
        follow_links: bool,
    ) -> Result<Self> {
        if let Some(parent) = cache_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::create_dir_all(&thumb_dir)?;
        let mut roots: Vec<PathBuf> = roots.iter().map(|p| normalize_root(p)).collect();
        roots.sort();
        roots.dedup();
        let root_strings: Vec<String> = roots
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        let items = load_cache(&cache_file, &root_strings).unwrap_or_default();
        let lib = Self {
            roots: RwLock::new(roots),
            cache_file,
            options: ScanOptions {
                extensions,
                ffprobe,
                follow_links,
            },
            data: RwLock::new(build_data(items)),
            scanning: AtomicBool::new(false),
            scan_running: StdMutex::new(false),
            scan_epoch: AtomicU64::new(0),
            scan_done: AtomicUsize::new(0),
            scan_total: AtomicUsize::new(0),
            version: AtomicU64::new(1),
        };
        Ok(lib)
    }

    pub fn items(&self) -> Vec<MediaItem> {
        self.data.read().unwrap().items.clone()
    }

    pub fn count(&self) -> usize {
        self.data.read().unwrap().items.len()
    }

    pub fn get(&self, id: &str) -> Option<MediaItem> {
        let data = self.data.read().unwrap();
        data.by_id.get(id).map(|i| data.items[*i].clone())
    }

    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }

    pub fn scan_state(&self) -> ScanState {
        ScanState {
            scanning: self.scanning.load(Ordering::Relaxed),
            done: self.scan_done.load(Ordering::Relaxed),
            total: self.scan_total.load(Ordering::Relaxed),
        }
    }

    pub fn roots(&self) -> Vec<PathBuf> {
        self.roots.read().unwrap().clone()
    }

    /// 运行期替换视频库目录（文件夹管理 API 使用）。
    /// 会保留仍在新目录下的条目，丢弃被移除目录下的条目，并触发重新扫描。
    pub fn set_roots(self: &Arc<Self>, new_roots: Vec<PathBuf>) {
        let mut new_roots: Vec<PathBuf> = new_roots.iter().map(|p| normalize_root(p)).collect();
        new_roots.sort();
        new_roots.dedup();
        {
            let mut roots = self.roots.write().unwrap();
            if *roots == new_roots {
                return;
            }
            *roots = new_roots.clone();
        }
        {
            let mut data = self.data.write().unwrap();
            let mut items: Vec<MediaItem> = data
                .items
                .drain(..)
                .filter(|item| new_roots.iter().any(|root| item.path.starts_with(root)))
                .collect();
            for item in &mut items {
                let (root, rel_dir) = locate_root(&item.path, &new_roots);
                item.root = root;
                item.rel_dir = rel_dir;
            }
            *data = build_data(items);
        }
        self.version.fetch_add(1, Ordering::SeqCst);
        info!("视频库目录已更新为 {} 个文件夹", new_roots.len());
        self.start_scan();
    }

    /// 后台扫描。新请求会合并到正在运行的扫描循环中，最后总是以最新目录为准。
    pub fn start_scan(self: &Arc<Self>) {
        let spawn = {
            let mut running = self.scan_running.lock().unwrap();
            self.scan_epoch.fetch_add(1, Ordering::SeqCst);
            self.scan_done.store(0, Ordering::Relaxed);
            self.scan_total.store(0, Ordering::Relaxed);
            self.scanning.store(true, Ordering::SeqCst);
            if *running {
                false
            } else {
                *running = true;
                true
            }
        };
        if spawn {
            let me = self.clone();
            tokio::spawn(async move {
                me.scan_worker().await;
            });
        }
    }

    async fn scan_worker(self: Arc<Self>) {
        loop {
            let epoch = self.scan_epoch.load(Ordering::SeqCst);
            if let Err(err) = self.scan_inner(epoch).await {
                warn!("扫描视频库失败: {err:#}");
            }
            let done = {
                let mut running = self.scan_running.lock().unwrap();
                if self.scan_epoch.load(Ordering::SeqCst) == epoch {
                    *running = false;
                    self.scanning.store(false, Ordering::SeqCst);
                    true
                } else {
                    false
                }
            };
            if done {
                break;
            }
        }
    }

    async fn scan_inner(self: &Arc<Self>, epoch: u64) -> Result<()> {
        if self.scan_epoch.load(Ordering::SeqCst) != epoch {
            return Ok(());
        }
        let roots = self.roots();
        let extensions = self.options.extensions.clone();
        let follow_links = self.options.follow_links;
        if roots.is_empty() {
            warn!("视频库还没有配置任何文件夹");
            self.scan_done.store(0, Ordering::Relaxed);
            self.scan_total.store(0, Ordering::Relaxed);
            return Ok(());
        }

        let walk_roots = roots.clone();
        let files = tokio::task::spawn_blocking(move || {
            collect_files(&walk_roots, &extensions, follow_links)
        })
        .await
        .context("扫描线程异常")?;
        info!("发现 {} 个视频文件", files.len());
        self.scan_total.store(files.len(), Ordering::Relaxed);

        let old: HashMap<PathBuf, MediaItem> = self
            .items()
            .into_iter()
            .map(|i| (i.path.clone(), i))
            .collect();
        let ffprobe = self.options.ffprobe.clone();
        let done = Arc::new(AtomicUsize::new(0));
        let sem = Arc::new(Semaphore::new(4));

        let mut stream = futures_util::stream::iter(files.into_iter().map(|path| {
            let old = old.get(&path).cloned();
            let roots = roots.clone();
            let ffprobe = ffprobe.clone();
            let done = done.clone();
            let sem = sem.clone();
            async move {
                let _permit = sem.acquire_owned().await.ok();
                let item = build_item(&path, &roots, &ffprobe, old).await;
                let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                if n % 20 == 0 {
                    debug!("元数据解析进度 {n}");
                }
                item
            }
        }))
        .buffer_unordered(6);

        use futures_util::StreamExt;
        let mut items = Vec::new();
        while let Some(item) = stream.next().await {
            items.push(item);
            self.scan_done
                .store(done.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        drop(stream);

        items.sort_by(|a, b| {
            a.title
                .to_lowercase()
                .cmp(&b.title.to_lowercase())
                .then_with(|| a.path.cmp(&b.path))
        });
        // 目录在扫描期间被修改过：丢弃这次结果，worker 会用最新目录再扫一遍。
        if self.scan_epoch.load(Ordering::SeqCst) != epoch {
            debug!("扫描目录已变化，丢弃本轮结果");
            return Ok(());
        }
        let count = items.len();
        {
            let mut data = self.data.write().unwrap();
            *data = build_data(items);
        }
        self.scan_done.store(count, Ordering::Relaxed);
        if let Err(err) = self.save_cache() {
            warn!("写入视频库缓存失败（不影响本次运行）: {err:#}");
        }
        self.version.fetch_add(1, Ordering::SeqCst);
        info!("视频库扫描完成，共 {count} 个视频");
        Ok(())
    }

    fn save_cache(&self) -> Result<()> {
        let cache = CacheFile {
            cache_version: CACHE_VERSION,
            roots: self
                .roots()
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect(),
            items: self.items(),
        };
        if let Some(parent) = self.cache_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = self.cache_file.with_extension("json.tmp");
        let data = serde_json::to_vec(&cache)?;
        std::fs::write(&tmp, data)?;
        std::fs::rename(&tmp, &self.cache_file)?;
        Ok(())
    }
}

/// 将路径规范化为绝对路径；存在的路径会解析符号链接。
pub fn normalize_root(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn build_data(items: Vec<MediaItem>) -> LibData {
    let mut by_id = HashMap::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        by_id.insert(item.id.clone(), idx);
    }
    LibData { items, by_id }
}

fn load_cache(path: &Path, roots: &[String]) -> Option<Vec<MediaItem>> {
    let text = std::fs::read(path).ok()?;
    let cache: CacheFile = serde_json::from_slice(&text).ok()?;
    if cache.cache_version != CACHE_VERSION || cache.roots != roots {
        return None;
    }
    // 删除已经不在磁盘上的条目。
    let items: Vec<MediaItem> = cache
        .items
        .into_iter()
        .filter(|i| i.path.is_file())
        .collect();
    Some(items)
}

fn collect_files(roots: &[PathBuf], extensions: &[String], follow_links: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for root in roots {
        if !root.exists() {
            warn!("视频目录不存在: {}", root.display());
            continue;
        }
        let walker = WalkDir::new(root)
            .follow_links(follow_links)
            .max_depth(24)
            .into_iter()
            .filter_entry(should_descend);
        for entry in walker.filter_map(|e| e.ok()) {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !is_video_ext(&ext, extensions) {
                continue;
            }
            match std::fs::metadata(path) {
                Ok(meta) if meta.len() > 0 => {}
                _ => continue,
            }
            let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            if seen.insert(canonical) {
                out.push(path.to_path_buf());
            }
        }
    }
    out.sort();
    out
}

fn should_descend(entry: &DirEntry) -> bool {
    if entry.depth() == 0 {
        return true;
    }
    let name = entry.file_name().to_string_lossy();
    if name.starts_with('.') {
        return false;
    }
    !matches!(
        name.as_ref(),
        "@eaDir" | "#recycle" | "$RECYCLE.BIN" | "System Volume Information" | "lost+found"
    )
}

fn locate_root(path: &Path, roots: &[PathBuf]) -> (String, String) {
    let mut best: Option<&PathBuf> = None;
    for root in roots {
        if path.starts_with(root) {
            match best {
                Some(b) if b.as_os_str().len() >= root.as_os_str().len() => {}
                _ => best = Some(root),
            }
        }
    }
    let Some(root) = best else {
        return (
            path.parent()
                .and_then(|p| p.file_name())
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "视频".to_string()),
            String::new(),
        );
    };
    let root_name = root
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| root.to_string_lossy().to_string());
    let rel = path
        .strip_prefix(root)
        .ok()
        .and_then(|p| p.parent())
        .map(|p| {
            p.components()
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join("/")
        })
        .unwrap_or_default();
    (root_name, rel)
}

async fn build_item(
    path: &Path,
    roots: &[PathBuf],
    ffprobe: &str,
    cached: Option<MediaItem>,
) -> MediaItem {
    let meta = std::fs::metadata(path).ok();
    let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let mtime = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (root, rel_dir) = locate_root(path, roots);
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let id = media_id(path);
    let now = now_epoch();
    let added_at = cached
        .as_ref()
        .map(|c| c.added_at)
        .filter(|v| *v > 0)
        .unwrap_or(now);

    if let Some(mut old) = cached {
        if old.size == size && old.mtime == mtime {
            old.root = root;
            old.rel_dir = rel_dir;
            old.file_name = file_name;
            if old.title.trim().is_empty() {
                old.title = title_from_path(path);
            }
            return old;
        }
    }

    let mut item = MediaItem {
        id,
        path: path.to_path_buf(),
        root,
        rel_dir,
        file_name,
        title: title_from_path(path),
        size,
        mtime,
        duration: 0.0,
        width: 0,
        height: 0,
        video_codec: String::new(),
        audio_codec: String::new(),
        container: String::new(),
        subtitle_count: count_subtitles(path),
        added_at,
    };

    match probe_file(ffprobe, path).await {
        Ok(probe) => {
            if let Some(title) = probe.title {
                if !title.trim().is_empty() {
                    item.title = title.trim().to_string();
                }
            }
            item.duration = probe.duration;
            item.width = probe.width;
            item.height = probe.height;
            item.video_codec = probe.video_codec;
            item.audio_codec = probe.audio_codec;
            item.container = probe.container;
        }
        Err(err) => {
            debug!("ffprobe 解析失败 {}: {err}", path.display());
        }
    }
    item
}

pub fn media_id(path: &Path) -> String {
    let hash = blake3::hash(path.to_string_lossy().as_bytes());
    hash.to_hex()[..16].to_string()
}

fn title_from_path(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| {
            path.file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default()
        })
}

fn count_subtitles(path: &Path) -> u32 {
    let Some(parent) = path.parent() else {
        return 0;
    };
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return 0;
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return 0;
    };
    let mut count = 0;
    for entry in entries.flatten() {
        let p = entry.path();
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !SUBTITLE_EXTENSIONS.contains(&ext.as_str()) {
            continue;
        }
        let name = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if name == stem || name.starts_with(&format!("{stem}.")) {
            count += 1;
        }
    }
    count
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Default)]
struct ProbeInfo {
    title: Option<String>,
    duration: f64,
    width: u32,
    height: u32,
    video_codec: String,
    audio_codec: String,
    container: String,
}

#[derive(Deserialize)]
struct ProbeOutput {
    #[serde(default)]
    format: Option<ProbeFormat>,
    #[serde(default)]
    streams: Vec<ProbeStream>,
}

#[derive(Deserialize)]
struct ProbeFormat {
    #[serde(default)]
    duration: Option<String>,
    #[serde(default)]
    format_name: Option<String>,
    #[serde(default)]
    tags: HashMap<String, String>,
}

#[derive(Deserialize)]
struct ProbeStream {
    #[serde(default)]
    codec_type: Option<String>,
    #[serde(default)]
    codec_name: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
}

async fn probe_file(ffprobe: &str, path: &Path) -> Result<ProbeInfo> {
    let output = tokio::time::timeout(
        Duration::from_secs(25),
        tokio::process::Command::new(ffprobe)
            .args([
                "-v",
                "quiet",
                "-print_format",
                "json",
                "-show_format",
                "-show_streams",
                "--",
            ])
            .arg(path)
            .output(),
    )
    .await
    .context("ffprobe 超时")?
    .context("无法执行 ffprobe（请安装 ffmpeg）")?;
    if !output.status.success() {
        anyhow::bail!("ffprobe 返回 {}", output.status);
    }
    let parsed: ProbeOutput =
        serde_json::from_slice(&output.stdout).context("解析 ffprobe 输出失败")?;
    let mut info = ProbeInfo::default();
    if let Some(format) = parsed.format {
        info.duration = format
            .duration
            .as_deref()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        info.container = format
            .format_name
            .unwrap_or_default()
            .split(',')
            .next()
            .unwrap_or("")
            .to_string();
        info.title = format
            .tags
            .get("title")
            .or_else(|| format.tags.get("TITLE"))
            .cloned();
    }
    for stream in &parsed.streams {
        match stream.codec_type.as_deref() {
            Some("video") if info.video_codec.is_empty() => {
                info.video_codec = stream.codec_name.clone().unwrap_or_default();
                info.width = stream.width.unwrap_or(0);
                info.height = stream.height.unwrap_or(0);
            }
            Some("audio") if info.audio_codec.is_empty() => {
                info.audio_codec = stream.codec_name.clone().unwrap_or_default();
            }
            _ => {}
        }
    }
    Ok(info)
}
