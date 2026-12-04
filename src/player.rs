use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::{oneshot, watch, Mutex};
use tokio::time::timeout;
use tracing::{debug, info, warn};

use crate::config::PlayerConfig;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlayItem {
    pub id: Option<String>,
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub source: String,
}

impl PlayItem {
    pub fn view(&self) -> QueueView {
        QueueView {
            id: self.id.clone(),
            title: self.title.clone(),
            duration: self.duration,
            source: self.source.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueueView {
    pub id: Option<String>,
    pub title: String,
    pub duration: Option<f64>,
    pub source: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlayerState {
    pub available: bool,
    pub idle: bool,
    pub paused: bool,
    pub title: String,
    pub item_id: Option<String>,
    pub position: f64,
    pub duration: f64,
    pub volume: f64,
    pub muted: bool,
    pub speed: f64,
    pub fullscreen: bool,
    pub source: String,
    pub queue: Vec<QueueView>,
    pub index: usize,
    pub error: Option<String>,
    /// 状态生成时的毫秒时间戳，前端用于平滑插值。
    pub updated_at: u64,
}

impl Default for PlayerState {
    fn default() -> Self {
        Self {
            available: false,
            idle: true,
            paused: false,
            title: String::new(),
            item_id: None,
            position: 0.0,
            duration: 0.0,
            volume: 100.0,
            muted: false,
            speed: 1.0,
            fullscreen: false,
            source: String::new(),
            queue: Vec::new(),
            index: 0,
            error: None,
            updated_at: now_ms(),
        }
    }
}

struct Conn {
    writer: Mutex<OwnedWriteHalf>,
}

struct Inner {
    cfg: PlayerConfig,
    socket_path: PathBuf,
    state: StdMutex<PlayerState>,
    state_tx: watch::Sender<PlayerState>,
    queue: StdMutex<Vec<PlayItem>>,
    conn: Mutex<Option<Conn>>,
    pending: StdMutex<HashMap<i64, oneshot::Sender<Result<Value, String>>>>,
    next_id: AtomicI64,
    generation: AtomicU64,
    pid: AtomicI32,
    shutting_down: AtomicBool,
    stderr_tail: StdMutex<VecDeque<String>>,
}

#[derive(Clone)]
pub struct Player {
    inner: Arc<Inner>,
}

impl Player {
    pub fn new(cfg: PlayerConfig, cache_dir: &std::path::Path) -> Player {
        let (state_tx, _) = watch::channel(PlayerState::default());
        let socket_path = cache_dir.join(format!("mpv-{}.sock", std::process::id()));
        let inner = Arc::new(Inner {
            cfg,
            socket_path,
            state: StdMutex::new(PlayerState::default()),
            state_tx,
            queue: StdMutex::new(Vec::new()),
            conn: Mutex::new(None),
            pending: StdMutex::new(HashMap::new()),
            next_id: AtomicI64::new(1),
            generation: AtomicU64::new(1),
            pid: AtomicI32::new(0),
            shutting_down: AtomicBool::new(false),
            stderr_tail: StdMutex::new(VecDeque::new()),
        });
        Player { inner }
    }

    /// 启动 mpv 并建立 IPC。失败不会 panic，错误会写入状态，供 UI 显示。
    pub async fn start(&self) -> Result<()> {
        let inner = self.inner.clone();
        Inner::start_process(inner).await
    }

    pub async fn restart(&self) -> Result<()> {
        self.inner.shutdown_process().await;
        self.inner.shutting_down.store(false, Ordering::SeqCst);
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
        Inner::start_process(self.inner.clone()).await
    }

    pub async fn shutdown(&self) {
        self.inner.shutdown_process().await;
    }

    pub fn snapshot(&self) -> PlayerState {
        let mut st = self.inner.state.lock().unwrap().clone();
        st.queue = self
            .inner
            .queue
            .lock()
            .unwrap()
            .iter()
            .map(|i| i.view())
            .collect();
        st
    }

    pub fn subscribe(&self) -> watch::Receiver<PlayerState> {
        self.inner.state_tx.subscribe()
    }

    pub async fn play_queue(
        &self,
        mut items: Vec<PlayItem>,
        start: usize,
        autoplay: bool,
        source: &str,
    ) -> Result<()> {
        if items.is_empty() {
            self.stop().await?;
            return Ok(());
        }
        if !self.inner.state.lock().unwrap().available {
            bail!("mpv 播放器未就绪，请先安装/启动 mpv，并点击状态徽标重启播放器");
        }
        // mpv 播放列表限制在合理规模，避免一次塞入上万个文件。
        let mut start = start.min(items.len().saturating_sub(1));
        if items.len() > 300 || start > 300 {
            items = items.into_iter().skip(start).take(300).collect();
            start = 0;
        }
        for item in &mut items {
            item.source = source.to_string();
        }
        let index = start.min(items.len() - 1);
        {
            *self.inner.queue.lock().unwrap() = items.clone();
        }
        {
            let mut st = self.inner.state.lock().unwrap();
            st.idle = false;
            st.error = None;
            st.source = source.to_string();
            st.index = index;
            st.title = items[index].title.clone();
            st.item_id = items[index].id.clone();
            st.position = 0.0;
            st.duration = items[index].duration.unwrap_or(0.0);
            st.paused = !autoplay;
        }
        self.inner.publish();

        self.inner.send_raw(json!(["stop"])).await.ok();
        // 非自动播放时先暂停；自动播放则直接让 playlist-pos 开始，避免状态闪烁。
        if !autoplay {
            self.inner
                .send_raw(json!(["set_property", "pause", true]))
                .await?;
        }
        for item in &items {
            self.inner
                .send_raw(json!(["loadfile", item.url, "append"]))
                .await?;
            tokio::task::yield_now().await;
        }
        self.inner
            .command(json!(["set_property", "playlist-pos", index]))
            .await
            .context("mpv 无法加载播放列表")?;
        if autoplay {
            self.inner
                .command(json!(["set_property", "pause", false]))
                .await?;
        }
        self.set_state_flags(|st| st.paused = !autoplay);
        self.inner.query_position().await;
        Ok(())
    }

    pub async fn play(&self) -> Result<()> {
        let (idle, has_queue, index, source, items) = {
            let st = self.inner.state.lock().unwrap();
            let queue = self.inner.queue.lock().unwrap().clone();
            (
                st.idle,
                !queue.is_empty(),
                st.index,
                st.source.clone(),
                queue,
            )
        };
        if idle && has_queue {
            // mpv 重启后应用层队列还在，但 mpv 的 playlist 已为空，需要重新加载。
            let playlist_count = self
                .inner
                .command(json!(["get_property", "playlist-count"]))
                .await
                .ok()
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if playlist_count <= 0 {
                return self.play_queue(items, index, true, &source).await;
            }
            self.inner
                .command(json!(["set_property", "playlist-pos", index]))
                .await?;
        }
        self.inner
            .command(json!(["set_property", "pause", false]))
            .await?;
        self.set_state_flags(|st| {
            st.paused = false;
            st.idle = false;
        });
        Ok(())
    }

    pub async fn pause(&self) -> Result<()> {
        self.inner
            .command(json!(["set_property", "pause", true]))
            .await?;
        self.set_state_flags(|st| st.paused = true);
        Ok(())
    }

    pub async fn toggle_pause(&self) -> Result<()> {
        let paused = self.inner.state.lock().unwrap().paused;
        if paused {
            self.play().await
        } else {
            self.pause().await
        }
    }

    pub async fn stop(&self) -> Result<()> {
        self.inner.send_raw(json!(["stop"])).await?;
        self.set_state_flags(|st| {
            st.idle = true;
            st.paused = false;
            st.position = 0.0;
        });
        Ok(())
    }

    pub async fn seek_abs(&self, seconds: f64) -> Result<()> {
        let duration = self.inner.state.lock().unwrap().duration;
        let target = seconds.max(0.0);
        let target = if duration > 0.0 {
            target.min(duration)
        } else {
            target
        };
        self.inner
            .command(json!(["seek", target, "absolute+exact"]))
            .await?;
        self.set_state_flags(|st| st.position = target);
        self.inner.query_position().await;
        Ok(())
    }

    pub async fn seek_rel(&self, delta: f64) -> Result<()> {
        self.inner
            .command(json!(["seek", delta, "relative+exact"]))
            .await?;
        let pos = {
            let mut st = self.inner.state.lock().unwrap();
            st.position = (st.position + delta).max(0.0);
            st.position
        };
        let _ = pos;
        self.inner.query_position().await;
        self.inner.publish();
        Ok(())
    }

    pub async fn set_volume(&self, volume: f64) -> Result<()> {
        let v = volume.clamp(0.0, 100.0);
        self.inner
            .command(json!(["set_property", "volume", v]))
            .await?;
        self.set_state_flags(|st| st.volume = v);
        Ok(())
    }

    pub async fn set_mute(&self, mute: bool) -> Result<()> {
        self.inner
            .command(json!(["set_property", "mute", mute]))
            .await?;
        self.set_state_flags(|st| st.muted = mute);
        Ok(())
    }

    pub async fn toggle_mute(&self) -> Result<()> {
        let muted = self.inner.state.lock().unwrap().muted;
        self.set_mute(!muted).await
    }

    pub async fn set_speed(&self, speed: f64) -> Result<()> {
        let s = speed.clamp(0.25, 4.0);
        self.inner
            .command(json!(["set_property", "speed", s]))
            .await?;
        self.set_state_flags(|st| st.speed = s);
        Ok(())
    }

    pub async fn next(&self) -> Result<()> {
        self.inner.command(json!(["playlist-next", "weak"])).await?;
        Ok(())
    }

    pub async fn previous(&self) -> Result<()> {
        self.inner.command(json!(["playlist-prev", "weak"])).await?;
        Ok(())
    }

    pub async fn toggle_fullscreen(&self) -> Result<()> {
        self.inner.command(json!(["cycle", "fullscreen"])).await?;
        Ok(())
    }

    fn set_state_flags<F: FnOnce(&mut PlayerState)>(&self, f: F) {
        {
            let mut st = self.inner.state.lock().unwrap();
            f(&mut st);
        }
        self.inner.publish();
    }
}

impl Inner {
    fn publish(&self) {
        let mut st = self.state.lock().unwrap().clone();
        st.queue = self
            .queue
            .lock()
            .unwrap()
            .iter()
            .map(|i| i.view())
            .collect();
        st.updated_at = now_ms();
        let _ = self.state_tx.send(st);
    }

    fn set_error(&self, message: String) {
        {
            let mut st = self.state.lock().unwrap();
            st.error = Some(message);
            st.available = false;
            st.idle = true;
        }
        self.publish();
    }

    async fn start_process(self: Arc<Self>) -> Result<()> {
        self.shutting_down.store(false, Ordering::SeqCst);
        self.clear_pending("播放器正在重启");

        // 只有真正能启动时才把 available 设置为 true。
        {
            let mut st = self.state.lock().unwrap();
            st.error = None;
            st.available = false;
            st.idle = true;
        }
        self.publish();

        if let Err(err) = self.spawn_and_connect().await {
            let msg = format!("{err:#}");
            warn!("{msg}");
            self.set_error(msg);
            return Err(err);
        }
        Ok(())
    }

    async fn spawn_and_connect(self: &Arc<Self>) -> Result<()> {
        let mpv = self.cfg.mpv_path.clone();
        let version = timeout(
            Duration::from_secs(6),
            Command::new(&mpv).arg("--version").output(),
        )
        .await;
        match version {
            Ok(Ok(out)) if out.status.success() => {
                let first = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .next()
                    .unwrap_or("mpv")
                    .to_string();
                info!("使用播放器: {first}");
            }
            Ok(Ok(_)) => bail!("mpv 无法正常运行: {mpv}"),
            Ok(Err(e)) => bail!(
                "找不到 mpv（{mpv}）：{e}。请先安装 mpv，例如 `sudo pacman -S mpv`，或在配置中设置 player.mpv_path"
            ),
            Err(_) => bail!("检测 mpv 超时: {mpv}"),
        }

        let _ = std::fs::remove_file(&self.socket_path);
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;

        let mut cmd = Command::new(&mpv);
        cmd.arg("--idle=yes")
            .arg("--force-window=yes")
            .arg("--keep-open=yes")
            .arg("--no-terminal")
            .arg("--msg-level=all=warn")
            .arg("--osd-level=1")
            .arg("--osd-font-size=40")
            .arg("--title=MPV Cast")
            .arg("--save-position-on-quit=no")
            .arg("--resume-playback=no")
            .arg("--sub-auto=fuzzy")
            .arg("--audio-file-auto=fuzzy")
            .arg(format!("--input-ipc-server={}", self.socket_path.display()));
        if !self.cfg.hwdec.trim().is_empty() && self.cfg.hwdec != "no" {
            cmd.arg(format!("--hwdec={}", self.cfg.hwdec));
        }
        if self.cfg.start_fullscreen {
            cmd.arg("--fullscreen");
        }
        for arg in &self.cfg.extra_args {
            cmd.arg(arg);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        #[cfg(target_os = "linux")]
        {
            unsafe {
                cmd.pre_exec(|| {
                    // 父进程退出时让 mpv 一起退出，避免留下孤儿窗口。
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                    Ok(())
                });
            }
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("启动 mpv 失败: {mpv}"))?;
        let pid = child.id().unwrap_or(0) as i32;
        self.pid.store(pid, Ordering::SeqCst);
        if let Some(stderr) = child.stderr.take() {
            let inner = self.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    debug!(target: "mpv", "{line}");
                    let mut tail = inner.stderr_tail.lock().unwrap();
                    if !line.trim().is_empty() {
                        tail.push_back(line);
                        while tail.len() > 8 {
                            tail.pop_front();
                        }
                    }
                }
            });
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        let stream = loop {
            match UnixStream::connect(&self.socket_path).await {
                Ok(s) => break s,
                Err(e) => {
                    if let Ok(Some(status)) = child.try_wait() {
                        let tail = self.tail_text();
                        bail!("mpv 启动后退出（{status}）{tail}");
                    }
                    if tokio::time::Instant::now() >= deadline {
                        bail!("连接 mpv IPC 超时: {e}");
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
            }
        };
        let (read_half, write_half) = stream.into_split();

        {
            let mut conn = self.conn.lock().await;
            *conn = Some(Conn {
                writer: Mutex::new(write_half),
            });
        }
        {
            let mut st = self.state.lock().unwrap();
            st.available = true;
            st.error = None;
            st.idle = true;
        }
        self.publish();

        {
            let inner = self.clone();
            tokio::spawn(async move {
                inner.reader_loop(read_half, generation).await;
            });
        }
        {
            let inner = self.clone();
            tokio::spawn(async move {
                let status = child.wait().await.ok();
                inner.handle_exit(generation, status).await;
            });
        }

        // 观察关键属性。
        for (id, prop) in [
            (1, "pause"),
            (2, "volume"),
            (3, "mute"),
            (4, "duration"),
            (5, "media-title"),
            (6, "playlist-pos"),
            (7, "playlist-count"),
            (8, "idle-active"),
            (9, "eof-reached"),
            (10, "fullscreen"),
            (11, "speed"),
        ] {
            self.send_raw(json!(["observe_property", id, prop]))
                .await
                .ok();
        }
        for prop in ["volume", "pause", "mute", "fullscreen", "speed"] {
            if let Ok(value) = self.command(json!(["get_property", prop])).await {
                self.apply_property(prop, &value);
            }
        }

        {
            let inner = self.clone();
            tokio::spawn(async move {
                inner.position_loop(generation).await;
            });
        }
        info!("mpv 已连接 (pid {pid})");
        Ok(())
    }

    async fn reader_loop(self: Arc<Self>, read_half: OwnedReadHalf, generation: u64) {
        let mut lines = BufReader::new(read_half).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    let value: Value = match serde_json::from_str(&line) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    self.handle_ipc(value, generation).await;
                }
                Ok(None) => break,
                Err(err) => {
                    debug!("mpv IPC 读取结束: {err}");
                    break;
                }
            }
        }
        if self.generation.load(Ordering::SeqCst) == generation {
            self.conn.lock().await.take();
            if !self.shutting_down.load(Ordering::SeqCst) {
                let tail = self.tail_text();
                self.set_error(format!("与 mpv 的连接已断开{tail}"));
            }
        }
    }

    async fn handle_ipc(&self, value: Value, generation: u64) {
        if generation != self.generation.load(Ordering::SeqCst) {
            return;
        }
        if let Some(request_id) = value.get("request_id").and_then(|v| v.as_i64()) {
            if request_id > 0 {
                let sender = self.pending.lock().unwrap().remove(&request_id);
                if let Some(tx) = sender {
                    let result = if let Some(err) = value.get("error") {
                        let s = err.as_str().unwrap_or("unknown error");
                        if s == "success" {
                            Ok(value.get("data").cloned().unwrap_or(Value::Null))
                        } else {
                            Err(s.to_string())
                        }
                    } else {
                        Ok(value.get("data").cloned().unwrap_or(Value::Null))
                    };
                    let _ = tx.send(result);
                }
            }
        }

        let Some(event) = value.get("event").and_then(|v| v.as_str()) else {
            return;
        };
        match event {
            "property-change" => {
                let name = value.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let data = value.get("data").cloned().unwrap_or(Value::Null);
                self.apply_property(name, &data);
            }
            "file-loaded" => {
                // 注意：不能在 reader 任务里 await IPC 命令，否则会等待自己读取响应而死锁。
                // 位置由独立的 position_loop 轮询更新。
                self.set_state_flags(|st| {
                    st.idle = false;
                    st.error = None;
                });
            }
            "start-file" => {
                self.set_state_flags(|st| st.error = None);
            }
            "end-file" => {
                let reason = value
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if reason == "error" {
                    self.set_state_flags(|st| {
                        st.error = Some(
                            "播放失败：文件可能损坏，或当前格式无法解码。可以安装额外的解码器/更换播放内核。"
                                .to_string(),
                        );
                    });
                }
            }
            "shutdown" => {
                debug!("mpv 正在关闭");
            }
            _ => {}
        }
    }

    fn apply_property(&self, name: &str, data: &Value) {
        let mut should_publish = true;
        {
            let mut st = self.state.lock().unwrap();
            match name {
                "pause" => {
                    st.paused = data.as_bool().unwrap_or(false);
                }
                "volume" => {
                    if let Some(v) = data.as_f64() {
                        st.volume = v;
                    }
                }
                "mute" => {
                    st.muted = data.as_bool().unwrap_or(false);
                }
                "duration" => {
                    if let Some(v) = data.as_f64() {
                        if v > 0.0 && v.is_finite() {
                            st.duration = v;
                        }
                    }
                }
                "media-title" => {
                    let use_mpv_title = {
                        let queue = self.queue.lock().unwrap();
                        queue
                            .get(st.index)
                            .map(|i| i.title.trim().is_empty())
                            .unwrap_or(true)
                    };
                    if use_mpv_title {
                        if let Some(v) = data.as_str() {
                            if !v.trim().is_empty() {
                                st.title = v.to_string();
                            }
                        }
                    }
                }
                "playlist-pos" => {
                    if let Some(idx) = data.as_i64() {
                        if idx >= 0 {
                            let queue = self.queue.lock().unwrap();
                            if let Some(item) = queue.get(idx as usize) {
                                st.index = idx as usize;
                                st.item_id = item.id.clone();
                                st.title = item.title.clone();
                                st.source = item.source.clone();
                                if let Some(d) = item.duration {
                                    if d > 0.0 {
                                        st.duration = d;
                                    }
                                }
                            }
                        }
                    }
                }
                "idle-active" => {
                    let idle = data.as_bool().unwrap_or(false);
                    st.idle = idle;
                    if idle {
                        st.position = 0.0;
                    }
                }
                "fullscreen" => {
                    st.fullscreen = data.as_bool().unwrap_or(false);
                }
                "speed" => {
                    if let Some(v) = data.as_f64() {
                        st.speed = v;
                    }
                }
                _ => should_publish = false,
            }
        }
        if should_publish {
            self.publish();
        }
    }

    fn set_state_flags<F: FnOnce(&mut PlayerState)>(&self, f: F) {
        {
            let mut st = self.state.lock().unwrap();
            f(&mut st);
        }
        self.publish();
    }

    async fn query_position(&self) {
        if let Ok(value) = self.command(json!(["get_property", "time-pos"])).await {
            if let Some(pos) = value.as_f64() {
                let mut changed = false;
                {
                    let mut st = self.state.lock().unwrap();
                    if (st.position - pos).abs() > 0.02 {
                        st.position = pos;
                        changed = true;
                    }
                }
                if changed {
                    self.publish();
                }
            }
        }
    }

    async fn position_loop(self: Arc<Self>, generation: u64) {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if generation != self.generation.load(Ordering::SeqCst) {
                return;
            }
            let (available, idle) = {
                let st = self.state.lock().unwrap();
                (st.available, st.idle)
            };
            if !available {
                return;
            }
            if idle {
                continue;
            }
            self.query_position().await;
        }
    }

    async fn handle_exit(
        self: Arc<Self>,
        generation: u64,
        status: Option<std::process::ExitStatus>,
    ) {
        if generation != self.generation.load(Ordering::SeqCst) {
            return;
        }
        *self.conn.lock().await = None;
        self.pid.store(0, Ordering::SeqCst);
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        let tail = self.tail_text();
        let msg = match status {
            Some(s) => format!("mpv 已退出（{s}）{tail}"),
            None => format!("mpv 已退出{tail}"),
        };
        warn!("{msg}");
        self.set_error(msg);
    }

    fn tail_text(&self) -> String {
        let tail = self.stderr_tail.lock().unwrap();
        if tail.is_empty() {
            String::new()
        } else {
            format!("：{}", tail.iter().last().cloned().unwrap_or_default())
        }
    }

    async fn command(&self, args: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let write_result = async {
            let conn_guard = self.conn.lock().await;
            let Some(conn) = conn_guard.as_ref() else {
                bail!("mpv 未运行");
            };
            let mut line = serde_json::to_vec(&json!({
                "command": args,
                "request_id": id,
            }))?;
            line.push(b'\n');
            let mut writer = conn.writer.lock().await;
            writer.write_all(&line).await?;
            writer.flush().await?;
            Ok::<(), anyhow::Error>(())
        }
        .await;
        if let Err(err) = write_result {
            self.pending.lock().unwrap().remove(&id);
            return Err(err);
        }
        match timeout(Duration::from_secs(4), rx).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(msg))) => Err(anyhow!("mpv: {msg}")),
            Ok(Err(_)) => {
                self.pending.lock().unwrap().remove(&id);
                Err(anyhow!("mpv 连接已关闭"))
            }
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(anyhow!("mpv 命令超时"))
            }
        }
    }

    async fn send_raw(&self, args: Value) -> Result<()> {
        let conn_guard = self.conn.lock().await;
        let Some(conn) = conn_guard.as_ref() else {
            bail!("mpv 未运行");
        };
        let mut line = serde_json::to_vec(&json!({ "command": args }))?;
        line.push(b'\n');
        let mut writer = conn.writer.lock().await;
        writer.write_all(&line).await?;
        writer.flush().await?;
        Ok(())
    }

    fn clear_pending(&self, message: &str) {
        let mut pending = self.pending.lock().unwrap();
        for (_, tx) in pending.drain() {
            let _ = tx.send(Err(message.to_string()));
        }
    }

    async fn shutdown_process(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::SeqCst);
        let _ = self.send_raw(json!(["quit"])).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let pid = self.pid.swap(0, Ordering::SeqCst);
        if pid > 0 {
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
        {
            *self.conn.lock().await = None;
        }
        let _ = std::fs::remove_file(&self.socket_path);
        self.clear_pending("播放器已关闭");
        {
            let mut st = self.state.lock().unwrap();
            st.available = false;
            st.idle = true;
        }
        self.publish();
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
