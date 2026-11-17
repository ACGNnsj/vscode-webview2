use winit::{
  application::ApplicationHandler,
  event::WindowEvent,
  event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
  window::{Window, WindowId},
};
use wry::WebViewBuilder;

#[derive(Default)]
struct App {
  window: Option<Window>,
  webview: Option<wry::WebView>,
}

impl ApplicationHandler for App {
  fn resumed(&mut self, event_loop: &ActiveEventLoop) {
    let window = event_loop
      .create_window(Window::default_attributes().with_title("native-vscode"))
      .unwrap();
    let webview = WebViewBuilder::new()
      .with_url("http://localhost:8012/")
      .with_devtools(true)
      .build(&window)
      .unwrap();
    self.window = Some(window);
    self.webview = Some(webview);
  }

  fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
    if let WindowEvent::CloseRequested = event {
      event_loop.exit();
    }
  }
}

fn main() {
  let event_loop = EventLoop::new().unwrap();
  event_loop.set_control_flow(ControlFlow::Wait);
  let mut app = App::default();
  event_loop.run_app(&mut app).unwrap();
}
