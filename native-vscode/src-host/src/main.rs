use native_vscode_host::{
    desktop::{default_reference, install_root, runtime_root, Desktop},
    native_io::{LargeRead, Registration},
};
use std::{collections::HashMap, ffi::OsString, path::PathBuf};
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    window::{ResizeDirection, Window, WindowId},
};
use wry::{
    NewWindowResponse, PageLoadEvent, WebView, WebViewBuilder, WebViewBuilderExtWindows,
    WebViewExtWindows,
};

/// Logical size for the initial window: 80% of the screen width and 85% of its
/// height, clamped so the Workbench stays readable on small screens and sane on large ones.
fn initial_window_size(screen: PhysicalSize<u32>, scale: f64) -> LogicalSize<u32> {
    let width = (screen.width as f64 / scale * 0.8).clamp(960.0, 1920.0) as u32;
    let height = (screen.height as f64 / scale * 0.85).clamp(640.0, 1200.0) as u32;
    LogicalSize::new(width, height)
}

/// Places the Workbench window centered on the primary monitor at a readable size.
/// Without this winit opens a 400x300 stamp in the corner, which reads as broken.
fn initial_window(event_loop: &ActiveEventLoop) -> (LogicalSize<u32>, PhysicalPosition<i32>) {
    let Some(monitor) = event_loop.primary_monitor() else {
        return (LogicalSize::new(1280, 800), PhysicalPosition::new(0, 0));
    };
    let scale = monitor.scale_factor();
    let screen = monitor.size();
    let size = initial_window_size(screen, scale);
    let origin = monitor.position();
    let position = PhysicalPosition::new(
        origin.x + (screen.width as i32 - (size.width as f64 * scale) as i32) / 2,
        origin.y + (screen.height as i32 - (size.height as f64 * scale) as i32) / 2,
    );
    (size, position)
}

/// One native window and the WebView2 that renders the Workbench inside it.
struct Page {
    window: Window,
    webview: WebView,
    native_io: Registration,
    closing: bool,
    maximized: bool,
}

enum Chrome {
    Ready,
    Minimize,
    ToggleMaximize,
    Close,
    Drag,
    Resize(ResizeDirection),
}

enum AppEvent {
    Read(WindowId, LargeRead),
    OpenFiles(WindowId, String, bool),
    FilesChanged(WindowId, Vec<(String, u8)>, std::sync::mpsc::Sender<()>),
    ClosedPage(WindowId),
    Open(String),
    Chrome(WindowId, Chrome),
}

fn window_message(message: &str) -> Option<Chrome> {
    Some(match message {
        "window:ready" => Chrome::Ready,
        "window:minimize" => Chrome::Minimize,
        "window:maximize" => Chrome::ToggleMaximize,
        "window:close" => Chrome::Close,
        "window:drag" => Chrome::Drag,
        "window:n" => Chrome::Resize(ResizeDirection::North),
        "window:ne" => Chrome::Resize(ResizeDirection::NorthEast),
        "window:e" => Chrome::Resize(ResizeDirection::East),
        "window:se" => Chrome::Resize(ResizeDirection::SouthEast),
        "window:s" => Chrome::Resize(ResizeDirection::South),
        "window:sw" => Chrome::Resize(ResizeDirection::SouthWest),
        "window:w" => Chrome::Resize(ResizeDirection::West),
        "window:nw" => Chrome::Resize(ResizeDirection::NorthWest),
        _ => return None,
    })
}

fn allow_auxiliary_popup(url: &str) -> bool {
    url == "about:blank"
}

struct App {
    pages: HashMap<WindowId, Page>,
    backend: Desktop,
    events: EventLoopProxy<AppEvent>,
}

impl App {
    fn sync_chrome(&mut self, id: WindowId, force: bool) {
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        let maximized = page.window.is_maximized();
        if force || maximized != page.maximized {
            page.maximized = maximized;
            let script = format!(
                "document.documentElement?.toggleAttribute('data-native-maximized', {maximized});"
            );
            if let Err(error) = page.webview.evaluate_script(&script) {
                eprintln!("update native window controls: {error}");
            }
        }
    }

    /// Opens a Workbench window at `url` and wires its chrome, native I/O and watch.
    fn open(&mut self, event_loop: &ActiveEventLoop, url: &str) {
        if !url.starts_with(&self.backend.url) {
            eprintln!("ignore new window request outside the Workbench: {url}");
            return;
        }
        // ponytail: flat window cap; the Workbench itself only opens a handful.
        if self.pages.len() >= 16 {
            eprintln!("ignore new window request: window limit reached");
            return;
        }
        let (size, position) = initial_window(event_loop);
        let window = match event_loop.create_window(
            Window::default_attributes()
                .with_title("native-vscode")
                .with_decorations(false)
                .with_inner_size(size)
                .with_position(position),
        ) {
            Ok(window) => window,
            Err(error) => {
                eprintln!("create native window: {error}");
                return;
            }
        };
        let id = window.id();
        let events = self.events.clone();
        let ipc_events = self.events.clone();
        let source: wry::http::Uri = match self.backend.url.parse() {
            Ok(source) => source,
            Err(error) => {
                eprintln!("Workbench URL: {error}");
                return;
            }
        };
        let origin = self.backend.url.trim_end_matches('/');
        // The WebView2 profile lives in the data root, so a portable install keeps
        // its localStorage and browser profile across upgrades.
        let profile = self.backend.data_root.join("webview2");
        if let Err(error) = std::fs::create_dir_all(&profile) {
            eprintln!("create WebView2 profile {profile:?}: {error}");
            return;
        }
        let mut context = wry::WebContext::new(Some(profile));
        let mut builder = WebViewBuilder::new_with_web_context(&mut context)
            .with_url(url)
            .with_devtools(true)
            .with_initialization_script(format!(
                "if(location.origin==={origin:?})globalThis.__nativeConnectionToken='{}';",
                self.backend.connection_token
            ))
            .with_initialization_script(
                include_str!("../../scripts/window-chrome.js")
                    .replace("__WORKBENCH_ORIGIN__", origin),
            )
            .with_new_window_req_handler(|url, _features| {
                if allow_auxiliary_popup(&url) {
                    NewWindowResponse::Allow
                } else {
                    NewWindowResponse::Deny
                }
            })
            .with_ipc_handler(move |request| {
                let uri = request.uri();
                if uri.scheme() != source.scheme()
                    || uri.authority() != source.authority()
                    || uri.path() != "/"
                {
                    return;
                }
                let body = request.body();
                if let Some(target) = body.strip_prefix("window:open ") {
                    let _ = ipc_events.send_event(AppEvent::Open(target.to_owned()));
                } else if let Some(command) = window_message(body) {
                    let _ = ipc_events.send_event(AppEvent::Chrome(id, command));
                }
            })
            .with_on_page_load_handler(move |event, loaded| {
                if matches!(event, PageLoadEvent::Finished) && loaded == "about:blank" {
                    let _ = events.send_event(AppEvent::ClosedPage(id));
                }
            });
        // WebView2 allows one environment per user data folder, and the debugging
        // port belongs to it, so every later window joins the first one's environment.
        match self.pages.values().next() {
            Some(page) => builder = builder.with_environment(page.webview.environment()),
            None => {
                if let Some(port) = std::env::var_os("VSCODE_WEBVIEW2_DEBUG_PORT") {
                    builder = builder.with_additional_browser_args(format!(
                        "--remote-debugging-port={}",
                        port.to_string_lossy()
                    ));
                }
            }
        }
        let webview = match self.backend.native_io.register(builder).build(&window) {
            Ok(webview) => webview,
            Err(error) => {
                eprintln!("create WebView2: {error}");
                return;
            }
        };
        let native_io = match self.backend.native_io.attach(
            &webview,
            {
                let events = self.events.clone();
                move |read| {
                    let _ = events.send_event(AppEvent::Read(id, read));
                }
            },
            {
                let events = self.events.clone();
                move |request, multiple| {
                    if let Err(error) =
                        events.send_event(AppEvent::OpenFiles(id, request, multiple))
                    {
                        eprintln!("queue native file dialog: {error}");
                    }
                }
            },
            {
                let events = self.events.clone();
                move |changes, ack| {
                    events
                        .send_event(AppEvent::FilesChanged(id, changes, ack))
                        .is_ok()
                }
            },
        ) {
            Ok(registration) => registration,
            Err(error) => {
                eprintln!("attach native I/O: {error}");
                return;
            }
        };
        self.pages.insert(
            id,
            Page {
                window,
                webview,
                native_io,
                closing: false,
                maximized: false,
            },
        );
    }

    fn close(&mut self, id: WindowId) {
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        // Let WebView2 run the Workbench beforeunload handlers and honor a veto.
        // A veto cancels the navigation, so a later close request retries here.
        page.closing = true;
        if let Err(error) = page.webview.load_url("about:blank") {
            page.closing = false;
            eprintln!("close Workbench: {error}");
        }
    }
}

impl ApplicationHandler<AppEvent> for App {
    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        match event {
            AppEvent::Read(id, read) => {
                if let Some(page) = self.pages.get(&id) {
                    if let Err(error) = page.native_io.deliver(read) {
                        eprintln!("native I/O delivery: {error}");
                    }
                }
            }
            AppEvent::OpenFiles(id, request, multiple) => {
                if let Some(page) = self.pages.get(&id) {
                    if let Err(error) = page.native_io.open_files(&request, multiple) {
                        eprintln!("native file dialog: {error}");
                    }
                }
            }
            AppEvent::FilesChanged(id, changes, ack) => {
                if let Some(page) = self.pages.get(&id) {
                    if let Err(error) = page.native_io.deliver_changes(changes) {
                        eprintln!("workspace watch delivery: {error}");
                    }
                }
                let _ = ack.send(());
            }
            AppEvent::ClosedPage(id) => {
                if !self.pages.get(&id).is_some_and(|page| page.closing) {
                    return;
                }
                self.pages.remove(&id);
                if self.pages.is_empty() {
                    event_loop.exit();
                }
            }
            AppEvent::Open(url) => self.open(event_loop, &url),
            AppEvent::Chrome(id, Chrome::Ready) => self.sync_chrome(id, true),
            AppEvent::Chrome(id, Chrome::Close) => self.close(id),
            AppEvent::Chrome(id, command) => {
                let Some(page) = &self.pages.get(&id) else {
                    return;
                };
                let result = match command {
                    Chrome::Minimize => return page.window.set_minimized(true),
                    Chrome::ToggleMaximize => {
                        return page.window.set_maximized(!page.window.is_maximized());
                    }
                    Chrome::Drag => page.window.drag_window(),
                    Chrome::Resize(direction) if !page.window.is_maximized() => {
                        page.window.drag_resize_window(direction)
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
        if self.pages.is_empty() {
            let url = self.backend.url.clone();
            self.open(event_loop, &url);
        }
    }

    fn window_event(&mut self, _event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => self.close(id),
            WindowEvent::Resized(_) => self.sync_chrome(id, false),
            _ => (),
        }
    }
}

const USAGE: &str = "usage: native-vscode [folder]";

/// What the host was asked to do on the command line.
enum Command {
    /// Open the host, optionally on a workspace folder.
    Open(Option<PathBuf>),
    /// Print the usage text and exit.
    Help,
}

/// Parses the host command line. The workspace folder is the only argument:
/// one process serves one folder, like the portable package does.
fn parse_command(args: &[OsString]) -> Result<Command, String> {
    let mut folder = None;
    for arg in args {
        let text = arg.to_string_lossy();
        if text == "--help" || text == "-h" {
            return Ok(Command::Help);
        }
        if text.starts_with('-') {
            return Err(format!("unknown option: {text}\n{USAGE}"));
        }
        if folder.is_some() {
            return Err(format!("only one workspace folder can be opened\n{USAGE}"));
        }
        folder = Some(PathBuf::from(arg));
    }
    Ok(Command::Open(folder))
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let command = match parse_command(&args) {
        Ok(command) => command,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    let folder = match command {
        Command::Help => {
            println!("{USAGE}");
            return Ok(());
        }
        Command::Open(folder) => folder,
    };
    // The runtime root holds the read-only payload and may be relocated with
    // `VSCODE_RUNTIME`; the install root stays with the executable, so user
    // data and the bundled reference server do not move with the runtime.
    let runtime = runtime_root()?;
    let install = install_root()?;
    if std::env::var_os("VSCODE_DATA").is_none() {
        std::env::set_var("VSCODE_DATA", install.join(".srv-data"));
    }
    let path = |name: &str, default: PathBuf| std::env::var_os(name).map_or(default, PathBuf::from);
    let vendor = path("VSCODE_VENDOR", runtime.join("vendor")).canonicalize()?;
    // The command line wins over the environment: the portable package ships no
    // environment, so a folder argument is the only way to open real work.
    let workspace = match folder {
        Some(folder) => {
            if !folder.is_dir() {
                let reason = if folder.exists() {
                    "is not a folder"
                } else {
                    "does not exist"
                };
                eprintln!("workspace {reason}: {}", folder.display());
                std::process::exit(2);
            }
            folder
        }
        None => path("VSCODE_WORKSPACE", install.join("demo-workspace")),
    };
    let reference = path("VSCODE_REFERENCE", default_reference(&install)).canonicalize()?;
    let backend = Desktop::start(vendor, workspace, reference)?;
    eprintln!("native Workbench: {}", backend.url);
    let event_loop = EventLoop::<AppEvent>::with_user_event().build()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = App {
        pages: HashMap::new(),
        backend,
        events: event_loop.create_proxy(),
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_selects_the_workspace_folder() {
        assert!(matches!(parse_command(&[]), Ok(Command::Open(None))));
        assert!(matches!(
            parse_command(&[OsString::from("-h")]),
            Ok(Command::Help)
        ));
        assert!(matches!(
            parse_command(&[OsString::from("--help")]),
            Ok(Command::Help)
        ));
        let folder = PathBuf::from("D:/work");
        let command = parse_command(&[folder.clone().into_os_string()]).unwrap();
        assert!(matches!(command, Command::Open(Some(ref open)) if open == &folder));
        assert!(parse_command(&[OsString::from("--bogus")]).is_err());
        assert!(parse_command(&[OsString::from("a"), OsString::from("b")]).is_err());
    }

    #[test]
    fn initial_window_size_tracks_the_screen_and_stays_readable() {
        let size = initial_window_size(PhysicalSize::new(2880, 1800), 2.0);
        assert_eq!((size.width, size.height), (1152, 765));
        let tiny = initial_window_size(PhysicalSize::new(800, 600), 1.0);
        assert_eq!((tiny.width, tiny.height), (960, 640));
        let huge = initial_window_size(PhysicalSize::new(3840, 2160), 1.0);
        assert_eq!((huge.width, huge.height), (1920, 1200));
    }

    #[test]
    fn auxiliary_popup_requires_exact_about_blank() {
        assert!(allow_auxiliary_popup("about:blank"));
        for url in [
            "",
            "ABOUT:BLANK",
            "about:blank?query",
            "about:blank#fragment",
            "about:blank-extra",
            "https://example.com/",
            "http://localhost:51789/",
        ] {
            assert!(
                !allow_auxiliary_popup(url),
                "unexpected native popup: {url}"
            );
        }
    }
}
