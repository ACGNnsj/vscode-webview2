use native_vscode_host::{desktop::Desktop, native_io::LargeRead};
use std::path::PathBuf;
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    window::{Window, WindowId},
};
use wry::{PageLoadEvent, WebViewBuilder, WebViewBuilderExtWindows};

enum AppEvent {
    Read(LargeRead),
    ClosedPage,
}

struct App {
    native_io: Option<native_vscode_host::native_io::Registration>,
    webview: Option<wry::WebView>,
    window: Option<Window>,
    backend: Desktop,
    events: EventLoopProxy<AppEvent>,
    closing: bool,
}

impl ApplicationHandler<AppEvent> for App {
    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        let read = match event {
            AppEvent::Read(read) => read,
            AppEvent::ClosedPage if self.closing => {
                self.native_io.take();
                self.webview.take();
                self.window.take();
                event_loop.exit();
                return;
            }
            AppEvent::ClosedPage => return,
        };
        if let Some(registration) = &self.native_io {
            if let Err(error) = registration.deliver(read) {
                eprintln!("native I/O delivery: {error}");
            }
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let window = event_loop
            .create_window(Window::default_attributes().with_title("native-vscode"))
            .expect("create native window");
        let events = self.events.clone();
        let mut builder = WebViewBuilder::new()
            .with_url(&self.backend.url)
            .with_devtools(true)
            .with_on_page_load_handler(move |event, url| {
                if matches!(event, PageLoadEvent::Finished) && url == "about:blank" {
                    let _ = events.send_event(AppEvent::ClosedPage);
                }
            });
        if let Some(port) = std::env::var_os("VSCODE_WEBVIEW2_DEBUG_PORT") {
            builder = builder.with_additional_browser_args(format!(
                "--remote-debugging-port={}",
                port.to_string_lossy()
            ));
        }
        let webview = self
            .backend
            .native_io
            .register(builder)
            .build(&window)
            .expect("create WebView2");
        self.native_io = Some(
            self.backend
                .native_io
                .attach(&webview, {
                    let events = self.events.clone();
                    move |read| {
                        let _ = events.send_event(AppEvent::Read(read));
                    }
                })
                .expect("attach native I/O"),
        );
        self.webview = Some(webview);
        self.window = Some(window);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if let WindowEvent::CloseRequested = event {
            if let Some(webview) = &self.webview {
                // Let WebView2 run the Workbench beforeunload handlers and honor a veto.
                self.closing = true;
                if let Err(error) = webview.load_url("about:blank") {
                    self.closing = false;
                    eprintln!("close Workbench: {error}");
                }
            } else {
                event_loop.exit();
            }
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let native = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let path = |name: &str, default: PathBuf| std::env::var_os(name).map_or(default, PathBuf::from);
    let vendor = path("VSCODE_VENDOR", native.join("vendor")).canonicalize()?;
    let workspace = path("VSCODE_WORKSPACE", native.join("demo-workspace")).canonicalize()?;
    let reference = path(
        "VSCODE_REFERENCE",
        native.join("../reference/vscode-test-web"),
    )
    .canonicalize()?;
    let backend = Desktop::start(vendor, workspace, reference)?;
    eprintln!("native Workbench: {}", backend.url);
    let event_loop = EventLoop::<AppEvent>::with_user_event().build()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = App {
        native_io: None,
        webview: None,
        window: None,
        backend,
        events: event_loop.create_proxy(),
        closing: false,
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}
