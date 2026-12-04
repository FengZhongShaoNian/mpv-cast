//! 用 ffmpeg 懒生成视频缩略图，缓存到本地磁盘。
use crate::library::MediaItem;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tracing::debug;

pub struct Thumbnailer {
    ffmpeg: String,
    dir: PathBuf,
    sem: Arc<Semaphore>,
}

impl Thumbnailer {
    pub fn new(ffmpeg: String, dir: PathBuf) -> Self {
        Self {
            ffmpeg: if ffmpeg.trim().is_empty() {
                "ffmpeg".to_string()
            } else {
                ffmpeg
            },
            dir,
            sem: Arc::new(Semaphore::new(2)),
        }
    }

    pub fn path_for(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.jpg"))
    }

    /// 返回缩略图路径；失败时返回 None（前端会显示渐变占位图）。
    pub async fn ensure(&self, item: &MediaItem) -> Option<PathBuf> {
        let out = self.path_for(&item.id);
        if is_ready(&out) {
            return Some(out);
        }
        let _permit = self.sem.acquire().await.ok()?;
        if is_ready(&out) {
            return Some(out);
        }

        let stamp = if item.duration > 20.0 {
            (item.duration * 0.22).clamp(3.0, 600.0)
        } else if item.duration > 2.0 {
            1.0
        } else {
            0.0
        };
        let tmp = self.dir.join(format!(
            "{}.{}.{}.tmp.jpg",
            item.id,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let mut cmd = tokio::process::Command::new(&self.ffmpeg);
        cmd.arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-nostdin");
        if stamp > 0.0 {
            cmd.arg("-ss").arg(format!("{stamp:.3}"));
        }
        cmd.arg("-i")
            .arg(&item.path)
            .arg("-frames:v")
            .arg("1")
            .arg("-vf")
            .arg("scale=640:-2")
            .arg("-q:v")
            .arg("5")
            .arg("-an")
            .arg("-sn")
            .arg("-y")
            .arg(&tmp);
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());

        let status = tokio::time::timeout(Duration::from_secs(30), cmd.status()).await;
        match status {
            Ok(Ok(s)) if s.success() && is_ready(&tmp) => {
                if let Err(err) = tokio::fs::rename(&tmp, &out).await {
                    debug!("缩略图重命名失败: {err}");
                    let _ = tokio::fs::remove_file(&tmp).await;
                    return None;
                }
                Some(out)
            }
            Ok(Ok(s)) => {
                debug!("ffmpeg 生成缩略图失败 {}: {s}", item.path.display());
                let _ = tokio::fs::remove_file(&tmp).await;
                None
            }
            Ok(Err(err)) => {
                debug!("无法执行 ffmpeg: {err}");
                None
            }
            Err(_) => {
                debug!("ffmpeg 生成缩略图超时: {}", item.path.display());
                let _ = tokio::fs::remove_file(&tmp).await;
                None
            }
        }
    }
}

fn is_ready(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.len() > 0)
        .unwrap_or(false)
}
