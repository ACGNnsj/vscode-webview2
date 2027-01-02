// The library target hosts the modules that the host binary and the
// integration tests consume, so a library build alone cannot see those uses.
#![cfg_attr(test, allow(dead_code))]

#[cfg(windows)]
pub mod bridge;
pub mod bridge_ws;
pub mod conpty;
pub mod crash_recovery;
pub mod data_root;
#[cfg(windows)]
pub mod desktop;
pub mod devcontainer;
pub mod docker;
pub mod doctor;
pub mod dwm_appearance;
pub mod eh_frame;
#[cfg(windows)]
pub mod eh_pipe;
#[cfg(windows)]
pub mod extension_cli;
#[cfg(windows)]
pub mod extensions;
#[cfg(windows)]
pub mod gallery;
pub mod host_log;
#[cfg(windows)]
pub mod jump_list;
pub mod launch;
pub mod management;
pub mod memory_policy;
#[cfg(windows)]
pub mod native_io;
#[cfg(windows)]
pub mod permissions;
pub mod process_tree;
pub mod profile_snapshot;
pub mod relay;
pub mod remote_diagnostics;
pub mod remote_proxy;
pub mod remote_server;
pub mod secrets;
#[cfg(windows)]
pub mod service_data;
pub mod session_state;
pub mod shell_integration;
#[cfg(windows)]
pub mod ssh;
pub mod static_assets;
pub mod taskbar;
#[cfg(windows)]
pub mod terminal;
pub mod toast;
pub mod uninstall_metadata;
pub mod update;
pub mod vsda;
pub mod vsix;
pub mod window_state;
pub mod workbench_html;
pub mod workbench_http;
pub mod workspace;
pub mod workspace_state;
pub mod wsl;

#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
