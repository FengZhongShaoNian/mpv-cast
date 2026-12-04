# MPV Cast

**基于 mpv 的 Linux DLNA 投屏播放器 + 本地视频库。**

手机视频 App 里点一下「投屏」，视频就会在电脑的 mpv 窗口里播放；手机浏览器还能直接浏览电脑上的视频库，选择「在手机上播放」或「在电脑上播放」，并实时控制进度、音量、播放队列。

![桌面端界面](docs/screenshots/desktop.png)

---

## 目录

- [功能](#功能)
- [截图](#截图)
- [工作原理](#工作原理)
- [环境要求](#环境要求)
- [编译与运行](#编译与运行)
- [使用方式](#使用方式)
- [配置文件](#配置文件)
- [命令行参数](#命令行参数)
- [端口与防火墙](#端口与防火墙)
- [HTTP / WebSocket API](#http--websocket-api)
- [开机自启（systemd 用户服务）](#开机自启systemd-用户服务)
- [常见问题](#常见问题)
- [已知限制](#已知限制)
- [项目结构](#项目结构)
- [开发与测试](#开发与测试)
- [License](#license)

---

## 功能

- **DLNA 投屏接收（MediaRenderer）**
  - 手机视频 App（nPlayer、VLC 等，以及部分支持 DLNA 的国内视频 App）投屏时，可以在设备列表中看到本机。
  - 支持 `AVTransport`、`RenderingControl`、`ConnectionManager` 以及 GENA 事件订阅，播放/暂停/进度/音量都能被手机端同步控制。
- **本地视频库**
  - 网页端管理视频库文件夹：可添加多个文件夹、随时移除，自动递归扫描并写回配置文件。
  - 目录浏览选择器：手机/电脑都能在服务器文件系统里逐级选择文件夹，也能直接输入路径。
  - 自动用 `ffprobe` 读取时长、分辨率、编码、字幕等元数据。
  - 用 `ffmpeg` 懒生成缩略图并缓存。
  - 支持搜索、按文件夹筛选、按名称/最近添加/时长/大小排序。
- **HTTP 视频库 & 手机浏览器播放**
  - 手机扫码或输入地址即可浏览视频库。
  - 支持 HTTP Range（拖动进度条）、下载、复制直链。
  - 手机浏览器可以直接播放 MP4/WebM 等格式；不支持的格式可一键改为「在电脑上播放」。
- **指定在电脑上播放**
  - 在手机页面点击「在电脑上播放」，视频交给电脑的 mpv。
  - 页面底部出现播放控制条，可暂停、前进/后退 10 秒、拖动进度、调节音量/倍速、全屏、切换队列。
  - WebSocket 实时同步，手机和电脑两端状态一致。
- **DLNA 媒体库（MediaServer）**
  - 除了网页浏览，电视/手机上的 DLNA 媒体库 App 也能直接浏览本机视频库（`ContentDirectory` Browse / Search）。
- **原生窗口 + 纯服务两种模式**
  - 桌面环境下默认打开一个 WebKit 原生窗口（同一套 UI）。
  - 无桌面环境、或系统缺少 WebKit 时使用 `--no-gui`，用任意浏览器访问。
- **实用的细节**
  - 手机访问二维码、可选的访问口令、播放器崩溃自动检测与一键重启。
  - mpv 子进程随主程序退出（`PR_SET_PDEATHSIG`），不留孤儿窗口。
  - 配置与缓存自动创建；缩略图、元数据都有缓存，二次启动很快。

## 截图

| 手机端视频库 | 播放控制（远程面板） |
| --- | --- |
| ![手机端](docs/screenshots/mobile.png) | ![远程控制](docs/screenshots/remote.png) |

| 手机端远程控制 | 视频库文件夹管理 |
| --- | --- |
| ![手机远程控制](docs/screenshots/mobile-remote.png) | ![文件夹管理](docs/screenshots/folders.png) |

| 视频详情 | 手机端详情 |
| --- | --- |
| ![详情](docs/screenshots/detail.png) | ![手机详情](docs/screenshots/mobile-detail.png) |

## 工作原理

```text
                    ┌────────────────────────────────────────────┐
   手机 DLNA App ──►│ SSDP / SOAP / GENA                         │
                    │   ├─ MediaRenderer: AVTransport            │
                    │   │    RenderingControl / ConnectionManager│
                    │   └─ MediaServer: ContentDirectory         │
                    └───────────────┬────────────────────────────┘
                                    │
  手机浏览器 / 桌面浏览器 ◄────────►│  axum HTTP + WebSocket
  (Web UI、Range 流、控制 API)      │
                                    ▼
                    ┌────────────────────────────────────────────┐
                    │  Rust 主程序（tokio）                      │
                    │   ├─ 视频库扫描（walkdir + ffprobe）       │
                    │   ├─ 缩略图（ffmpeg，磁盘缓存）            │
                    │   ├─ 播放队列与状态机                      │
                    │   └─ mpv JSON IPC（Unix Socket）           │
                    └───────────────┬────────────────────────────┘
                                    │ JSON IPC
                                    ▼
                    ┌────────────────────────────────────────────┐
                    │  mpv 子进程（独立播放窗口）                │
                    │  视频解码/渲染/字幕/音频全部交给 mpv       │
                    └────────────────────────────────────────────┘
```

几个设计取舍：

- **不链接 libmpv**：通过 `mpv --input-ipc-server=<sock>` 的 JSON IPC 控制播放器。这样 `cargo build` 不需要 libmpv 开发头文件，升级 mpv 也不受影响；播放窗口、硬件解码、字幕渲染都由 mpv 原生完成。
- **DLNA 手写轻量实现**：Rust 生态没有成熟的 UPnP/DLNA 设备端库，因此本项目只实现投屏/媒体库真正用到的四个服务，约一千行代码，配合 `quick-xml` 和 `axum`，避免引入庞大框架。
- **SSDP 广播两个独立设备**：`MediaRenderer` 和 `MediaServer` 各自有独立 UDN、描述文档和 SSDP 通告，兼容性比把两个设备塞进一个 root device 更好。

## 环境要求

运行时：

| 依赖 | 用途 | Arch | Debian/Ubuntu |
| --- | --- | --- | --- |
| Rust 1.85+ | 编译 | `rustup` | `rustup` |
| mpv | 实际播放（必须是可执行的 `mpv`） | `sudo pacman -S mpv` | `sudo apt install mpv` |
| ffmpeg / ffprobe | 元数据、缩略图 | `sudo pacman -S ffmpeg` | `sudo apt install ffmpeg` |

编译原生窗口（默认开启）还需要 WebKitGTK 与 GTK3 的开发文件：

| 系统 | 安装命令 |
| --- | --- |
| Arch | `sudo pacman -S webkit2gtk-4.1 gtk3` |
| Debian/Ubuntu | `sudo apt install libwebkit2gtk-4.1-dev libgtk-3-dev build-essential pkg-config` |
| Fedora | `sudo dnf install webkit2gtk4.1-devel gtk3-devel gcc pkgconf` |

> 只想要 HTTP + DLNA、不需要原生窗口（例如服务器/无桌面环境）时，可以关闭默认的 `gui` feature，这样不需要任何 WebKit/GTK 开发包：
>
> ```bash
> cargo build --release --no-default-features
> ```

## 编译与运行

```bash
git clone <this-repo> mpvcast
cd mpvcast

# 开发运行（默认打开原生窗口）
cargo run --release

# 只运行 Web 服务（不使用原生窗口）
cargo run --release -- --no-gui

# 无 GUI 依赖的精简构建
cargo run --release --no-default-features -- --no-gui
```

首次启动会自动创建：

- 配置：`~/.config/mpvcast/config.toml`
- 缓存：`~/.cache/mpvcast/`（视频库索引、缩略图、mpv IPC socket）

默认会扫描 `~/Videos`。启动后终端会打印：

```text
  MPV Cast 已启动
  本机控制台: http://127.0.0.1:8080
  手机访问:   http://192.168.1.23:8080/
  DLNA 播放器: 客厅电脑 · MPV Cast
  DLNA 媒体库: 客厅电脑 · MPV Cast 媒体库
```

用手机扫描页面右侧二维码，或在同一 Wi-Fi 下打开「手机访问」地址即可。

## 使用方式

### 1. 手机 DLNA 投屏到电脑

1. 确认手机和电脑在**同一个局域网**。
2. 在手机视频 App 的播放页点击「投屏 / TV」按钮。
3. 在设备列表中选择 `客厅电脑 · MPV Cast`（即配置文件里的 `server.name`）。
4. 视频会在电脑的 mpv 窗口中打开；手机 App 的进度条、暂停键会同步控制电脑。
5. 也可以回到电脑/手机浏览器页面，使用底部播放条继续控制。

> 如果手机 App 用的是「DLNA 播放器」列表，请选择不带「媒体库」后缀的那个设备。

### 2. 手机浏览器浏览视频库

1. 手机打开 `http://<电脑IP>:8080/`（或扫码）。
2. 浏览、搜索、按文件夹筛选视频。
3. 点击视频卡片可以：
   - **在电脑上播放**：把视频交给电脑的 mpv，自动进入远程控制面板；
   - **在手机/浏览器播放**：直接在手机浏览器里用 `<video>` 播放；
   - **复制链接 / 下载**：拿到直链或在手机上下载。

手机浏览器播放依赖系统解码能力：MP4/H.264 通常没问题；MKV/HEVC 在 iPhone 上可能黑屏，此时请使用「在电脑上播放」。

### 3. 管理视频库文件夹

1. 在浏览器页面点击视频库右上角的「文件夹」按钮。
2. 弹出的面板会列出当前所有视频库文件夹、每个文件夹的视频数量，以及文件夹是否仍然存在（NAS 掉线会标黄）。
3. 输入服务器上的路径（支持 `~` 和相对路径），或点击「浏览…」进入服务器目录选择器，逐级浏览后点击「添加此文件夹」。
4. 可以添加多个文件夹。添加后立即开始扫描，文件夹里的视频（包括所有子文件夹）会自动进入视频库。
5. 点击文件夹右侧的垃圾桶只会把它从视频库移除，**不会删除磁盘上的视频文件**。

这些修改会写回 `~/.config/mpvcast/config.toml` 的 `library.dirs`，重启后仍然有效。新添加的目录如果与已有目录重复或已被父目录覆盖，会给出提示；添加父目录时会自动合并已配置的子目录。

### 4. 电视/手机 DLNA 媒体库浏览

在支持 DLNA/UPnP 的媒体库 App 中刷新设备，选择 `……媒体库`，即可按文件夹浏览并直接播放（由对方设备拉流，电脑只提供 HTTP 文件服务）。这部分不依赖 mpv。

### 5. 远程控制

- 底部播放条：播放/暂停、点击进度条跳转、展开。
- 展开面板：进度拖拽、±10 秒、上一首/下一首、音量、静音、倍速（0.75×–2×）、mpv 全屏、停止。
- 键盘快捷键（浏览器页面）：`Space` 暂停/播放，`←/→` 后退/前进 5 秒（`Shift` 为 30 秒），`M` 静音，`F` mpv 全屏，`Esc` 关闭面板。

## 配置文件

路径：`~/.config/mpvcast/config.toml`。视频库文件夹可以在网页里直接增删（立即生效并写回配置）；其他配置修改后重启生效。

```toml
[server]
bind = "0.0.0.0"          # 监听地址；只想本机访问可改 127.0.0.1
port = 8080
name = "客厅电脑 · MPV Cast"  # 页面与 DLNA 中显示的名字
token = ""                # 可选访问口令（只保护 /api 与 /ws）
public_url = ""           # 可选：反向代理/固定域名，例如 https://media.example.com

[library]
dirs = ["/home/me/Videos", "~/Movies"]   # 支持 ~，可多个
extensions = ["mp4", "mkv", "webm", "avi", "mov", "ts", "flv", "wmv"]  # 参与扫描的扩展名
scan_on_start = true
follow_links = false
ffprobe_path = "ffprobe"
ffmpeg_path = "ffmpeg"

[player]
mpv_path = "mpv"          # 也可以在 PATH 之外指定绝对路径
extra_args = []           # 例如 ["--vo=gpu-next", "--profile=fast"]
hwdec = "auto-safe"       # "no" 可关闭硬件解码
start_fullscreen = false

[dlna]
enabled = true
autoplay = true           # 手机 SetAVTransportURI 后立即播放
renderer_uuid = "..."     # 自动生成，保持稳定，不要随意修改
server_uuid = "..."

[gui]
enabled = true
width = 1280
height = 840
```

说明：

- `token` 非空时，打开页面需带 `?token=...`（二维码和「复制手机访问地址」会自动带上）。拖拽视频流、DLNA `/media` 和 `/thumb` 不校验口令，因为手机投屏/电视拉流无法带自定义请求头；**该口令不能当作公网安全边界**。
- `public_url` 适合放到反向代理后面；DLNA 的 `LOCATION` 也会使用它，因此建议只填写局域网可达的地址。
- 如果使用 NVIDIA 硬解出现问题，把 `hwdec` 改为 `"no"`。
- `extra_args` 会追加到 mpv 命令行，例如强制指定音频输出：`["--ao=pipewire"]`。

## 命令行参数

```text
mpvcast [OPTIONS]

  -c, --config <FILE>   配置文件路径
  -p, --port <PORT>     覆盖 HTTP 端口
      --bind <ADDR>     覆盖监听地址
  -n, --name <NAME>     覆盖 DLNA/页面显示名称
  -d, --dir <DIR>       覆盖视频目录（可重复）
      --mpv <PATH>      覆盖 mpv 可执行文件
      --ffprobe <PATH>  覆盖 ffprobe
      --no-dlna         关闭 DLNA（只保留 HTTP 服务）
      --no-gui          不打开原生窗口，只运行 Web 服务
      --open            不使用原生窗口时，启动后打开系统浏览器
  -h, --help
  -V, --version
```

示例：

```bash
# 指定影片目录与端口，只在浏览器里使用
mpvcast --no-gui --open --port 9000 -d ~/Videos -d /mnt/nas/movies

# 用自定义 mpv 参数启动
mpvcast --mpv /usr/bin/mpv --no-gui
```

## 端口与防火墙

| 端口/协议 | 用途 |
| --- | --- |
| TCP 8080（可配置） | Web UI、HTTP API、视频流、DLNA 描述/SOAP |
| UDP 1900 | SSDP 发现；组播地址 `239.255.255.250` |
| UDP 组播 | SSDP NOTIFY 通告 |

`ufw`：

```bash
sudo ufw allow 8080/tcp
sudo ufw allow 1900/udp
```

`firewalld`：

```bash
sudo firewall-cmd --permanent --add-port=8080/tcp
sudo firewall-cmd --permanent --add-port=1900/udp
sudo firewall-cmd --reload
```

如果手机能看到设备但无法播放，通常是**电脑出站网络**或视频所在网段被隔离（访客 Wi-Fi、AP 隔离）。DLNA 需要手机能访问电脑的 HTTP 端口。

## HTTP / WebSocket API

所有 `/api` 接口在配置了 `token` 时，需要 `X-MPVCast-Token: <token>` 或 `?token=<token>`。

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| GET | `/` | Web UI |
| GET | `/api/library` | 视频列表、扫描状态、DLNA 设备名、配置路径 |
| GET | `/api/library/dirs` | 当前视频库文件夹、每个目录的视频数量、扫描状态 |
| POST | `/api/library/dirs` | `{"path": "/data/movies"}` 添加文件夹（支持 `~`/相对路径），自动开始扫描 |
| DELETE | `/api/library/dirs?path=...` | 移除文件夹（不会删除磁盘文件） |
| GET | `/api/fs/dirs?path=/home/me&hidden=false` | 目录浏览（只列出子文件夹），用于网页端选择器 |
| POST | `/api/scan` | 重新扫描视频库 |
| GET | `/api/status` | 运行状态、播放器状态、库状态 |
| GET | `/api/state` | 当前播放器状态（供轮询，WebSocket 更实时） |
| POST | `/api/play` | `{"id": "...", "queue": ["id1","id2"], "autoplay": true}` |
| POST | `/api/play` | `{"url": "https://...", "title": "..."}`（网络视频） |
| POST | `/api/player` | 见下 |
| GET | `/api/thumb/{id}` | JPEG 缩略图（懒生成） |
| GET | `/api/stream/{id}` | 支持 Range 的视频流；`?download=1` 下载 |
| GET | `/api/qr` | 手机访问地址的 SVG 二维码 |
| GET | `/ws` | WebSocket，推送 `{"type":"player",...}` / `{"type":"library",...}` |
| GET | `/media/{id}` | DLNA 拉流地址，附带 DLNA 头 |
| GET | `/thumb/{id}` | DLNA 缩略图（无需口令） |
| GET | `/renderer.xml` | MediaRenderer 设备描述 |
| GET | `/server.xml` | MediaServer 设备描述 |
| GET | `/scpd/{Service}.xml` | 服务描述 |
| POST | `/ctl/{renderer|server}/{Service}` | UPnP SOAP 控制 |
| SUBSCRIBE/UNSUBSCRIBE | `/event/{renderer|server}/{Service}` | GENA 事件 |

`POST /api/player` 的 `body`：

```json
{ "action": "toggle" }
{ "action": "seek", "position": 123.4 }
{ "action": "seek_by", "delta": -10 }
{ "action": "volume", "volume": 65 }
{ "action": "mute", "mute": true }
{ "action": "speed", "speed": 1.25 }
{ "action": "previous" }
{ "action": "next" }
{ "action": "stop" }
{ "action": "fullscreen" }
{ "action": "restart" }
```

## 开机自启（systemd 用户服务）

```ini
# ~/.config/systemd/user/mpvcast.service
[Unit]
Description=MPV Cast DLNA player
After=network-online.target

[Service]
ExecStart=%h/.cargo/bin/mpvcast --no-gui
Restart=on-failure
RestartSec=3
Environment=RUST_LOG=info

[Install]
WantedBy=default.target
```

```bash
systemctl --user daemon-reload
systemctl --user enable --now mpvcast
systemctl --user status mpvcast
```

> 如果 mpv 找不到 `WAYLAND_DISPLAY`/`DISPLAY`，请在服务里补充桌面会话环境，或从桌面会话中启动本程序。

## 常见问题

**手机投屏列表里找不到设备？**

1. 确认手机和电脑在同一子网，且路由器没有开启 AP/客户端隔离。
2. 确认防火墙放行 UDP 1900 与 HTTP 端口。
3. 重启手机 App 的投屏搜索；部分 App 缓存设备列表。
4. 查看启动日志是否有 `SSDP 启动失败（端口 1900 可能被占用）`。
5. 某些企业 Wi-Fi 禁止组播，只能使用浏览器方式访问。

**能看到设备，点投屏没反应？**

- 查看程序日志与手机端提示。若 mpv 启动失败（比如没有图形环境），会返回播放失败。
- 无桌面环境时，mpv 需要能创建窗口；可以给 mpv 加 `--vo=null`/`--ao=null` 做纯后台播放测试，或使用 `--no-gui` 并确保有显示服务器。

**iOS 上网页播放 MKV 黑屏？**

iOS 对 MKV/HEVC 支持有限，这是浏览器能力限制。使用「在电脑上播放」。

**缩略图空白？**

确认系统安装了 `ffmpeg`，并且 `library.ffmpeg_path` 正确。缩略图首次访问时才生成，略慢。

**原生窗口一片空白？**

这是 WebKitGTK 在部分无 GPU/嵌套容器环境下的渲染问题。使用 `--no-gui` 并通过浏览器访问同一地址即可；也可以在配置中关闭 `gui.enabled`。

**如何更换播放器/使用 mpv 配置？**

`player.mpv_path` 与 `player.extra_args` 都可以改。程序会启动独立的 mpv 进程；你的 `~/.config/mpv/mpv.conf` 仍会生效，但程序会覆盖 `idle`、`keep-open`、`input-ipc-server` 等关键参数。

## 已知限制

- **不做转码**：手机浏览器直连原文件，格式兼容性取决于手机；电脑端由 mpv 解码，基本通吃。
- **只支持 DLNA**：Miracast / AirPlay / Chromecast 是不同协议，本项目不包含。
- **单播放器实例**：所有投屏和网页播放共用一个 mpv 与一个播放队列；新的投屏会替换当前播放。
- 目录浏览 API 可以列出运行用户有权限读取的目录；请只在可信局域网内使用，公网部署时务必配置 `token` 和反向代理。
- **局域网工具**：默认无加密，请只在可信网络使用；`token` 只保护控制 API，DLNA 与媒体流是开放的。
- **无播放进度持久化**：重启后不恢复上次播放位置（可通过 mpv 的 watch-later 功能自行扩展）。
- 未实现 DLNA 的 `X_` 扩展、转码、字幕转码、时间轴缩略图等高级能力。

## 项目结构

```text
src/
├── main.rs          # CLI、启动模式（原生窗口 / 纯服务）
├── config.rs        # 配置模型、默认值、MIME
├── app.rs           # AppState、HTTP 服务、SSDP 启动
├── library.rs       # 递归扫描、ffprobe 元数据、缓存
├── player.rs        # mpv JSON IPC、队列、状态机、WebSocket 状态源
├── thumbs.rs        # ffmpeg 缩略图缓存
├── web.rs           # axum 路由、REST API、Range 流、WS、鉴权
├── gui.rs           # wry/tao 原生 WebKit 窗口
└── dlna/
    ├── mod.rs       # 设备描述、SOAP 分发、AVTransport/RenderingControl
    ├── ssdp.rs      # M-SEARCH 响应与 ssdp:alive/byebye 通告
    ├── soap.rs      # SOAP / DIDL-Lite 解析与生成
    ├── scpd.rs      # 服务能力描述（SCPD）
    ├── content.rs   # ContentDirectory 浏览/搜索与目录树
    └── event.rs     # GENA 订阅与 LastChange 事件
web/                 # 内嵌的移动端 Web UI（无构建步骤）
docs/screenshots/    # README 截图
```

前端没有 Node 构建链，`index.html` / `app.js` / `style.css` 直接通过 `include_str!` 编进二进制，改完 `cargo build` 即可生效。

## 开发与测试

```bash
# 单元测试（SOAP/DIDL/时间解析）
cargo test

# 带原生窗口
cargo run

# 服务模式，便于在无桌面环境调试
cargo run --no-default-features -- --no-gui
```

本项目在开发过程中实际验证过：

- 真实 mpv 0.42 + JSON IPC：加载队列、自动续播、暂停、绝对/相对 seek、音量、静音、倍速、崩溃检测与重启、重启后队列恢复。
- HTTP Range：`206 Partial Content`、`Content-Range`、DLNA `transferMode.dlna.org` / `contentFeatures.dlna.org`。
- SSDP：单播与组播 `M-SEARCH`（MediaRenderer / MediaServer 两个设备）。
- SOAP：`SetAVTransportURI` + DIDL 元数据解析、`Play`/`Pause`/`Stop`/`Seek`、`GetPositionInfo`、`GetMediaInfo`、`GetTransportInfo`、音量/静音、`ContentDirectory Browse` / `Search`。
- GENA：`SUBSCRIBE` 初始事件与 `LastChange` 状态变化推送（SEQ/SID/NT/NTS 正确）。
- 移动端 Web UI（Playwright Chromium）：搜索、详情、投到电脑、远程暂停、50% 拖动、音量、静音、下一首、恢复播放、浏览器内 `<video>` 播放。
- 视频库文件夹管理：网页添加/移除多个文件夹、目录浏览逐级选择、重复/覆盖检测、父目录合并、空库引导、扫描期间连续增删、配置重启后保持。
- 访问口令、扫描新增/删除文件、无 mpv 时的错误提示。

## License

MIT。`mpv` 本身为 GPL/LGPL 项目，本项目只通过命令行与 IPC 调用它，不链接其代码。
