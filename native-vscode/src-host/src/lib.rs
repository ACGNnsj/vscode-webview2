#[cfg(windows)]
pub mod bridge;
mod bridge_ws;
#[cfg(windows)]
pub mod desktop;
mod eh_frame;
#[cfg(windows)]
mod eh_pipe;
#[cfg(windows)]
mod extension_cli;
#[cfg(windows)]
mod extensions;
mod management;
#[cfg(windows)]
pub mod native_io;
mod process_tree;
mod relay;
#[cfg(windows)]
mod service_data;
#[cfg(windows)]
mod terminal;
mod vsda;
mod vsix;
mod workbench_html;
mod workbench_http;
