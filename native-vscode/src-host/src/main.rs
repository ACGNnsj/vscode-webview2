use native_vscode_host::{desktop::Desktop, native_io::LargeRead};
use std::path::PathBuf;
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    window::{ResizeDirection, Window, WindowId},
};
use wry::{PageLoadEvent, WebViewBuilder, WebViewBuilderExtWindows};

enum AppEvent {
    Read(LargeRead),
    FilesChanged(Vec<(String, u8)>, std::sync::mpsc::Sender<()>),
    ClosedPage,
    ChromeReady,
    Minimize,
    ToggleMaximize,
    Close,
    Drag,
    Resize(ResizeDirection),
}

fn window_message(message: &str) -> Option<AppEvent> {
    Some(match message {
        "window:ready" => AppEvent::ChromeReady,
        "window:minimize" => AppEvent::Minimize,
        "window:maximize" => AppEvent::ToggleMaximize,
        "window:close" => AppEvent::Close,
        "window:drag" => AppEvent::Drag,
        "window:n" => AppEvent::Resize(ResizeDirection::North),
        "window:ne" => AppEvent::Resize(ResizeDirection::NorthEast),
        "window:e" => AppEvent::Resize(ResizeDirection::East),
        "window:se" => AppEvent::Resize(ResizeDirection::SouthEast),
        "window:s" => AppEvent::Resize(ResizeDirection::South),
        "window:sw" => AppEvent::Resize(ResizeDirection::SouthWest),
        "window:w" => AppEvent::Resize(ResizeDirection::West),
        "window:nw" => AppEvent::Resize(ResizeDirection::NorthWest),
        _ => return None,
    })
}

struct App {
    native_io: Option<native_vscode_host::native_io::Registration>,
    webview: Option<wry::WebView>,
    window: Option<Window>,
    backend: Desktop,
    events: EventLoopProxy<AppEvent>,
    closing: bool,
    maximized: bool,
}

impl App {
    fn sync_chrome(&mut self, force: bool) {
        if let (Some(window), Some(webview)) = (&self.window, &self.webview) {
            let maximized = window.is_maximized();
            if force || maximized != self.maximized {
                self.maximized = maximized;
                let script = format!(
                    "document.documentElement?.toggleAttribute('data-native-maximized', {maximized});"
                );
                if let Err(error) = webview.evaluate_script(&script) {
                    eprintln!("update native window controls: {error}");
                }
            }
        }
    }

    fn close(&mut self, event_loop: &ActiveEventLoop) {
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

impl ApplicationHandler<AppEvent> for App {
    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        match event {
            AppEvent::Read(read) => {
                if let Some(registration) = &self.native_io {
                    if let Err(error) = registration.deliver(read) {
                        eprintln!("native I/O delivery: {error}");
                    }
                }
            }
            AppEvent::FilesChanged(changes, ack) => {
                if let Some(registration) = &self.native_io {
                    if let Err(error) = registration.deliver_changes(changes) {
                        eprintln!("workspace watch delivery: {error}");
                    }
                }
                let _ = ack.send(());
            }
            AppEvent::ClosedPage if self.closing => {
                self.native_io.take();
                self.webview.take();
                self.window.take();
                event_loop.exit();
            }
            AppEvent::ClosedPage => (),
            AppEvent::ChromeReady => self.sync_chrome(true),
            AppEvent::Close => self.close(event_loop),
            event => {
                let Some(window) = &self.window else { return };
                let result = match event {
                    AppEvent::Minimize => return window.set_minimized(true),
                    AppEvent::ToggleMaximize => {
                        return window.set_maximized(!window.is_maximized())
                    }
                    AppEvent::Drag => window.drag_window(),
                    AppEvent::Resize(direction) if !window.is_maximized() => {
                        window.drag_resize_window(direction)
                    }
                    _ => return,
                };
                if let Err(error) = result {
                    eprintln!("move or resize native window: {error}");
                }
            }
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let window = event_loop
            .create_window(
                Window::default_attributes()
                    .with_title("native-vscode")
                    .with_decorations(false),
            )
            .expect("create native window");
        let events = self.events.clone();
        let chrome_events = self.events.clone();
        let source: wry::http::Uri = self.backend.url.parse().expect("Workbench URL");
        let mut builder = WebViewBuilder::new()
            .with_url(&self.backend.url)
            .with_devtools(true)
            .with_initialization_script(include_str!("../../scripts/window-chrome.js").replace(
                "__WORKBENCH_ORIGIN__",
                self.backend.url.trim_end_matches('/'),
            ))
            .with_ipc_handler(move |request| {
                let uri = request.uri();
                if uri.scheme() == source.scheme()
                    && uri.authority() == source.authority()
                    && uri.path() == "/"
                {
                    if let Some(event) = window_message(request.body()) {
                        let _ = chrome_events.send_event(event);
                    }
                }
            })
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
                .attach(
                    &webview,
                    {
                        let events = self.events.clone();
                        move |read| {
                            let _ = events.send_event(AppEvent::Read(read));
                        }
                    },
                    {
                        let events = self.events.clone();
                        move |changes, ack| {
                            events
                                .send_event(AppEvent::FilesChanged(changes, ack))
                                .is_ok()
                        }
                    },
                )
                .expect("attach native I/O"),
        );
        self.webview = Some(webview);
        self.window = Some(window);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => self.close(event_loop),
            WindowEvent::Resized(_) => self.sync_chrome(false),
            _ => (),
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
        maximized: false,
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}
