use std::sync::Arc;
use tokio::sync::watch;

/// 打开一个原生 WebKit 窗口来承载控制页面。
/// 失败时返回错误，由 main 回退到系统浏览器。
#[cfg(feature = "gui")]
pub fn run(
    url: &str,
    shutdown: Arc<watch::Sender<bool>>,
    width: u32,
    height: u32,
) -> anyhow::Result<()> {
    use tao::dpi::LogicalSize;
    use tao::event::{Event, WindowEvent};
    use tao::event_loop::{ControlFlow, EventLoop};
    use tao::platform::unix::WindowExtUnix;
    use tao::window::WindowBuilder;
    use wry::{WebViewBuilder, WebViewBuilderExtUnix};

    let event_loop = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title("MPV Cast · 视频投屏与媒体库")
        .with_inner_size(LogicalSize::new(
            width.max(760) as f64,
            height.max(520) as f64,
        ))
        .with_min_inner_size(LogicalSize::new(720.0, 480.0))
        .build(&event_loop)?;

    let vbox = window
        .default_vbox()
        .ok_or_else(|| anyhow::anyhow!("无法创建 GTK 容器"))?;
    let _webview = WebViewBuilder::new()
        .with_url(url)
        .with_background_color((10, 11, 13, 255))
        .with_devtools(false)
        .build_gtk(vbox)?;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        if let Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } = event
        {
            let _ = shutdown.send(true);
            // 给 HTTP 服务与 SSDP byebye 一点时间。
            std::thread::sleep(std::time::Duration::from_millis(280));
            *control_flow = ControlFlow::Exit;
        }
    })
}

#[cfg(not(feature = "gui"))]
pub fn run(
    _url: &str,
    _shutdown: Arc<watch::Sender<bool>>,
    _width: u32,
    _height: u32,
) -> anyhow::Result<()> {
    anyhow::bail!("此版本编译时未启用 gui 特性")
}
