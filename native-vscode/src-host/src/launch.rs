//! CLI launch helpers: the official Web payload contract and single-instance rendezvous.
//!
//! Pure helpers so argument/payload/URI logic is unit-testable without a WebView.

use std::{
    fs, io,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub const USAGE: &str = "usage: native-vscode [options] [folder|file ...]\n\nOptions:\n  --goto <file:line[:col]>  open a file at a position\n  --diff <left> <right>, -d compare two files\n  --profile <name>          open with a named profile\n  --remote wsl+<distro>     open a Linux folder, workspace or position in WSL\n  --remote ssh-remote+<host> open a Linux folder, workspace or position over SSH\n  --remote attached-container+<name|hex> open a Linux folder or workspace in a running Docker container\n  --new-window, -n          open in a new window\n  --reuse-window, -r        reuse the current window\n  --add <folder>, -a        add folder(s) to the last active window\n  --wait, -w                wait until the opened editor is closed\n  --folder-uri <uri>        open a local (file://) or remote (vscode-remote://) folder URI\n  --file-uri <uri>          open a local (file://) or remote (vscode-remote://) file URI\n  --open-url <url>          open a native-vscode:// or vscode:// URL\n  --disable-extensions      disable all installed user extensions\n  --disable-extension <id>  disable a specific extension by id (repeatable)\n  --user-data-dir <dir>     override the user data directory\n  --extensions-dir <dir>    override the extensions directory\n  -                         read input from stdin into a new editor\n  --register-shell          add Explorer context menu and Open with entries\n  --unregister-shell        remove them\n  --register-path           add the native-vscode CLI to the user PATH (exit 3: already there)\n  --unregister-path         remove it\n  --register-protocol       register the native-vscode:// URL protocol handler\n  --unregister-protocol     remove it\n  --list-extensions         list installed extensions\n  --show-versions           show versions with --list-extensions\n  --install-extension <id|vsix> install an extension by id[@version] or .vsix path\n  --pre-release             install pre-release version with --install-extension\n  --uninstall-extension <id> uninstall an extension\n  --export-profile <file>   export default profile settings, keybindings, snippets & extensions\n  --import-profile <file>   import a profile snapshot exported by --export-profile\n  --install-extensions      install missing extensions with --import-profile\n  --migrate-vscode          migrate settings, keybindings, snippets & extensions from official VS Code\n  --dry-run                 preview --migrate-vscode without writing files or installing extensions\n  --vscode-user-dir <dir>   override the official VS Code User directory for --migrate-vscode\n  --vscode-extensions-dir <dir> override the official VS Code extensions directory for --migrate-vscode\n  --no-install-extensions   skip installing extensions during --migrate-vscode\n  --status                  print host and environment diagnostics\n  --doctor                  run one-shot diagnostics report\n  --bundle <path>           with --doctor, write a sanitized .zip diagnostic bundle\n  -v, --version             print version information\n  -h, --help                print this help";

/// Largest control frame the host accepts.
const CONTROL_FRAME_LIMIT: usize = 64 * 1024;
/// Total time budget for one control frame.
const CONTROL_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

/// Authority placeholder embedded in remote launch payloads. A remote window
/// is constructed before the WSL/SSH proxy port exists, so payload URIs carry
/// this marker and the page server substitutes the live proxy authority
/// before the Workbench bootstrap reads them.
pub const REMOTE_PAYLOAD_AUTHORITY: &str = "__native_remote__";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenRequest {
    pub folders: Vec<PathBuf>,
    /// A `.code-workspace` file: the backend roots at its directory and the
    /// Workbench opens every folder named inside it.
    pub workspace_file: Option<PathBuf>,
    pub files: Vec<PathBuf>,
    pub goto: Option<String>,
    pub diff: Option<(PathBuf, PathBuf)>,
    pub profile: Option<String>,
    /// Open the folder on another backend instead of this Windows host.
    pub remote: Option<RemoteTarget>,
    pub add: bool,
    pub read_stdin: bool,
    pub wait: bool,
    pub new_window: bool,
    pub reuse_window: bool,
    pub action: Option<String>,
}

/// The backend a request targets: WSL distro, SSH host, or Docker container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteTarget {
    Wsl { distro: String },
    Ssh { host: String },
    Container { container: String },
}

impl RemoteTarget {
    /// Parse the official `--remote` authority syntax (`wsl+<distro>`,
    /// `ssh-remote+<host>`, or `attached-container+<name|hex>`).
    pub fn parse(spec: &str) -> Result<Self, String> {
        if let Some(distro) = spec.strip_prefix("wsl+") {
            crate::wsl::validate_distro(distro)?;
            return Ok(Self::Wsl {
                distro: distro.to_owned(),
            });
        }
        if let Some(host) = spec.strip_prefix("ssh-remote+") {
            crate::ssh::validate_ssh_host(host)?;
            return Ok(Self::Ssh {
                host: host.to_owned(),
            });
        }
        if let Some(raw) = spec.strip_prefix("attached-container+") {
            let container = crate::docker::parse_attached_container_authority(raw)?;
            return Ok(Self::Container { container });
        }
        Err(format!(
            "unsupported remote authority: {spec} (only wsl+<distro>, ssh-remote+<host>, and attached-container+<name|hex> are supported)"
        ))
    }

    /// The authority spelling used on the command line and the control channel.
    pub fn spec(&self) -> String {
        match self {
            Self::Wsl { distro } => format!("wsl+{distro}"),
            Self::Ssh { host } => format!("ssh-remote+{host}"),
            Self::Container { container } => format!("attached-container+{container}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionAction {
    List { show_versions: bool },
    Install { target: String, pre_release: bool },
    Uninstall { id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileAction {
    Export(PathBuf),
    Import {
        path: PathBuf,
        install_extensions: bool,
    },
    MigrateVscode {
        dry_run: bool,
        install_extensions: bool,
        vscode_user_dir: Option<PathBuf>,
        vscode_extensions_dir: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchArgs {
    Help,
    Version,
    Status,
    Doctor { bundle: Option<PathBuf> },
    Extension(ExtensionAction),
    Profile(ProfileAction),
    // Boxed: OpenRequest carries every launch option, and the enum is
    // returned by value on the hot startup path.
    Open(Box<OpenRequest>),
}

/// Parse the host command line. Positional paths are classified by `is_dir()`:
/// directories become workspaces, `.code-workspace` files open as multi-root
/// workspaces, and other files become payload `openFile` entries.
enum PendingExtension {
    List,
    Install(String),
    Uninstall(String),
}

fn finish_extension_action(
    action: Option<PendingExtension>,
    show_versions: bool,
    pre_release: bool,
    has_launch_args: bool,
) -> Result<Option<LaunchArgs>, String> {
    if action.is_none() {
        if show_versions {
            return Err(format!(
                "--show-versions requires --list-extensions\n{USAGE}"
            ));
        }
        if pre_release {
            return Err(format!(
                "--pre-release requires --install-extension\n{USAGE}"
            ));
        }
        return Ok(None);
    }
    if has_launch_args {
        return Err(format!(
            "extension management flags cannot be combined with launch options\n{USAGE}"
        ));
    }
    match action.unwrap() {
        PendingExtension::List => {
            if pre_release {
                return Err(format!(
                    "--pre-release requires --install-extension\n{USAGE}"
                ));
            }
            Ok(Some(LaunchArgs::Extension(ExtensionAction::List {
                show_versions,
            })))
        }
        PendingExtension::Install(target) => {
            if show_versions {
                return Err(format!(
                    "--show-versions requires --list-extensions\n{USAGE}"
                ));
            }
            let is_vsix = target
                .rsplit_once('.')
                .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("vsix"));
            if pre_release && is_vsix {
                return Err(format!(
                    "--pre-release cannot be combined with a .vsix path\n{USAGE}"
                ));
            }
            Ok(Some(LaunchArgs::Extension(ExtensionAction::Install {
                target,
                pre_release,
            })))
        }
        PendingExtension::Uninstall(id) => {
            if show_versions {
                return Err(format!(
                    "--show-versions requires --list-extensions\n{USAGE}"
                ));
            }
            if pre_release {
                return Err(format!(
                    "--pre-release requires --install-extension\n{USAGE}"
                ));
            }
            Ok(Some(LaunchArgs::Extension(ExtensionAction::Uninstall {
                id,
            })))
        }
    }
}

enum PendingProfile {
    Export(PathBuf),
    Import(PathBuf),
    MigrateVscode,
}

#[allow(clippy::too_many_arguments)]
fn finish_profile_action(
    action: Option<PendingProfile>,
    install_extensions: bool,
    no_install_extensions: bool,
    dry_run: bool,
    vscode_user_dir: Option<PathBuf>,
    vscode_extensions_dir: Option<PathBuf>,
    has_other_args: bool,
) -> Result<Option<LaunchArgs>, String> {
    let has_migrate_opt = dry_run || vscode_user_dir.is_some() || vscode_extensions_dir.is_some();
    if action.is_none() {
        if install_extensions {
            return Err(format!(
                "--install-extensions requires --import-profile\n{USAGE}"
            ));
        }
        if no_install_extensions {
            return Err(format!(
                "--no-install-extensions requires --migrate-vscode\n{USAGE}"
            ));
        }
        if dry_run {
            return Err(format!("--dry-run requires --migrate-vscode\n{USAGE}"));
        }
        if vscode_user_dir.is_some() {
            return Err(format!(
                "--vscode-user-dir requires --migrate-vscode\n{USAGE}"
            ));
        }
        if vscode_extensions_dir.is_some() {
            return Err(format!(
                "--vscode-extensions-dir requires --migrate-vscode\n{USAGE}"
            ));
        }
        return Ok(None);
    }
    if has_other_args {
        return Err(format!(
            "profile snapshot flags cannot be combined with other options\n{USAGE}"
        ));
    }
    match action.unwrap() {
        PendingProfile::Export(path) => {
            if install_extensions || no_install_extensions || has_migrate_opt {
                return Err(format!(
                    "--export-profile cannot be combined with import or migration flags\n{USAGE}"
                ));
            }
            Ok(Some(LaunchArgs::Profile(ProfileAction::Export(path))))
        }
        PendingProfile::Import(path) => {
            if no_install_extensions || has_migrate_opt {
                return Err(format!(
                    "--import-profile cannot be combined with --migrate-vscode flags\n{USAGE}"
                ));
            }
            Ok(Some(LaunchArgs::Profile(ProfileAction::Import {
                path,
                install_extensions,
            })))
        }
        PendingProfile::MigrateVscode => {
            if install_extensions && no_install_extensions {
                return Err(format!(
                    "--install-extensions and --no-install-extensions are exclusive\n{USAGE}"
                ));
            }
            Ok(Some(LaunchArgs::Profile(ProfileAction::MigrateVscode {
                dry_run,
                install_extensions: !no_install_extensions,
                vscode_user_dir,
                vscode_extensions_dir,
            })))
        }
    }
}

pub fn parse_args(args: &[std::ffi::OsString]) -> Result<LaunchArgs, String> {
    let mut req = OpenRequest::default();
    // Positionals wait until the loop ends: `--remote` decides whether they
    // are Linux folders or Windows paths, wherever it appears on the line.
    let mut positionals: Vec<std::ffi::OsString> = Vec::new();
    let mut ext_action: Option<PendingExtension> = None;
    let mut profile_action: Option<PendingProfile> = None;
    let mut install_extensions = false;
    let mut no_install_extensions = false;
    let mut dry_run = false;
    let mut vscode_user_dir: Option<PathBuf> = None;
    let mut vscode_extensions_dir: Option<PathBuf> = None;
    let mut doctor = false;
    let mut bundle_path: Option<PathBuf> = None;
    let mut show_versions = false;
    let mut pre_release = false;
    let mut has_launch_flag = false;
    let mut has_local_uri = false;
    let mut i = 0;
    while i < args.len() {
        let text = args[i].to_string_lossy();
        match text.as_ref() {
            "--help" | "-h" => return Ok(LaunchArgs::Help),
            "--version" | "-v" => return Ok(LaunchArgs::Version),
            "--status" => return Ok(LaunchArgs::Status),
            "--doctor" => doctor = true,
            "--bundle" => {
                if bundle_path.is_some() {
                    return Err(format!("--bundle specified more than once\n{USAGE}"));
                }
                let Some(path) = operand(args, i + 1) else {
                    return Err(format!("--bundle needs a value\n{USAGE}"));
                };
                bundle_path = Some(PathBuf::from(path));
                i += 1;
            }
            "--list-extensions" => {
                if ext_action.is_some() {
                    return Err(format!(
                        "specify only one extension management action\n{USAGE}"
                    ));
                }
                ext_action = Some(PendingExtension::List);
            }
            "--show-versions" => show_versions = true,
            "--install-extension" => {
                if ext_action.is_some() {
                    return Err(format!(
                        "specify only one extension management action\n{USAGE}"
                    ));
                }
                let Some(target) = operand(args, i + 1) else {
                    return Err(format!("--install-extension needs a value\n{USAGE}"));
                };
                ext_action = Some(PendingExtension::Install(target));
                i += 1;
            }
            "--pre-release" => pre_release = true,
            "--uninstall-extension" => {
                if ext_action.is_some() {
                    return Err(format!(
                        "specify only one extension management action\n{USAGE}"
                    ));
                }
                let Some(id) = operand(args, i + 1) else {
                    return Err(format!("--uninstall-extension needs a value\n{USAGE}"));
                };
                ext_action = Some(PendingExtension::Uninstall(id));
                i += 1;
            }
            "--export-profile" => {
                if profile_action.is_some() {
                    return Err(format!("specify only one profile snapshot action\n{USAGE}"));
                }
                let Some(path) = operand(args, i + 1) else {
                    return Err(format!("--export-profile needs a value\n{USAGE}"));
                };
                profile_action = Some(PendingProfile::Export(PathBuf::from(path)));
                i += 1;
            }
            "--import-profile" => {
                if profile_action.is_some() {
                    return Err(format!("specify only one profile snapshot action\n{USAGE}"));
                }
                let Some(path) = operand(args, i + 1) else {
                    return Err(format!("--import-profile needs a value\n{USAGE}"));
                };
                profile_action = Some(PendingProfile::Import(PathBuf::from(path)));
                i += 1;
            }
            "--install-extensions" => install_extensions = true,
            "--no-install-extensions" => no_install_extensions = true,
            "--migrate-vscode" => {
                if profile_action.is_some() {
                    return Err(format!("specify only one profile snapshot action\n{USAGE}"));
                }
                profile_action = Some(PendingProfile::MigrateVscode);
            }
            "--dry-run" => dry_run = true,
            "--vscode-user-dir" => {
                let Some(dir) = operand(args, i + 1) else {
                    return Err(format!("--vscode-user-dir needs a value\n{USAGE}"));
                };
                if vscode_user_dir.is_some() {
                    return Err(format!(
                        "--vscode-user-dir specified more than once\n{USAGE}"
                    ));
                }
                vscode_user_dir = Some(PathBuf::from(dir));
                i += 1;
            }
            "--vscode-extensions-dir" => {
                let Some(dir) = operand(args, i + 1) else {
                    return Err(format!("--vscode-extensions-dir needs a value\n{USAGE}"));
                };
                if vscode_extensions_dir.is_some() {
                    return Err(format!(
                        "--vscode-extensions-dir specified more than once\n{USAGE}"
                    ));
                }
                vscode_extensions_dir = Some(PathBuf::from(dir));
                i += 1;
            }
            "-g" | "--goto" => {
                has_launch_flag = true;
                i += parse_goto(args, i, &mut req)?;
            }
            "-d" | "--diff" => {
                has_launch_flag = true;
                i += parse_diff(args, i, &mut req)?;
            }
            "--profile" => {
                has_launch_flag = true;
                i += parse_profile(args, i, &mut req)?;
            }
            "--remote" => {
                has_launch_flag = true;
                i += parse_remote(args, i, &mut req)?;
            }
            "--folder-uri" => {
                has_launch_flag = true;
                let (consumed, is_local) = parse_folder_uri(args, i, &mut req)?;
                has_local_uri |= is_local;
                i += consumed;
            }
            "--file-uri" => {
                has_launch_flag = true;
                let (consumed, is_local) = parse_file_uri_flag(args, i, &mut req)?;
                has_local_uri |= is_local;
                i += consumed;
            }
            "--open-url" => {
                has_launch_flag = true;
                let Some(value) = operand(args, i + 1) else {
                    return Err(format!("--open-url needs a value\n{USAGE}"));
                };
                if !is_protocol_url(&value) {
                    return Err(format!(
                        "invalid protocol URL: {}\n{USAGE}",
                        redact_url_for_error(&value)
                    ));
                }
                positionals.push(std::ffi::OsString::from(value));
                i += 1;
            }
            "--add" | "-a" => {
                has_launch_flag = true;
                req.add = true;
            }
            "-" => {
                has_launch_flag = true;
                req.read_stdin = true;
            }
            "--wait" | "-w" => {
                has_launch_flag = true;
                req.wait = true;
            }
            "--new-window" | "-n" => {
                has_launch_flag = true;
                req.new_window = true;
            }
            "--reuse-window" | "-r" => {
                has_launch_flag = true;
                req.reuse_window = true;
            }
            _ if text.starts_with(char::from(45)) => {
                return Err(format!("unknown option: {text}\n{USAGE}"))
            }
            _ => positionals.push(args[i].clone()),
        }
        i += 1;
    }
    if bundle_path.is_some() && !doctor {
        return Err(format!("--bundle requires --doctor\n{USAGE}"));
    }
    if doctor {
        if profile_action.is_some()
            || install_extensions
            || no_install_extensions
            || dry_run
            || vscode_user_dir.is_some()
            || vscode_extensions_dir.is_some()
            || ext_action.is_some()
            || show_versions
            || pre_release
            || has_launch_flag
            || !positionals.is_empty()
        {
            return Err(format!(
                "--doctor cannot be combined with other options\n{USAGE}"
            ));
        }
        return Ok(LaunchArgs::Doctor {
            bundle: bundle_path,
        });
    }
    if let Some(profile) = finish_profile_action(
        profile_action,
        install_extensions,
        no_install_extensions,
        dry_run,
        vscode_user_dir,
        vscode_extensions_dir,
        ext_action.is_some()
            || show_versions
            || pre_release
            || has_launch_flag
            || !positionals.is_empty(),
    )? {
        return Ok(profile);
    }
    if let Some(ext) = finish_extension_action(
        ext_action,
        show_versions,
        pre_release,
        has_launch_flag || !positionals.is_empty(),
    )? {
        return Ok(ext);
    }
    // Establish remote mode from any `vscode://vscode-remote/` link before
    // classifying plain positional paths, so `/srv/app vscode://vscode-remote/...`
    // behaves identically in either argument order.
    for arg in &positionals {
        let text = arg.to_string_lossy();
        if is_protocol_url(&text) && is_vscode_remote_url(&text) {
            parse_vscode_url(&text, &mut req)?;
        }
    }
    // One ordered pass keeps the payload's file order identical to the line.
    for arg in &positionals {
        let text = arg.to_string_lossy();
        // OS `vscode://` and `native-vscode://` links arrive as one positional
        // argument (or via `--open-url`); map them onto the same open/goto
        // request a CLI launch builds, so handoff and cold start share one path.
        if is_protocol_url(&text) {
            if !is_vscode_remote_url(&text) {
                parse_vscode_url(&text, &mut req)?;
            }
        } else {
            classify_path(&mut req, arg)?;
        }
    }
    if has_local_uri && req.remote.is_some() {
        return Err(format!(
            "local file:// URI flags cannot be combined with --remote\n{USAGE}"
        ));
    }
    validate_request(&req)?;
    Ok(LaunchArgs::Open(Box::new(req)))
}

/// The next argument, when it is a real operand rather than a flag.
fn operand(args: &[std::ffi::OsString], index: usize) -> Option<String> {
    let value = args.get(index)?.to_string_lossy();
    (!value.is_empty() && !value.starts_with(char::from(45))).then(|| value.into_owned())
}

fn parse_goto(
    args: &[std::ffi::OsString],
    index: usize,
    req: &mut OpenRequest,
) -> Result<usize, String> {
    let Some(value) = operand(args, index + 1) else {
        return Err(format!("--goto needs a value\n{USAGE}"));
    };
    if req.goto.is_some() {
        return Err(format!("--goto specified more than once\n{USAGE}"));
    }
    req.goto = Some(value);
    Ok(1)
}

fn parse_diff(
    args: &[std::ffi::OsString],
    index: usize,
    req: &mut OpenRequest,
) -> Result<usize, String> {
    let (Some(left), Some(right)) = (operand(args, index + 1), operand(args, index + 2)) else {
        return Err(format!("--diff needs two files\n{USAGE}"));
    };
    if req.diff.is_some() {
        return Err(format!("--diff specified more than once\n{USAGE}"));
    }
    req.diff = Some((PathBuf::from(left), PathBuf::from(right)));
    Ok(2)
}

fn parse_profile(
    args: &[std::ffi::OsString],
    index: usize,
    req: &mut OpenRequest,
) -> Result<usize, String> {
    let Some(value) = operand(args, index + 1) else {
        return Err(format!("--profile needs a value\n{USAGE}"));
    };
    if req.profile.is_some() {
        return Err(format!("--profile specified more than once\n{USAGE}"));
    }
    req.profile = Some(value);
    Ok(1)
}

fn parse_remote(
    args: &[std::ffi::OsString],
    index: usize,
    req: &mut OpenRequest,
) -> Result<usize, String> {
    let Some(value) = operand(args, index + 1) else {
        return Err(format!("--remote needs a value\n{USAGE}"));
    };
    if req.remote.is_some() {
        return Err(format!("--remote specified more than once\n{USAGE}"));
    }
    req.remote = Some(RemoteTarget::parse(&value)?);
    Ok(1)
}

/// Strips `vscode://` or `native-vscode://` (case-insensitively) and returns
/// the remainder of the URL.
fn strip_protocol_scheme(spec: &str) -> Option<&str> {
    if spec
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("vscode://"))
    {
        return Some(&spec[9..]);
    }
    if spec
        .get(..16)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("native-vscode://"))
    {
        return Some(&spec[16..]);
    }
    None
}

fn is_protocol_url(spec: &str) -> bool {
    strip_protocol_scheme(spec).is_some()
}

fn is_vscode_remote_url(spec: &str) -> bool {
    strip_protocol_scheme(spec)
        .and_then(|rest| rest.get(..14))
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("vscode-remote/"))
}

fn apply_remote_target(req: &mut OpenRequest, target: RemoteTarget) -> Result<(), String> {
    match &req.remote {
        Some(existing) if *existing != target => {
            Err(format!("--remote specified more than once\n{USAGE}"))
        }
        Some(_) => Ok(()),
        None => {
            req.remote = Some(target);
            Ok(())
        }
    }
}

/// Strips query string and fragment before interpolating a rejected URL/URI
/// into an error message, so tokens or secrets never leak to stderr or logs.
fn redact_url_for_error(raw: &str) -> &str {
    raw.split(['?', '#']).next().unwrap_or(raw)
}

fn parse_folder_uri(
    args: &[std::ffi::OsString],
    index: usize,
    req: &mut OpenRequest,
) -> Result<(usize, bool), String> {
    let Some(value) = operand(args, index + 1) else {
        return Err(format!("--folder-uri needs a value\n{USAGE}"));
    };
    if let Some(remote_req) = parse_vscode_remote_uri(&value, true) {
        if remote_req.goto.is_some() {
            return Err(format!(
                "invalid --folder-uri: {}\n{USAGE}",
                redact_url_for_error(&value)
            ));
        }
        apply_remote_target(req, remote_req.remote)?;
        if !req.folders.is_empty() || req.workspace_file.is_some() {
            return Err(format!(
                "only one folder or workspace can open with --remote\n{USAGE}"
            ));
        }
        if remote_req
            .path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("code-workspace"))
        {
            req.workspace_file = Some(remote_req.path);
        } else {
            req.folders.push(remote_req.path);
        }
        return Ok((1, false));
    }
    if let Some((path, _)) = parse_file_uri(&value, false) {
        if req.remote.is_some() {
            return Err(format!(
                "--folder-uri with file:// cannot be combined with --remote\n{USAGE}"
            ));
        }
        req.folders.push(path);
        return Ok((1, true));
    }
    Err(format!(
        "invalid --folder-uri: {}\n{USAGE}",
        redact_url_for_error(&value)
    ))
}

fn parse_file_uri_flag(
    args: &[std::ffi::OsString],
    index: usize,
    req: &mut OpenRequest,
) -> Result<(usize, bool), String> {
    let Some(value) = operand(args, index + 1) else {
        return Err(format!("--file-uri needs a value\n{USAGE}"));
    };
    if let Some(remote_req) = parse_vscode_remote_uri(&value, false) {
        apply_remote_target(req, remote_req.remote)?;
        if req.goto.is_some() {
            return Err(format!("--goto specified more than once\n{USAGE}"));
        }
        let spec = remote_req
            .goto
            .unwrap_or_else(|| remote_req.path.to_string_lossy().into_owned());
        req.goto = Some(spec);
        return Ok((1, false));
    }
    if let Some((path, goto)) = parse_file_uri(&value, true) {
        if goto.is_none()
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("code-workspace"))
        {
            if req.workspace_file.is_some() {
                return Err(format!("only one workspace file can open\n{USAGE}"));
            }
            req.workspace_file = Some(path);
            return Ok((1, true));
        }
        if goto.is_some() && req.goto.is_some() {
            return Err(format!("--goto specified more than once\n{USAGE}"));
        }
        if goto.is_some() {
            req.goto = goto;
        }
        req.files.push(path);
        return Ok((1, true));
    }
    Err(format!(
        "invalid --file-uri: {}\n{USAGE}",
        redact_url_for_error(&value)
    ))
}

fn parse_vscode_url(text: &str, req: &mut OpenRequest) -> Result<(), String> {
    if let Some(rest) = strip_protocol_scheme(text) {
        if let Some(action) = rest
            .strip_prefix("action/")
            .or_else(|| rest.strip_prefix("ACTION/"))
        {
            let normalized = action.trim_end_matches('/').to_ascii_lowercase();
            if matches!(normalized.as_str(), "apply-update" | "focus-window") {
                req.action = Some(normalized);
                return Ok(());
            }
            return Err(format!(
                "unsupported native-vscode action URL: {}
{USAGE}",
                redact_url_for_error(text)
            ));
        }
    }
    if is_vscode_remote_url(text) {
        let Some(remote_req) = vscode_remote_url_request(text) else {
            return Err(format!(
                "invalid vscode:// URL: {}\n{USAGE}",
                redact_url_for_error(text)
            ));
        };
        if req.remote.is_some() {
            return Err(format!("--remote specified more than once\n{USAGE}"));
        }
        req.remote = Some(remote_req.remote);
        if let Some(goto) = remote_req.goto {
            if req.goto.is_some() {
                return Err(format!("--goto specified more than once\n{USAGE}"));
            }
            req.goto = Some(goto);
            return Ok(());
        }
        if !req.folders.is_empty() || req.workspace_file.is_some() {
            return Err(format!(
                "only one folder or workspace can open with --remote\n{USAGE}"
            ));
        }
        if remote_req
            .path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("code-workspace"))
        {
            req.workspace_file = Some(remote_req.path);
        } else {
            req.folders.push(remote_req.path);
        }
        return Ok(());
    }
    let Some((path, goto)) = vscode_url_request(text) else {
        return Err(format!(
            "invalid vscode:// URL: {}\n{USAGE}",
            redact_url_for_error(text)
        ));
    };
    if goto.is_some() && req.goto.is_some() {
        return Err(format!("--goto specified more than once\n{USAGE}"));
    }
    if goto.is_some() {
        req.goto = goto;
    }
    req.files.push(path);
    Ok(())
}

fn classify_path(req: &mut OpenRequest, arg: &std::ffi::OsString) -> Result<(), String> {
    let path = PathBuf::from(arg);
    if req.remote.is_some() {
        // A positional path in a remote window is a Linux path: the Windows
        // file system cannot classify it (`is_dir()` would misread
        // `/home/me/app.v2` as a file), so only the extension decides.
        // `.code-workspace` opens as a multi-root workspace file; anything
        // else is a folder. The two stay mutually exclusive.
        if !req.folders.is_empty() || req.workspace_file.is_some() {
            return Err(format!(
                "only one folder or workspace can open with --remote\n{USAGE}"
            ));
        }
        if path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("code-workspace"))
        {
            req.workspace_file = Some(path);
        } else {
            req.folders.push(path);
        }
        return Ok(());
    }
    if path.is_dir() {
        req.folders.push(path);
    } else if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("code-workspace"))
    {
        if req.workspace_file.is_some() {
            return Err(format!("only one workspace file can open\n{USAGE}"));
        }
        req.workspace_file = Some(path);
    } else {
        req.files.push(path);
    }
    Ok(())
}

fn validate_request(req: &OpenRequest) -> Result<(), String> {
    if req.diff.is_some() && req.goto.is_some() {
        return Err(format!("--diff and --goto are exclusive\n{USAGE}"));
    }
    if req.diff.is_some() && !req.files.is_empty() {
        return Err(format!(
            "--diff cannot be combined with file arguments\n{USAGE}"
        ));
    }
    if req.new_window && req.reuse_window {
        return Err(format!(
            "--new-window and --reuse-window are exclusive\n{USAGE}"
        ));
    }
    if req.add {
        if req.remote.is_some() {
            return Err(format!(
                "--add is only supported for local folders\n{USAGE}"
            ));
        }
        if req.workspace_file.is_some() {
            return Err(format!(
                "--add cannot be combined with a .code-workspace file\n{USAGE}"
            ));
        }
        if req.folders.is_empty() {
            return Err(format!("--add needs at least one folder\n{USAGE}"));
        }
    }
    if req.read_stdin {
        if req.remote.is_some() {
            return Err(format!(
                "reading from stdin (-) is not supported with --remote\n{USAGE}"
            ));
        }
        if req.diff.is_some() {
            return Err(format!("--diff cannot be combined with stdin (-)\n{USAGE}"));
        }
    }
    if req.remote.is_some() {
        // A remote window opens one Linux folder or `.code-workspace`,
        // optionally with `--goto`/`--diff` and `--wait`; positional files
        // still assume Windows paths.
        if !req.files.is_empty() {
            return Err(format!(
                "--remote cannot open positional files; use --goto or --diff\n{USAGE}"
            ));
        }
        if req.workspace_file.is_none()
            && req.folders.is_empty()
            && req.goto.is_none()
            && req.diff.is_none()
        {
            return Err(format!(
                "--remote needs a folder, workspace, goto or diff\n{USAGE}"
            ));
        }
        if let Some(target) = req.workspace_file.as_ref().or_else(|| req.folders.first()) {
            crate::wsl::validate_linux_path(&target.to_string_lossy())?;
        }
        if let Some(spec) = req.goto.as_deref() {
            let Some((path, _, _)) = parse_line_col(spec) else {
                return Err(format!("invalid --goto path: {spec}\n{USAGE}"));
            };
            crate::wsl::validate_linux_path(&path)?;
        }
        if let Some((left, right)) = &req.diff {
            crate::wsl::validate_linux_path(&left.to_string_lossy())?;
            crate::wsl::validate_linux_path(&right.to_string_lossy())?;
        }
    }
    Ok(())
}

/// Protocol activation (`vscode://` from the registry) carries no environment,
/// so the registered command passes the instance data root explicitly. Remove
/// `--data-root <path>` from the arguments before the normal parse; a flag
/// without a value stays behind and is rejected as an unknown option.
fn take_path_option(args: &mut Vec<std::ffi::OsString>, names: &[&str]) -> Option<PathBuf> {
    for index in 0..args.len() {
        let text = args[index].to_string_lossy();
        for name in names {
            if text == *name {
                if index + 1 >= args.len() {
                    return None;
                }
                let value = args.remove(index + 1);
                args.remove(index);
                let path = PathBuf::from(value);
                return Some(resolve_cli_path(&path).unwrap_or(path));
            }
            if let Some(rest) = text
                .strip_prefix(name)
                .and_then(|tail| tail.strip_prefix('='))
            {
                if rest.is_empty() {
                    return None;
                }
                let path = PathBuf::from(rest);
                args.remove(index);
                return Some(resolve_cli_path(&path).unwrap_or(path));
            }
        }
    }
    None
}

pub fn take_data_root(args: &mut Vec<std::ffi::OsString>) -> Option<PathBuf> {
    take_path_option(args, &["--data-root", "--user-data-dir"])
}

/// Removes `--extensions-dir <path>` (or `--extensions-dir=<path>`) before
/// normal argument parsing and resolves relative paths against CWD.
pub fn take_extensions_dir(args: &mut Vec<std::ffi::OsString>) -> Option<PathBuf> {
    take_path_option(args, &["--extensions-dir"])
}

/// Removes `--disable-extensions` before normal argument parsing.
pub fn take_disable_extensions(args: &mut Vec<std::ffi::OsString>) -> bool {
    let before = args.len();
    args.retain(|arg| arg != "--disable-extensions");
    args.len() != before
}

/// Removes every `--disable-extension <id>` (or `--disable-extension=<id>`)
/// before normal argument parsing. A bare flag without a value is left behind
/// so `parse_args` rejects it as an unknown option.
pub fn take_disable_extension_ids(args: &mut Vec<std::ffi::OsString>) -> Vec<String> {
    let mut ids = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let text = args[i].to_string_lossy();
        if text == "--disable-extension" {
            if let Some(value) = operand(args, i + 1) {
                args.remove(i + 1);
                args.remove(i);
                ids.push(value);
                continue;
            }
        } else if let Some(rest) = text.strip_prefix("--disable-extension=") {
            if !rest.is_empty() {
                let value = rest.to_owned();
                args.remove(i);
                ids.push(value);
                continue;
            }
        }
        i += 1;
    }
    ids
}

/// Reads standard input (up to 16 MiB) into a temporary file under
/// `<data_root>/stdin/` so `native-vscode -` can open it in the Workbench.
pub fn materialize_stdin(data_root: &Path, reader: &mut dyn Read) -> io::Result<PathBuf> {
    const MAX_STDIN_BYTES: u64 = 16 * 1024 * 1024;
    let mut bytes = Vec::new();
    reader.take(MAX_STDIN_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_STDIN_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "stdin input exceeds the 16 MiB limit",
        ));
    }
    let dir = data_root.join("stdin");
    fs::create_dir_all(&dir)?;
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = dir.join(format!("stdin-{}-{millis}.txt", std::process::id()));
    fs::write(&path, &bytes)?;
    Ok(path)
}

/// Resolve one CLI path against the invoking process CWD. The file does
/// not have to exist; Windows drive-relative paths (`C:src\main.rs`) resolve
/// against that drive's current directory, the way the shell does.
pub fn resolve_cli_path(path: &Path) -> Result<PathBuf, String> {
    std::path::absolute(path).map_err(|error| format!("cannot resolve {}: {error}", path.display()))
}

/// Resolve every path a request names against the invoking process CWD, so a
/// handoff carries absolute paths instead of the receiver's CWD.
pub fn resolve_request_paths(request: &mut OpenRequest) -> Result<(), String> {
    // Remote paths are Linux paths; resolving them against the Windows CWD
    // would turn /home/me into <drive>:\home\me.
    if request.remote.is_some() {
        return Ok(());
    }
    request.folders = request
        .folders
        .iter()
        .map(|p| resolve_cli_path(p))
        .collect::<Result<Vec<_>, _>>()?;
    request.files = request
        .files
        .iter()
        .map(|p| resolve_cli_path(p))
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(file) = &request.workspace_file {
        request.workspace_file = Some(resolve_cli_path(file)?);
    }
    if let Some((left, right)) = &request.diff {
        request.diff = Some((resolve_cli_path(left)?, resolve_cli_path(right)?));
    }
    if let Some(spec) = request.goto.clone() {
        if let Some((path, line, col)) = parse_line_col(&spec) {
            let absolute = resolve_cli_path(Path::new(&path))?;
            request.goto = Some(match (line, col) {
                (Some(l), Some(c)) => format!("{}:{}:{}", absolute.display(), l, c),
                (Some(l), None) => format!("{}:{}", absolute.display(), l),
                (None, _) => absolute.to_string_lossy().into_owned(),
            });
        }
    }
    Ok(())
}

/// Turn a host path into the `vscode-remote` URI matching workbench_html.rs.
pub fn remote_uri(authority: &str, path: &Path) -> String {
    let raw = path.to_string_lossy().replace(char::from(92), "/");
    let raw = raw.strip_prefix("//?/").unwrap_or(&raw);
    let normalized = if raw.as_bytes().get(1) == Some(&58) {
        format!("/{}{}", raw[..1].to_lowercase(), &raw[1..])
    } else {
        raw.to_owned()
    };
    // Preserve path separators and the leading drive slash; encode the rest so
    // characters such as `#` and `%` cannot break the URI.
    let encoded = normalized
        .split(char::from(47))
        .enumerate()
        .map(|(i, seg)| {
            // The second segment of a drive path is `c:`; keep its colon.
            if i == 1 && seg.len() == 2 && seg.as_bytes()[1] == 58 {
                seg.to_owned()
            } else {
                url_encode(seg)
            }
        })
        .collect::<Vec<_>>()
        .join("/");
    format!("vscode-remote://{authority}{encoded}")
}

/// The `vscode-remote` URI for a Linux path: segments are percent-encoded
/// with `/` preserved, and no Windows drive-letter or backslash
/// normalization is applied. The remote proxy authority is still unknown
/// when a remote payload is built, so callers pass
/// [`REMOTE_PAYLOAD_AUTHORITY`] and the page server substitutes the live
/// proxy authority at serve time.
pub fn linux_remote_uri(authority: &str, path: &str) -> String {
    let encoded = path
        .split(char::from(47))
        .map(url_encode)
        .collect::<Vec<_>>()
        .join("/");
    format!("vscode-remote://{authority}{encoded}")
}

/// Percent-encode a value like JavaScript `encodeURIComponent`.
pub fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        let unreserved = (0x41..=0x5A).contains(&byte)
            || (0x61..=0x7A).contains(&byte)
            || (0x30..=0x39).contains(&byte)
            || byte == 0x2D
            || byte == 0x5F
            || byte == 0x2E
            || byte == 0x7E;
        if unreserved {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Parse `file:line[:col]` the way upstream `parseLineAndColumnAware` does.
pub fn parse_line_col(spec: &str) -> Option<(String, Option<u32>, Option<u32>)> {
    let trimmed = spec.trim_end_matches(char::from(58));
    if trimmed.is_empty() {
        return None;
    }
    // A bare relative path has no line suffix and no drive colon.
    let Some(i) = trimmed.rfind(char::from(58)) else {
        return Some((trimmed.to_owned(), None, None));
    };
    let (head, tail) = (&trimmed[..i], &trimmed[i + 1..]);
    if let Ok(line) = tail.parse::<u32>() {
        if let Some(j) = head.rfind(char::from(58)) {
            if let Ok(line2) = head[j + 1..].parse::<u32>() {
                return Some((head[..j].to_owned(), Some(line2), Some(line)));
            }
        }
        Some((head.to_owned(), Some(line), None))
    } else {
        Some((trimmed.to_owned(), None, None))
    }
}

/// Formats `decoded:line[:col]` and verifies `parse_line_col` round-trips at
/// the same boundary (rejecting encoded `:<digits>` filenames).
fn format_validated_goto(
    decoded: &str,
    line: Option<u32>,
    col: Option<u32>,
) -> Option<Option<String>> {
    let Some(line) = line else {
        return Some(None);
    };
    let formatted = match col {
        Some(col) => format!("{decoded}:{line}:{col}"),
        None => format!("{decoded}:{line}"),
    };
    if parse_line_col(&formatted) != Some((decoded.to_owned(), Some(line), col)) {
        return None;
    }
    Some(Some(formatted))
}

/// Percent-decode a URI path component. `+` stays literal, as in a path.
fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = input.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Parse an OS `vscode://` link into a file path and an optional
/// `file:line[:col]` goto spec. Accepts `vscode://file/<path>`,
/// `vscode://file:<path>` and bare `vscode://<path>`; anything else
/// (empty path, control/space bytes, overlong input) is rejected, so a
/// hostile link can never smuggle a command or a flag into the parser.
pub fn vscode_url_request(spec: &str) -> Option<(PathBuf, Option<String>)> {
    if spec.len() > 2048 || spec.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    let rest = strip_protocol_scheme(spec)?;
    let lower = rest.to_ascii_lowercase();
    let raw = if lower.starts_with("file://") {
        &rest[7..]
    } else if lower.starts_with("file:/") || lower.starts_with("file:") {
        &rest[5..]
    } else if lower.starts_with("file/") {
        &rest[4..]
    } else {
        rest
    };
    let (raw_path, line, col) = parse_line_col(raw)?;
    let mut decoded = percent_decode(&raw_path)?;
    // A bare separator is a hostless link, not a file.
    if decoded.is_empty() || decoded.trim_matches(|c| c == '/' || c == '\\').is_empty() {
        return None;
    }
    // `/D:/x` is a rooted drive path, not a drive-relative one.
    let bytes = decoded.as_bytes();
    if bytes.len() > 2 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        decoded.remove(0);
    }
    if decoded.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let goto = format_validated_goto(&decoded, line, col)?;
    Some((PathBuf::from(decoded), goto))
}

/// Parsed `vscode://vscode-remote/<authority>/<path>[:line[:col]]` link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VscodeRemoteRequest {
    pub remote: RemoteTarget,
    pub path: PathBuf,
    pub goto: Option<String>,
}

/// Parse an OS `vscode://vscode-remote/<authority>/<path>[:line[:col]]` link
/// for `wsl+<distro>` or `ssh-remote+<host>`. Query strings and fragments
/// (such as `?windowId=_blank`) are ignored; percent-encoded authorities (such
/// as `ssh-remote%2Bhost`) and paths are decoded and validated through the
/// same distro/host and Linux path rules as `--remote`.
fn parse_remote_authority_and_path(body: &str, allow_root: bool) -> Option<VscodeRemoteRequest> {
    let without_query = body.split(['?', '#']).next()?;
    let slash = without_query.find('/')?;
    let raw_authority = &without_query[..slash];
    let raw_path_with_loc = &without_query[slash..];
    let min_len = if allow_root { 1 } else { 2 };
    if raw_authority.is_empty() || raw_path_with_loc.len() < min_len {
        return None;
    }
    let authority = percent_decode(raw_authority)?;
    let remote = RemoteTarget::parse(&authority).ok()?;
    let (raw_path, line, col) = parse_line_col(raw_path_with_loc)?;
    let decoded = percent_decode(&raw_path)?;
    crate::wsl::validate_linux_path(&decoded).ok()?;
    let goto = format_validated_goto(&decoded, line, col)?;
    Some(VscodeRemoteRequest {
        remote,
        path: PathBuf::from(decoded),
        goto,
    })
}

pub fn vscode_remote_url_request(spec: &str) -> Option<VscodeRemoteRequest> {
    if spec.len() > 2048 || spec.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    let rest = strip_protocol_scheme(spec)?;
    if !rest
        .get(..14)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("vscode-remote/"))
    {
        return None;
    }
    parse_remote_authority_and_path(rest.get(14..)?, false)
}

/// Parse a `vscode-remote://<authority>/<path>[:line[:col]]` URI for
/// `--folder-uri` / `--file-uri`.
pub fn parse_vscode_remote_uri(spec: &str, allow_root: bool) -> Option<VscodeRemoteRequest> {
    if spec.len() > 2048 || spec.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    if !spec
        .get(..16)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("vscode-remote://"))
    {
        return None;
    }
    parse_remote_authority_and_path(spec.get(16..)?, allow_root)
}

/// Parse a `file:///<path>[:line[:col]]` URI for `--folder-uri` / `--file-uri`.
pub fn parse_file_uri(spec: &str, allow_line_col: bool) -> Option<(PathBuf, Option<String>)> {
    if spec.len() > 2048 || spec.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    if !spec
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
    {
        return None;
    }
    let rest = spec.get(7..)?.split(['?', '#']).next()?;
    let (raw_path, line, col) = if allow_line_col {
        parse_line_col(rest)?
    } else {
        (rest.to_owned(), None, None)
    };
    let mut decoded = percent_decode(&raw_path)?;
    if decoded.is_empty() || decoded.trim_matches(|c| c == '/' || c == '\\').is_empty() {
        return None;
    }
    let bytes = decoded.as_bytes();
    if bytes.len() > 2 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        decoded.remove(0);
    } else if !decoded.starts_with('/') {
        // UNC path: `file://server/share/dir` -> `//server/share/dir`.
        decoded = format!("//{decoded}");
    }
    if decoded.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let goto = format_validated_goto(&decoded, line, col)?;
    Some((PathBuf::from(decoded), goto))
}

/// Build the official Web `?payload=` JSON for an open request: a list of
/// name/value pairs the Workbench bootstrap reads (`openFile`,
/// `gotoLineMode`, the diff pair and `profile`).
pub fn launch_payload(authority: &str, request: &OpenRequest) -> Option<String> {
    let mut items: Vec<serde_json::Value> = Vec::new();
    // A remote payload is built before the proxy port exists: its URIs carry
    // the placeholder authority the page server substitutes later.
    let uri = |path: &Path| {
        if request.remote.is_some() {
            linux_remote_uri(REMOTE_PAYLOAD_AUTHORITY, &path.to_string_lossy())
        } else {
            remote_uri(authority, path)
        }
    };
    if let Some((left, right)) = &request.diff {
        // The Workbench shows `diffFileSecondary` as the original side and
        // `diffFilePrimary` as the modified one.
        items.push(serde_json::json!(["diffFileSecondary", uri(left)]));
        items.push(serde_json::json!(["diffFilePrimary", uri(right)]));
    } else if let Some(spec) = &request.goto {
        let (path, line, col) = parse_line_col(spec)?;
        let uri = uri(Path::new(&path));
        let with_pos = match line {
            Some(line) => format!(
                "{uri}:{line}{}",
                col.map(|c| format!(":{c}")).unwrap_or_default()
            ),
            None => uri,
        };
        items.push(serde_json::json!(["openFile", with_pos]));
        items.push(serde_json::json!(["gotoLineMode", "true"]));
    } else {
        for path in &request.files {
            items.push(serde_json::json!(["openFile", uri(path)]));
        }
    }
    if let Some(profile) = &request.profile {
        items.push(serde_json::json!(["profile", profile]));
    }
    if items.is_empty() {
        return None;
    }
    serde_json::to_string(&items).ok()
}

/// Append the encoded official payload query to the Workbench base URL.
pub fn with_payload(base: &str, payload: Option<&str>) -> String {
    match payload {
        Some(p) => {
            let base = base.trim_end_matches(char::from(63));
            format!("{base}{}payload={}", query_separator(base), url_encode(p))
        }
        None => base.to_owned(),
    }
}

/// `?` unless the URL already has a query, decided after any trailing `?` is
/// trimmed so a bare question mark does not swallow the first parameter.
fn query_separator(base: &str) -> char {
    if base.contains(char::from(63)) {
        char::from(38)
    } else {
        char::from(63)
    }
}

/// A Workbench URL that opens a `.code-workspace` file, which in turn names
/// every folder of the multi-root workspace.
pub fn workspace_url(base: &str, authority: &str, file: &Path) -> String {
    let uri = remote_uri(authority, file);
    let base = base.trim_end_matches(char::from(63));
    format!(
        "{base}{}workspace={}",
        query_separator(base),
        url_encode(&uri)
    )
}

/// A Workbench URL that opens one folder of this host.
pub fn folder_url(base: &str, authority: &str, folder: &Path) -> String {
    let uri = remote_uri(authority, folder);
    let base = base.trim_end_matches(char::from(63));
    format!("{base}{}folder={}", query_separator(base), url_encode(&uri))
}

/// The path form the Workbench uses for a remote document (`/d:/work/a.rs`),
/// lowercased so the page-side wait relay can compare it with `doc.uri.path`.
pub fn wait_path_key(path: &Path) -> String {
    let raw = path.to_string_lossy().replace(char::from(92), "/");
    let raw = raw.strip_prefix("//?/").unwrap_or(&raw);
    let key = if raw.as_bytes().get(1) == Some(&58) {
        format!("/{}{}", raw[..1].to_lowercase(), &raw[1..])
    } else if raw.starts_with(char::from(47)) {
        raw.to_owned()
    } else {
        format!("/{raw}")
    };
    key.to_lowercase()
}

/// The documents whose close ends a wait: exactly the ones the payload
/// actually opens. The Workbench reads a single `openFile` entry, so only the
/// last plain file opens; a diff opens both sides and a goto opens its file.
pub fn wait_paths(request: &OpenRequest) -> Vec<PathBuf> {
    if let Some((left, right)) = &request.diff {
        return vec![left.clone(), right.clone()];
    }
    if let Some(spec) = &request.goto {
        return parse_line_col(spec)
            .map(|(path, _, _)| vec![PathBuf::from(path)])
            .unwrap_or_default();
    }
    request.files.last().cloned().into_iter().collect()
}

/// Attach the wait marker and the documents whose close ends it.
pub fn with_wait(mut url: String, request: &OpenRequest, id: &str) -> String {
    let mut query = vec![format!("nativeWait={}", url_encode(id))];
    for path in wait_paths(request) {
        query.push(format!(
            "nativeWaitPath={}",
            url_encode(&wait_path_key(&path))
        ));
    }
    url.push(if url.contains(char::from(63)) {
        char::from(38)
    } else {
        char::from(63)
    });
    url.push_str(&query.join("&"));
    url
}

pub fn rendezvous_path(data_root: &Path) -> PathBuf {
    data_root.join("rendezvous.json")
}

/// First instance publishes its control port, token and Workbench URL under the data root.
///
/// The file is written through a staging name and a rename, so a concurrent
/// reader never sees half an endpoint.
pub fn write_rendezvous(data_root: &Path, port: u16, token: &str, url: &str) -> io::Result<()> {
    fs::create_dir_all(data_root)?;
    let value =
        serde_json::json!({"port": port, "token": token, "pid": std::process::id(), "url": url});
    crate::data_root::write_atomic(
        &rendezvous_path(data_root),
        &serde_json::to_string(&value).unwrap_or_default(),
    )
}

/// Owns the published endpoint and removes it when this instance exits.
pub struct Rendezvous {
    path: PathBuf,
    token: String,
}

impl Rendezvous {
    pub fn publish(data_root: &Path, port: u16, token: &str, url: &str) -> io::Result<Self> {
        write_rendezvous(data_root, port, token, url)?;
        Ok(Self {
            path: rendezvous_path(data_root),
            token: token.to_owned(),
        })
    }
}

impl Drop for Rendezvous {
    fn drop(&mut self) {
        // Another instance may have published since; only remove our own.
        let ours = fs::read_to_string(&self.path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|value| value["token"].as_str().map(|token| token == self.token))
            .unwrap_or(false);
        if ours {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub fn read_rendezvous(data_root: &Path) -> Option<(u16, String, String)> {
    let value: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(rendezvous_path(data_root)).ok()?).ok()?;
    Some((
        value["port"].as_u64()? as u16,
        value["token"].as_str()?.to_owned(),
        value["url"].as_str()?.to_owned(),
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffMode {
    New,
    Reuse,
}

/// The running instance's answer to one handoff request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffOutcome {
    Accepted,
    Rejected,
    Unavailable,
}

/// How the receiver answers a control frame. `Wait` keeps the connection open
/// until the editor is closed, for `--wait`: the receiver gets a success flag
/// and an acknowledgement channel so the host can confirm the answer was sent
/// before it exits.
pub enum ControlReply {
    Reject,
    Accept,
    Wait(std::sync::mpsc::Receiver<(bool, std::sync::mpsc::Sender<()>)>),
}

/// Hand a serialized `OpenRequest` to the running instance. With `wait`, the
/// call returns only after the receiver reports the editor closed (or exits).
pub fn try_handoff(
    data_root: &Path,
    request_json: &str,
    mode: HandoffMode,
    wait: bool,
) -> HandoffOutcome {
    let Some((port, token, _)) = read_rendezvous(data_root) else {
        return HandoffOutcome::Unavailable;
    };
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return HandoffOutcome::Unavailable;
    };
    let flag = if mode == HandoffMode::New {
        "new"
    } else {
        "reuse"
    };
    if stream
        .write_all(format!("{token} {flag} {request_json}\n").as_bytes())
        .is_err()
    {
        return HandoffOutcome::Unavailable;
    }
    let outcome = read_ack(&mut stream);
    if !wait || outcome != HandoffOutcome::Accepted {
        return outcome;
    }
    match wait_for_done(&mut stream) {
        Some(true) => HandoffOutcome::Accepted,
        Some(false) => HandoffOutcome::Rejected,
        None => HandoffOutcome::Unavailable,
    }
}

/// Block until the receiver reports the editor closed. EOF without an answer
/// means the host exited or the open failed, so it must not count as success.
fn wait_for_done(stream: &mut TcpStream) -> Option<bool> {
    let _ = stream.set_read_timeout(None);
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => return Some(false),
            Ok(_) if byte[0] == b'\n' => {
                return if line.starts_with(b"done") {
                    Some(true)
                } else if line.starts_with(b"no") {
                    Some(false)
                } else {
                    None
                };
            }
            Ok(_) => {
                line.push(byte[0]);
                if line.len() > 16 {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
}

/// Read either two-byte answer within a single total deadline.
fn read_ack(stream: &mut TcpStream) -> HandoffOutcome {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut ack = [0u8; 2];
    let mut read = 0;
    while read < ack.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return HandoffOutcome::Unavailable;
        }
        if stream.set_read_timeout(Some(remaining)).is_err() {
            return HandoffOutcome::Unavailable;
        }
        match stream.read(&mut ack[read..]) {
            Ok(0) => return HandoffOutcome::Unavailable,
            Ok(n) => read += n,
            Err(_) => return HandoffOutcome::Unavailable,
        }
    }
    if &ack == b"ok" {
        HandoffOutcome::Accepted
    } else if &ack == b"no" {
        HandoffOutcome::Rejected
    } else {
        HandoffOutcome::Unavailable
    }
}

/// Parse a control frame `token mode url` and return `(mode, url)` when the token matches.
pub fn parse_control_frame(frame: &str, token: &str) -> Option<(HandoffMode, String)> {
    let mut parts = frame.trim().splitn(3, char::from(32));
    if parts.next()? != token {
        return None;
    }
    let mode = match parts.next()? {
        "new" => HandoffMode::New,
        "reuse" => HandoffMode::Reuse,
        _ => return None,
    };
    Some((mode, parts.next()?.to_owned()))
}

/// Listen for handoff requests on the fixed control port and dispatch them.
/// A stale/failed bind simply disables handoff without affecting this instance.
/// Bind the control listener up front so the endpoint can be published only
/// after binding actually succeeded.
pub fn bind_control() -> io::Result<TcpListener> {
    // Port 0 keeps instances with different data roots independent.
    TcpListener::bind(("127.0.0.1", 0))
}

/// The callback reports whether the running instance accepted the request.
/// Both answers are written explicitly: a live instance that says no must not
/// look unavailable to the launcher, or it would fall back to a doomed second
/// startup against the same profile.
pub fn serve_control<F: FnMut(HandoffMode, String) -> ControlReply>(
    listener: TcpListener,
    token: &str,
    mut on_request: F,
) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else {
            continue;
        };
        let accepted =
            read_control_frame(&mut stream).and_then(|line| parse_control_frame(&line, token));
        let Some((mode, url)) = accepted else {
            continue;
        };
        match on_request(mode, url) {
            ControlReply::Reject => {
                let _ = stream.write_all(b"no");
            }
            ControlReply::Accept => {
                let _ = stream.write_all(b"ok");
            }
            ControlReply::Wait(done) => {
                let _ = stream.write_all(b"ok");
                let _ = stream.flush();
                // Keep accepting other handoffs while this one waits. The
                // host acknowledges the answer so it can wait for this write
                // before exiting; a dropped sender means the open failed.
                std::thread::spawn(move || match done.recv() {
                    Ok((success, ack)) => {
                        let answer: &[u8] = if success { b"done\n" } else { b"no\n" };
                        let _ = stream.write_all(answer);
                        let _ = ack.send(());
                    }
                    Err(_) => {
                        let _ = stream.write_all(b"no\n");
                    }
                });
            }
        }
    }
}

/// Read one newline-terminated control frame within a single total deadline.
/// A frame without a terminator, an oversized frame or a stalled peer is
/// rejected, so one client cannot pin the accept loop.
fn read_control_frame(stream: &mut TcpStream) -> Option<String> {
    let deadline = Instant::now() + CONTROL_FRAME_TIMEOUT;
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        if stream.set_read_timeout(Some(remaining)).is_err() {
            return None;
        }
        let read = match stream.read(&mut chunk) {
            // EOF without a terminator is not a frame.
            Ok(0) => return None,
            Ok(n) => n,
            Err(_) => return None,
        };
        buf.extend_from_slice(&chunk[..read]);
        if let Some(end) = buf.iter().position(|&byte| byte == b'\n') {
            buf.truncate(end);
            return String::from_utf8(buf).ok();
        }
        if buf.len() > CONTROL_FRAME_LIMIT {
            return None;
        }
    }
}

/// Encode/decode an `OpenRequest` for the control channel without a `serde` derive.
pub fn encode_request(req: &OpenRequest) -> String {
    serde_json::json!({
        "folders": req.folders.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
        "workspace_file": req.workspace_file.as_ref().map(|p| p.to_string_lossy()),
        "files": req.files.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
        "goto": req.goto,
        "diff": req.diff.as_ref().map(|(left, right)| vec![
            left.to_string_lossy(),
            right.to_string_lossy(),
        ]),
        "profile": req.profile,
        "remote": req.remote.as_ref().map(RemoteTarget::spec),
        "add": req.add,
        "wait": req.wait,
        "new_window": req.new_window,
        "reuse_window": req.reuse_window,
        "action": req.action,
    })
    .to_string()
}

pub fn decode_request(text: &str) -> Option<OpenRequest> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let strings = |key: &str| -> Vec<PathBuf> {
        v[key]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str())
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default()
    };
    Some(OpenRequest {
        folders: strings("folders"),
        workspace_file: v["workspace_file"].as_str().map(PathBuf::from),
        files: strings("files"),
        goto: v["goto"].as_str().map(|s| s.to_owned()),
        diff: v["diff"].as_array().and_then(|pair| {
            Some((
                PathBuf::from(pair.first()?.as_str()?),
                PathBuf::from(pair.get(1)?.as_str()?),
            ))
        }),
        profile: v["profile"].as_str().map(|s| s.to_owned()),
        remote: match v["remote"].as_str() {
            Some(spec) => Some(RemoteTarget::parse(spec).ok()?),
            None => None,
        },
        add: v["add"].as_bool().unwrap_or(false),
        read_stdin: false,
        wait: v["wait"].as_bool().unwrap_or(false),
        new_window: v["new_window"].as_bool().unwrap_or(false),
        reuse_window: v["reuse_window"].as_bool().unwrap_or(false),
        action: v["action"].as_str().map(|s| s.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_uri_rules() {
        assert_eq!(
            remote_uri("localhost:51789", Path::new("C:/Work/x")),
            "vscode-remote://localhost:51789/c:/Work/x"
        );
        assert_eq!(
            remote_uri("localhost:51789", Path::new("//?/D:/a")),
            "vscode-remote://localhost:51789/d:/a"
        );
    }
    #[test]
    fn line_col_parsing() {
        assert_eq!(
            parse_line_col("C:/a/b.rs:42"),
            Some(("C:/a/b.rs".into(), Some(42), None))
        );
        assert_eq!(
            parse_line_col("C:/a/b.rs:42:7"),
            Some(("C:/a/b.rs".into(), Some(42), Some(7)))
        );
        assert_eq!(
            parse_line_col("C:/a/b.rs"),
            Some(("C:/a/b.rs".into(), None, None))
        );
        assert_eq!(
            parse_line_col("C:/a/b.rs:42:"),
            Some(("C:/a/b.rs".into(), Some(42), None))
        );
        // A relative path has no line suffix and no drive colon.
        assert_eq!(
            parse_line_col("foo.txt"),
            Some(("foo.txt".into(), None, None))
        );
        assert_eq!(parse_line_col(""), None);
    }
    #[test]
    fn goto_payload_shape() {
        let request = OpenRequest {
            goto: Some("C:/a/b.rs:42:7".into()),
            ..empty_request()
        };
        let p = launch_payload("localhost:51789", &request).unwrap();
        let v: serde_json::Value = serde_json::from_str(&p).unwrap();
        assert_eq!(v[0][0], "openFile");
        assert_eq!(v[0][1], "vscode-remote://localhost:51789/c:/a/b.rs:42:7");
        assert_eq!(v[1][0], "gotoLineMode");
    }
    #[test]
    fn percent_encoding_matches_encode_uri_component() {
        assert_eq!(url_encode("a b+c/d"), "a%20b%2Bc%2Fd");
    }
    #[test]
    fn window_flags_accept_the_short_aliases() {
        let parse = |args: &[&str]| {
            parse_args(
                &args
                    .iter()
                    .map(std::ffi::OsString::from)
                    .collect::<Vec<_>>(),
            )
        };
        match parse(&["-n"]) {
            Ok(LaunchArgs::Open(req)) => assert!(req.new_window && !req.reuse_window),
            _ => panic!("expected -n to open a new window"),
        }
        match parse(&["-r"]) {
            Ok(LaunchArgs::Open(req)) => assert!(req.reuse_window && !req.new_window),
            _ => panic!("expected -r to reuse the window"),
        }
        assert!(parse(&["-n", "-r"]).is_err());
        assert!(parse(&["-n", "--reuse-window"]).is_err());
        assert!(USAGE.contains("-n") && USAGE.contains("-r"));
        assert!(USAGE.contains("-v") && USAGE.contains("--version"));
        assert_eq!(
            parse_args(&[std::ffi::OsString::from("-v")]),
            Ok(LaunchArgs::Version)
        );
        assert_eq!(
            parse_args(&[std::ffi::OsString::from("--version")]),
            Ok(LaunchArgs::Version)
        );
        assert!(USAGE.contains("--status"));
        assert_eq!(
            parse_args(&[std::ffi::OsString::from("--status")]),
            Ok(LaunchArgs::Status)
        );
        assert!(USAGE.contains("--list-extensions"));
        assert!(USAGE.contains("--install-extension"));
        assert!(USAGE.contains("--uninstall-extension"));
        assert_eq!(
            parse_args(&[
                std::ffi::OsString::from("--list-extensions"),
                std::ffi::OsString::from("--show-versions"),
            ]),
            Ok(LaunchArgs::Extension(ExtensionAction::List {
                show_versions: true,
            }))
        );
        assert_eq!(
            parse_args(&[
                std::ffi::OsString::from("--install-extension"),
                std::ffi::OsString::from("esbenp.prettier-vscode@12.3.0"),
                std::ffi::OsString::from("--pre-release"),
            ]),
            Ok(LaunchArgs::Extension(ExtensionAction::Install {
                target: "esbenp.prettier-vscode@12.3.0".into(),
                pre_release: true,
            }))
        );
        assert_eq!(
            parse_args(&[
                std::ffi::OsString::from("--uninstall-extension"),
                std::ffi::OsString::from("esbenp.prettier-vscode"),
            ]),
            Ok(LaunchArgs::Extension(ExtensionAction::Uninstall {
                id: "esbenp.prettier-vscode".into(),
            }))
        );
        assert!(parse_args(&[std::ffi::OsString::from("--show-versions")]).is_err());
        assert!(parse_args(&[std::ffi::OsString::from("--pre-release")]).is_err());
        assert!(parse_args(&[std::ffi::OsString::from("--install-extension")]).is_err());
        assert!(parse_args(&[
            std::ffi::OsString::from("--install-extension"),
            std::ffi::OsString::from("sample.vsix"),
            std::ffi::OsString::from("--pre-release"),
        ])
        .is_err());
        assert!(parse_args(&[
            std::ffi::OsString::from("--list-extensions"),
            std::ffi::OsString::from("--new-window"),
        ])
        .is_err());
    }
    #[test]
    fn takes_the_data_root_out_of_the_arguments() {
        let mut args = vec![
            std::ffi::OsString::from("--data-root"),
            std::ffi::OsString::from(r"D:\portable data"),
            std::ffi::OsString::from("--new-window"),
        ];
        assert_eq!(
            take_data_root(&mut args),
            Some(PathBuf::from(r"D:\portable data"))
        );
        assert_eq!(args, vec![std::ffi::OsString::from("--new-window")]);
        // A flag without a value is left for the normal parser to reject.
        let mut missing = vec![std::ffi::OsString::from("--data-root")];
        assert_eq!(take_data_root(&mut missing), None);
        assert_eq!(missing, vec![std::ffi::OsString::from("--data-root")]);
    }
    #[test]
    fn goto_rejects_a_flag_as_its_operand() {
        let args = [
            std::ffi::OsString::from("--goto"),
            std::ffi::OsString::from("--new-window"),
        ];
        assert!(parse_args(&args).is_err());
        // A real operand is still accepted.
        let args = [
            std::ffi::OsString::from("--goto"),
            std::ffi::OsString::from("C:/work/a.rs:42"),
        ];
        match parse_args(&args) {
            Ok(LaunchArgs::Open(req)) => {
                assert_eq!(req.goto.as_deref(), Some("C:/work/a.rs:42"));
            }
            _ => panic!("expected an open request"),
        }
    }
    #[test]
    fn vscode_url_opens_file_at_position() {
        let args = [std::ffi::OsString::from("vscode://file/D:/x/test.js:2")];
        match parse_args(&args) {
            Ok(LaunchArgs::Open(req)) => {
                assert_eq!(req.files, vec![PathBuf::from("D:/x/test.js")]);
                assert_eq!(req.goto.as_deref(), Some("D:/x/test.js:2"));
            }
            _ => panic!("expected an open request"),
        }
        // Column, uppercase scheme, percent-decoding and bare-path forms.
        let (path, goto) = vscode_url_request("VSCODE://FILE/D:/my%20file.js:3:5").unwrap();
        assert_eq!(path, PathBuf::from("D:/my file.js"));
        assert_eq!(goto.as_deref(), Some("D:/my file.js:3:5"));
        let (path, goto) = vscode_url_request("vscode://D:/x/test.js").unwrap();
        assert_eq!(path, PathBuf::from("D:/x/test.js"));
        assert_eq!(goto, None);
        // Empty, hostless, spaced and overlong links never become requests.
        for bad in ["vscode://", "vscode://file/", "vscode://file/D:/a b.js"] {
            assert!(vscode_url_request(bad).is_none(), "{bad}");
        }
        assert!(vscode_url_request(&format!("vscode://file/D:/{}", "a".repeat(2100))).is_none());
    }

    fn parse_open(args: &[&str]) -> Result<OpenRequest, String> {
        let raw: Vec<std::ffi::OsString> = args.iter().map(std::ffi::OsString::from).collect();
        match parse_args(&raw)? {
            LaunchArgs::Open(req) => Ok(*req),
            LaunchArgs::Help => Err("unexpected help".into()),
            LaunchArgs::Version => Err("unexpected version".into()),
            LaunchArgs::Status => Err("unexpected status".into()),
            LaunchArgs::Extension(_) => Err("unexpected extension action".into()),
            LaunchArgs::Profile(_) => Err("unexpected profile action".into()),
            LaunchArgs::Doctor { .. } => Err("unexpected doctor action".into()),
        }
    }

    #[test]
    fn parses_vscode_remote_urls_for_wsl_and_ssh() {
        let wsl = parse_open(&["vscode://vscode-remote/wsl+Ubuntu/home/me/app"]).unwrap();
        assert_eq!(
            wsl.remote,
            Some(RemoteTarget::Wsl {
                distro: "Ubuntu".into(),
            })
        );
        assert_eq!(wsl.folders, vec![PathBuf::from("/home/me/app")]);
        assert!(wsl.files.is_empty());
        assert!(wsl.goto.is_none());

        let encoded_url = "VSCODE://VSCODE-REMOTE/wsl%2BUbuntu/home/me/my%20app?windowId=_blank";
        let encoded = parse_open(&[encoded_url]).unwrap();
        assert_eq!(
            encoded.remote,
            Some(RemoteTarget::Wsl {
                distro: "Ubuntu".into(),
            })
        );
        assert_eq!(encoded.folders, vec![PathBuf::from("/home/me/my app")]);

        let ws_url = "vscode://vscode-remote/ssh-remote+prod/srv/app/app.code-workspace";
        let ws = parse_open(&[ws_url]).unwrap();
        assert_eq!(
            ws.remote,
            Some(RemoteTarget::Ssh {
                host: "prod".into(),
            })
        );
        assert_eq!(
            ws.workspace_file,
            Some(PathBuf::from("/srv/app/app.code-workspace"))
        );
        assert!(ws.folders.is_empty());

        let goto_url = "vscode://vscode-remote/ssh-remote%2Bprod/srv/app/src/main.rs:42:7";
        let goto = parse_open(&[goto_url]).unwrap();
        assert_eq!(
            goto.remote,
            Some(RemoteTarget::Ssh {
                host: "prod".into(),
            })
        );
        assert_eq!(goto.goto.as_deref(), Some("/srv/app/src/main.rs:42:7"));
        assert!(goto.files.is_empty());
        assert!(goto.folders.is_empty());
        let payload = launch_payload("ignored", &goto).unwrap();
        assert!(payload.contains("vscode-remote://__native_remote__/srv/app/src/main.rs:42:7"));
        assert!(payload.contains("gotoLineMode"));

        let ordered = parse_open(&[
            "/srv/project",
            "vscode://vscode-remote/wsl+Ubuntu/srv/project/a.rs:3",
        ])
        .unwrap();
        assert_eq!(
            ordered.remote,
            Some(RemoteTarget::Wsl {
                distro: "Ubuntu".into(),
            })
        );
        assert_eq!(ordered.folders, vec![PathBuf::from("/srv/project")]);
        assert_eq!(ordered.goto.as_deref(), Some("/srv/project/a.rs:3"));
        assert!(ordered.files.is_empty());
    }

    #[test]
    fn rejects_invalid_or_conflicting_vscode_remote_urls() {
        for bad in [
            "vscode://vscode-remote/",
            "vscode://vscode-remote/wsl+Ubuntu",
            "vscode://vscode-remote/wsl+Ubuntu/",
            "vscode://vscode-remote/dev-container+abc/workspace",
            "vscode://vscode-remote/wsl+bad$distro/home/me",
            "vscode://vscode-remote/ssh-remote+-oProxyCommand/home/me",
            "vscode://vscode-remote/wsl+Ubuntu/home/me/a b.rs",
            "vscode://vscode-remote/wsl+Ubuntu/srv/x%3A5:10",
        ] {
            assert!(vscode_remote_url_request(bad).is_none(), "{bad}");
            assert!(parse_open(&[bad]).is_err(), "{bad}");
        }
        let dup_remote = [
            "--remote",
            "wsl+Ubuntu",
            "vscode://vscode-remote/wsl+Ubuntu/home/me/app",
        ];
        assert!(parse_open(&dup_remote).is_err());
        let dup_goto = [
            "--goto",
            "/home/me/a.rs:1",
            "vscode://vscode-remote/wsl+Ubuntu/home/me/b.rs:2",
        ];
        assert!(parse_open(&dup_goto).is_err());
    }
    #[test]
    fn remote_uri_encodes_reserved_filename_characters() {
        assert_eq!(
            remote_uri("localhost:51789", Path::new("C:/Work/a#b%.rs")),
            "vscode-remote://localhost:51789/c:/Work/a%23b%25.rs"
        );
    }
    #[test]
    fn remote_requests_classify_linux_folders() {
        let parse = |args: &[&str]| {
            parse_args(
                &args
                    .iter()
                    .map(std::ffi::OsString::from)
                    .collect::<Vec<_>>(),
            )
        };
        match parse(&["--remote", "wsl+Ubuntu", "/home/me/app"]) {
            Ok(LaunchArgs::Open(req)) => {
                assert_eq!(
                    req.remote,
                    Some(RemoteTarget::Wsl {
                        distro: "Ubuntu".into()
                    })
                );
                assert_eq!(req.folders, vec![PathBuf::from("/home/me/app")]);
            }
            other => panic!("unexpected: {other:?}"),
        }
        // --remote may follow the path: positionals are classified after the
        // whole line is read.
        match parse(&["/home/me/app", "--remote", "wsl+Ubuntu"]) {
            Ok(LaunchArgs::Open(req)) => {
                assert_eq!(req.folders, vec![PathBuf::from("/home/me/app")]);
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert!(parse(&["--remote", "ssh+box", "/home/me"]).is_err());
        assert!(parse(&["--remote", "wsl+Ub", "/home/me", "/home/other"]).is_err());
        assert!(parse(&["--remote", "wsl+Ub", "/home/me", "-g", "a.txt:1"]).is_err());
        assert!(parse(&["--remote", "wsl+Ub", "relative/path"]).is_err());
        match parse(&["--remote", "wsl+Ub", "/home/me", "-w"]) {
            Ok(LaunchArgs::Open(req)) => {
                assert!(req.wait);
                assert_eq!(req.folders, vec![PathBuf::from("/home/me")]);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
    #[test]
    fn remote_requests_accept_code_workspace_files() {
        let parse = |args: &[&str]| {
            parse_args(
                &args
                    .iter()
                    .map(std::ffi::OsString::from)
                    .collect::<Vec<_>>(),
            )
        };
        // The extension decides: Windows cannot classify a Linux path, so a
        // `.code-workspace` positional becomes the workspace file, not a folder.
        match parse(&["--remote", "wsl+Ubuntu", "/home/me/app.code-workspace"]) {
            Ok(LaunchArgs::Open(req)) => {
                assert_eq!(req.folders, Vec::<PathBuf>::new());
                assert_eq!(
                    req.workspace_file,
                    Some(PathBuf::from("/home/me/app.code-workspace"))
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
        match parse(&["--remote", "ssh-remote+dev", "/home/me/app.code-workspace"]) {
            Ok(LaunchArgs::Open(req)) => {
                assert_eq!(
                    req.workspace_file,
                    Some(PathBuf::from("/home/me/app.code-workspace"))
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
        // Folder and workspace stay mutually exclusive under --remote.
        assert!(parse(&[
            "--remote",
            "wsl+Ub",
            "/home/me",
            "/home/me/w.code-workspace"
        ])
        .is_err());
        // A relative Linux workspace path is rejected like any remote path.
        assert!(parse(&["--remote", "wsl+Ub", "w.code-workspace"]).is_err());
        // A goto position combines with a remote workspace.
        match parse(&[
            "--remote",
            "wsl+Ub",
            "/home/me/w.code-workspace",
            "-g",
            "/home/me/a.rs:1",
        ]) {
            Ok(LaunchArgs::Open(req)) => {
                assert_eq!(
                    req.workspace_file,
                    Some(PathBuf::from("/home/me/w.code-workspace"))
                );
                assert_eq!(req.goto.as_deref(), Some("/home/me/a.rs:1"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        // No target at all: neither a folder nor a workspace.
        assert!(parse(&["--remote", "wsl+Ub"]).is_err());
    }
    #[test]
    fn remote_goto_and_diff_payloads_use_the_placeholder_authority() {
        let parse = |args: &[&str]| {
            parse_args(
                &args
                    .iter()
                    .map(std::ffi::OsString::from)
                    .collect::<Vec<_>>(),
            )
        };
        // A bare --goto is a valid remote request: the proxy port does not
        // exist yet, so the payload URI carries the placeholder authority.
        let req = match parse(&["--remote", "ssh-remote+dev", "-g", "/home/me/a.rs:42:5"]) {
            Ok(LaunchArgs::Open(req)) => req,
            other => panic!("unexpected: {other:?}"),
        };
        assert!(req.folders.is_empty() && req.workspace_file.is_none());
        let payload = launch_payload("localhost:51789", &req).unwrap();
        assert!(payload.contains("vscode-remote://__native_remote__/home/me/a.rs:42:5"));
        assert!(payload.contains("\"openFile\""));
        assert!(payload.contains("\"gotoLineMode\""));
        assert!(!payload.contains("localhost:51789"));
        // --diff alongside a folder: both sides carry the placeholder, with
        // no Windows drive-letter conversion and no CWD prefix.
        let req = match parse(&[
            "--remote",
            "wsl+Ubuntu",
            "/home/me/app",
            "-d",
            "/home/me/a.rs",
            "/home/me/b.rs",
        ]) {
            Ok(LaunchArgs::Open(req)) => req,
            other => panic!("unexpected: {other:?}"),
        };
        let payload = launch_payload("localhost:51789", &req).unwrap();
        assert!(payload.contains("vscode-remote://__native_remote__/home/me/a.rs"));
        assert!(payload.contains("vscode-remote://__native_remote__/home/me/b.rs"));
        assert!(payload.contains("diffFileSecondary"));
        assert!(payload.contains("diffFilePrimary"));
        assert!(!payload.contains("localhost:51789"));
        // Linux path validation applies to goto and diff paths too.
        assert!(parse(&["--remote", "wsl+Ub", "-g", "a.rs:1"]).is_err());
        assert!(parse(&["--remote", "wsl+Ub", "-g", ":::"]).is_err());
        assert!(parse(&["--remote", "wsl+Ub", "-d", "/home/me/a.rs", "b.rs"]).is_err());
        // --wait is supported with --remote --goto / --diff / folder.
        let wait_req = match parse(&["--remote", "wsl+Ub", "-g", "/home/me/a.rs:3", "-w"]) {
            Ok(LaunchArgs::Open(req)) => req,
            other => panic!("expected remote --wait to succeed: {other:?}"),
        };
        assert!(wait_req.wait);
        assert_eq!(wait_paths(&wait_req), vec![PathBuf::from("/home/me/a.rs")]);
        let wait_url = with_wait(
            "http://localhost:51789/?wsl=Ub".to_owned(),
            &wait_req,
            "wait-remote-1",
        );
        assert!(wait_url.contains("nativeWait=wait-remote-1"));
        assert!(wait_url.contains("nativeWaitPath=%2Fhome%2Fme%2Fa.rs"));
    }
    #[test]
    fn positional_order_is_preserved_for_urls_and_paths() {
        let parse = |args: &[&str]| {
            parse_args(
                &args
                    .iter()
                    .map(std::ffi::OsString::from)
                    .collect::<Vec<_>>(),
            )
        };
        match parse(&["C:/a.rs", "vscode://file/C:/b.rs"]) {
            Ok(LaunchArgs::Open(req)) => assert_eq!(
                req.files,
                vec![PathBuf::from("C:/a.rs"), PathBuf::from("C:/b.rs")]
            ),
            other => panic!("unexpected: {other:?}"),
        }
    }
    #[test]
    fn remote_survives_the_control_channel() {
        let request = OpenRequest {
            folders: vec![PathBuf::from("/home/me/app")],
            remote: Some(RemoteTarget::Wsl {
                distro: "Ubuntu-26.04".into(),
            }),
            ..empty_request()
        };
        assert_eq!(decode_request(&encode_request(&request)).unwrap(), request);
    }
    fn temp_rendezvous(name: &str, port: u16) -> PathBuf {
        // The user temp directory can be unwritable under a sandbox, so the
        // fixture lives in the build tree instead.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("launch-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("create rendezvous dir");
        let value = serde_json::json!({
            "port": port,
            "token": "tok",
            "pid": 0,
            "url": "http://localhost:51789",
        });
        fs::write(rendezvous_path(&dir), value.to_string()).expect("write rendezvous file");
        dir
    }

    fn empty_request() -> OpenRequest {
        OpenRequest::default()
    }

    #[test]
    fn handoff_requires_an_acknowledgement() {
        // A server that accepts the request but never acknowledges must fail
        // the handoff instead of claiming success.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = temp_rendezvous("launch-ack", port);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
        });
        assert_eq!(
            try_handoff(
                &dir,
                &encode_request(&empty_request()),
                HandoffMode::New,
                false
            ),
            HandoffOutcome::Unavailable
        );
        server.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn handoff_reports_an_explicit_rejection() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = temp_rendezvous("launch-reject", port);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            stream.write_all(b"n").unwrap();
            stream.flush().unwrap();
            std::thread::sleep(Duration::from_millis(50));
            stream.write_all(b"o").unwrap();
            stream.flush().unwrap();
        });
        assert_eq!(
            try_handoff(
                &dir,
                &encode_request(&empty_request()),
                HandoffMode::New,
                false
            ),
            HandoffOutcome::Rejected
        );
        server.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn handoff_accepts_a_split_acknowledgement() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = temp_rendezvous("launch-ack-split", port);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            stream.write_all(b"o").unwrap();
            stream.flush().unwrap();
            std::thread::sleep(Duration::from_millis(50));
            stream.write_all(b"k").unwrap();
            stream.flush().unwrap();
        });
        assert_eq!(
            try_handoff(
                &dir,
                &encode_request(&empty_request()),
                HandoffMode::New,
                false
            ),
            HandoffOutcome::Accepted
        );
        server.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn control_frames_need_a_terminator_and_are_acknowledged() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            serve_control(listener, "tok", move |_mode, _url| {
                let _ = tx.send(());
                ControlReply::Accept
            });
        });
        // An unterminated frame is rejected: no callback and no acknowledgement.
        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        client
            .write_all(b"tok new http://localhost:51789/")
            .unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let mut buf = [0u8; 2];
        assert!(!matches!(client.read(&mut buf), Ok(2)));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        // A terminated frame is dispatched and acknowledged.
        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        client
            .write_all(b"tok new http://localhost:51789/\n")
            .unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = [0u8; 2];
        client.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ok");
        assert!(rx.recv_timeout(Duration::from_secs(2)).is_ok());
        drop(server);

        // A refused frame still gets an explicit answer, so the launcher can
        // tell a live refusal apart from a missing instance.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            serve_control(listener, "tok", move |_mode, _url| ControlReply::Reject);
        });
        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        client
            .write_all(b"tok new http://localhost:51789/\n")
            .unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = [0u8; 2];
        client.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"no");
        drop(server);
    }

    #[test]
    fn wait_keeps_the_handoff_open_until_the_receiver_is_done() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = temp_rendezvous("launch-wait", port);
        let (done, waiting) = std::sync::mpsc::channel();
        let mut waiting = Some(waiting);
        let server = std::thread::spawn(move || {
            serve_control(listener, "tok", move |_mode, _url| {
                ControlReply::Wait(waiting.take().unwrap())
            });
        });
        let client_dir = dir.clone();
        let client = std::thread::spawn(move || {
            try_handoff(
                &client_dir,
                &encode_request(&empty_request()),
                HandoffMode::New,
                true,
            )
        });
        // Still blocked: the receiver has not reported the editor closed.
        std::thread::sleep(Duration::from_millis(300));
        assert!(!client.is_finished());
        let (ack, acked) = std::sync::mpsc::channel();
        done.send((true, ack)).unwrap();
        acked.recv().unwrap();
        assert_eq!(client.join().unwrap(), HandoffOutcome::Accepted);
        drop(server);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parent_segments_are_folded_out_of_resolved_paths() {
        let resolved = resolve_cli_path(Path::new("sub/../a.rs")).unwrap();
        assert!(
            !resolved.components().any(|c| c.as_os_str() == ".."),
            "{} keeps a parent segment",
            resolved.display()
        );
        assert!(resolved.ends_with("a.rs"));
    }

    #[test]
    fn relative_paths_resolve_against_the_calling_directory() {
        let cwd = std::env::current_dir().unwrap();
        let resolved = resolve_cli_path(Path::new("relative.rs")).unwrap();
        assert!(resolved.is_absolute());
        assert_eq!(
            resolved.file_name(),
            Some(std::ffi::OsStr::new("relative.rs"))
        );
        let prefix = cwd.to_string_lossy().to_lowercase();
        assert!(
            resolved
                .to_string_lossy()
                .to_lowercase()
                .starts_with(&prefix),
            "{} is not below {}",
            resolved.display(),
            cwd.display()
        );
    }

    #[cfg(windows)]
    #[test]
    fn drive_relative_paths_are_resolved_or_rejected() {
        // A drive-relative path must never stay relative: either it resolves
        // to an absolute path or the request is rejected outright.
        match resolve_cli_path(Path::new(r"C:src\main.rs")) {
            Ok(resolved) => assert!(resolved.is_absolute()),
            Err(message) => assert!(message.starts_with("cannot resolve")),
        }
    }
    #[test]
    fn files_payload_keeps_every_requested_file() {
        let request = OpenRequest {
            files: vec![PathBuf::from("C:/a.rs"), PathBuf::from("C:/b.rs")],
            ..empty_request()
        };
        let payload = launch_payload("localhost:51789", &request).unwrap();
        let v: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 2);
    }

    #[test]
    fn diff_and_profile_fill_the_official_payload() {
        let request = OpenRequest {
            diff: Some((PathBuf::from("C:/a.rs"), PathBuf::from("C:/b.rs"))),
            profile: Some("work".into()),
            ..empty_request()
        };
        let payload = launch_payload("localhost:51789", &request).unwrap();
        let v: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(v[0][0], "diffFileSecondary");
        assert_eq!(v[0][1], "vscode-remote://localhost:51789/c:/a.rs");
        assert_eq!(v[1][0], "diffFilePrimary");
        assert_eq!(v[1][1], "vscode-remote://localhost:51789/c:/b.rs");
        assert_eq!(v[2][0], "profile");
        assert_eq!(v[2][1], "work");
    }

    #[test]
    fn workspace_files_are_classified_and_url_encoded() {
        let args = [std::ffi::OsString::from("D:/work/app.code-workspace")];
        match parse_args(&args) {
            Ok(LaunchArgs::Open(req)) => assert_eq!(
                req.workspace_file,
                Some(PathBuf::from("D:/work/app.code-workspace"))
            ),
            _ => panic!("expected a workspace request"),
        }
        assert_eq!(
            workspace_url(
                "http://localhost:51789/",
                "localhost:51789",
                Path::new("D:/app.code-workspace")
            ),
            "http://localhost:51789/?workspace=vscode-remote%3A%2F%2Flocalhost%3A51789%2Fd%3A%2Fapp.code-workspace"
        );
    }

    #[test]
    fn diff_and_profile_survive_the_handoff_encoding() {
        let request = OpenRequest {
            diff: Some((PathBuf::from("C:/a.rs"), PathBuf::from("C:/b.rs"))),
            profile: Some("work".into()),
            ..empty_request()
        };
        assert_eq!(decode_request(&encode_request(&request)), Some(request));
    }

    #[test]
    fn diff_and_profile_arguments_are_validated() {
        let parse = |args: &[&str]| {
            parse_args(
                &args
                    .iter()
                    .map(std::ffi::OsString::from)
                    .collect::<Vec<_>>(),
            )
        };
        match parse(&["--diff", "a.rs", "b.rs", "--profile", "work"]) {
            Ok(LaunchArgs::Open(req)) => {
                assert_eq!(
                    req.diff,
                    Some((PathBuf::from("a.rs"), PathBuf::from("b.rs")))
                );
                assert_eq!(req.profile.as_deref(), Some("work"));
            }
            _ => panic!("expected a diff request"),
        }
        for bad in [
            vec!["--diff", "a.rs"],
            vec!["--diff", "a.rs", "--new-window"],
            vec!["--diff", "a.rs", "b.rs", "--goto", "a.rs:1"],
            vec!["--diff", "a.rs", "b.rs", "c.txt"],
            vec!["--profile"],
            vec!["--profile", "--new-window"],
        ] {
            assert!(parse(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parses_ssh_remote_authority_and_rejects_option_injection() {
        let remote = RemoteTarget::parse("ssh-remote+user@example.com").unwrap();
        assert_eq!(
            remote,
            RemoteTarget::Ssh {
                host: "user@example.com".into()
            }
        );
        assert_eq!(remote.spec(), "ssh-remote+user@example.com");
        assert!(RemoteTarget::parse("ssh-remote+-oProxyCommand=calc").is_err());
        assert!(RemoteTarget::parse("ssh+example.com").is_err());
        let plain = RemoteTarget::parse("attached-container+dev-box").unwrap();
        assert_eq!(
            plain,
            RemoteTarget::Container {
                container: "dev-box".to_owned(),
            }
        );
        assert_eq!(plain.spec(), "attached-container+dev-box");
        let hex = RemoteTarget::parse(
            "attached-container+7b22636f6e7461696e65724e616d65223a222f6d792d646576227d",
        )
        .unwrap();
        assert_eq!(
            hex,
            RemoteTarget::Container {
                container: "my-dev".to_owned(),
            }
        );
        assert!(RemoteTarget::parse("attached-container+-flag").is_err());
        assert_eq!(
            decode_request(
                r#"{"remote":"ssh-remote+user@example.com","folders":["/home/me/app"]}"#
            ),
            Some(OpenRequest {
                remote: Some(remote),
                folders: vec![PathBuf::from("/home/me/app")],
                ..OpenRequest::default()
            })
        );
        assert_eq!(decode_request(r#"{"remote":"ssh-remote+-oBad=1"}"#), None);
    }

    #[test]
    fn takes_user_data_extensions_dir_and_disable_extensions() {
        let mut args = vec![
            std::ffi::OsString::from("--user-data-dir"),
            std::ffi::OsString::from("my-data"),
            std::ffi::OsString::from("--extensions-dir=my-exts"),
            std::ffi::OsString::from("--disable-extensions"),
            std::ffi::OsString::from("--status"),
        ];
        let data = take_data_root(&mut args).unwrap();
        assert!(data.ends_with("my-data"));
        let exts = take_extensions_dir(&mut args).unwrap();
        assert!(exts.ends_with("my-exts"));
        assert!(take_disable_extensions(&mut args));
        assert!(!take_disable_extensions(&mut args));
        assert_eq!(args, vec![std::ffi::OsString::from("--status")]);
    }

    #[test]
    fn parses_add_and_stdin_flags_and_materializes_stdin() {
        let dir = std::env::current_dir().unwrap();
        let parsed = parse_args(&[
            std::ffi::OsString::from("--add"),
            dir.as_os_str().to_os_string(),
        ])
        .unwrap();
        match parsed {
            LaunchArgs::Open(req) => {
                assert!(req.add);
                assert_eq!(req.folders, vec![dir.clone()]);
                let decoded = decode_request(&encode_request(&req)).unwrap();
                assert!(decoded.add);
            }
            _ => panic!("expected Open"),
        }
        assert!(parse_args(&[std::ffi::OsString::from("--add")]).is_err());

        let stdin_req = parse_args(&[std::ffi::OsString::from("-")]).unwrap();
        match stdin_req {
            LaunchArgs::Open(req) => assert!(req.read_stdin),
            _ => panic!("expected Open for stdin"),
        }

        let root =
            std::path::PathBuf::from("target").join(format!("test-stdin-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut cursor = io::Cursor::new(b"hello from stdin\n");
        let file = materialize_stdin(&root, &mut cursor).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "hello from stdin\n");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn takes_repeatable_disable_extension_ids() {
        let mut args = vec![
            std::ffi::OsString::from("--disable-extension"),
            std::ffi::OsString::from("ms-python.python"),
            std::ffi::OsString::from("--disable-extension=esbenp.prettier-vscode"),
            std::ffi::OsString::from("--status"),
        ];
        let ids = take_disable_extension_ids(&mut args);
        assert_eq!(
            ids,
            vec![
                "ms-python.python".to_owned(),
                "esbenp.prettier-vscode".to_owned(),
            ]
        );
        assert_eq!(args, vec![std::ffi::OsString::from("--status")]);

        // A bare `--disable-extension` with no value stays behind so parse_args rejects it.
        let mut bare = vec![std::ffi::OsString::from("--disable-extension")];
        assert!(take_disable_extension_ids(&mut bare).is_empty());
        assert!(parse_args(&bare).is_err());
    }

    #[test]
    fn parses_native_vscode_protocol_urls_and_open_url_flag() {
        let parsed = parse_args(&[
            std::ffi::OsString::from("--open-url"),
            std::ffi::OsString::from("native-vscode://file/C:/work/main.rs:42:5"),
        ])
        .unwrap();
        match parsed {
            LaunchArgs::Open(req) => {
                assert_eq!(req.files, vec![PathBuf::from("C:/work/main.rs")]);
                assert_eq!(req.goto.as_deref(), Some("C:/work/main.rs:42:5"));
            }
            _ => panic!("expected Open"),
        }

        let remote = parse_args(&[std::ffi::OsString::from(
            "native-vscode://vscode-remote/wsl+Ubuntu/home/me/app",
        )])
        .unwrap();
        match remote {
            LaunchArgs::Open(req) => {
                assert_eq!(
                    req.remote,
                    Some(RemoteTarget::Wsl {
                        distro: "Ubuntu".to_owned()
                    })
                );
                assert_eq!(req.folders, vec![PathBuf::from("/home/me/app")]);
            }
            _ => panic!("expected Open"),
        }

        assert!(parse_args(&[
            std::ffi::OsString::from("--open-url"),
            std::ffi::OsString::from("https://example.com"),
        ])
        .is_err());
    }

    #[test]
    fn parses_folder_uri_and_file_uri_flags() {
        let local = parse_args(&[
            std::ffi::OsString::from("--folder-uri"),
            std::ffi::OsString::from("file:///C:/work/my%20app"),
            std::ffi::OsString::from("--file-uri"),
            std::ffi::OsString::from("file:///C:/work/my%20app/lib.rs:12:3"),
        ])
        .unwrap();
        match local {
            LaunchArgs::Open(req) => {
                assert_eq!(req.folders, vec![PathBuf::from("C:/work/my app")]);
                assert_eq!(req.files, vec![PathBuf::from("C:/work/my app/lib.rs")]);
                assert_eq!(req.goto.as_deref(), Some("C:/work/my app/lib.rs:12:3"));
            }
            _ => panic!("expected Open"),
        }

        let remote = parse_args(&[
            std::ffi::OsString::from("--folder-uri"),
            std::ffi::OsString::from("vscode-remote://ssh-remote%2Bbox/srv/app"),
            std::ffi::OsString::from("--file-uri"),
            std::ffi::OsString::from("vscode-remote://ssh-remote%2Bbox/srv/app/main.rs:9"),
        ])
        .unwrap();
        match remote {
            LaunchArgs::Open(req) => {
                assert_eq!(
                    req.remote,
                    Some(RemoteTarget::Ssh {
                        host: "box".to_owned()
                    })
                );
                assert_eq!(req.folders, vec![PathBuf::from("/srv/app")]);
                assert_eq!(req.goto.as_deref(), Some("/srv/app/main.rs:9"));
            }
            _ => panic!("expected Open"),
        }

        assert!(parse_args(&[
            std::ffi::OsString::from("--folder-uri"),
            std::ffi::OsString::from("http://example.com/foo"),
        ])
        .is_err());
    }

    #[test]
    fn redacts_query_and_fragment_from_rejected_url_errors() {
        let open_err = parse_args(&[
            std::ffi::OsString::from("--open-url"),
            std::ffi::OsString::from("https://example.com/cb?token=secret123#frag456"),
        ])
        .unwrap_err();
        assert!(open_err.contains("https://example.com/cb"));
        assert!(!open_err.contains("secret123"));
        assert!(!open_err.contains("frag456"));

        let folder_err = parse_args(&[
            std::ffi::OsString::from("--folder-uri"),
            std::ffi::OsString::from("http://example.com/x?api_key=topsecret"),
        ])
        .unwrap_err();
        assert!(!folder_err.contains("topsecret"));

        let proto_err = parse_args(&[std::ffi::OsString::from(
            "native-vscode://vscode-remote/bad+host/app?code=oauth999",
        )])
        .unwrap_err();
        assert!(!proto_err.contains("oauth999"));
    }

    #[test]
    fn rejects_local_folder_uri_with_remote_and_allows_remote_root() {
        assert!(parse_args(&[
            std::ffi::OsString::from("--remote"),
            std::ffi::OsString::from("wsl+Ubuntu"),
            std::ffi::OsString::from("--folder-uri"),
            std::ffi::OsString::from("file:///C:/work"),
        ])
        .is_err());
        assert!(parse_args(&[
            std::ffi::OsString::from("--folder-uri"),
            std::ffi::OsString::from("file:///C:/work"),
            std::ffi::OsString::from("--remote"),
            std::ffi::OsString::from("wsl+Ubuntu"),
        ])
        .is_err());

        let root = parse_args(&[
            std::ffi::OsString::from("--folder-uri"),
            std::ffi::OsString::from("vscode-remote://wsl+Ubuntu/"),
        ])
        .unwrap();
        match root {
            LaunchArgs::Open(req) => {
                assert_eq!(req.folders, vec![PathBuf::from("/")]);
            }
            _ => panic!("expected Open"),
        }
    }

    #[test]
    fn parses_profile_snapshot_flags_and_rejects_conflicts() {
        assert_eq!(
            parse_args(&[
                std::ffi::OsString::from("--export-profile"),
                std::ffi::OsString::from("backup.json"),
            ])
            .unwrap(),
            LaunchArgs::Profile(ProfileAction::Export(PathBuf::from("backup.json")))
        );
        assert_eq!(
            parse_args(&[
                std::ffi::OsString::from("--import-profile"),
                std::ffi::OsString::from("backup.json"),
            ])
            .unwrap(),
            LaunchArgs::Profile(ProfileAction::Import {
                path: PathBuf::from("backup.json"),
                install_extensions: false,
            })
        );
        assert!(parse_args(&[
            std::ffi::OsString::from("--export-profile"),
            std::ffi::OsString::from("a.json"),
            std::ffi::OsString::from("--import-profile"),
            std::ffi::OsString::from("b.json"),
        ])
        .is_err());
        assert!(parse_args(&[
            std::ffi::OsString::from("--export-profile"),
            std::ffi::OsString::from("a.json"),
            std::ffi::OsString::from("--new-window"),
        ])
        .is_err());
    }

    #[test]
    fn parses_import_profile_with_install_extensions_in_either_order() {
        let expected = LaunchArgs::Profile(ProfileAction::Import {
            path: PathBuf::from("backup.json"),
            install_extensions: true,
        });
        assert_eq!(
            parse_args(&[
                std::ffi::OsString::from("--import-profile"),
                std::ffi::OsString::from("backup.json"),
                std::ffi::OsString::from("--install-extensions"),
            ])
            .unwrap(),
            expected
        );
        assert_eq!(
            parse_args(&[
                std::ffi::OsString::from("--install-extensions"),
                std::ffi::OsString::from("--import-profile"),
                std::ffi::OsString::from("backup.json"),
            ])
            .unwrap(),
            expected
        );
        assert!(parse_args(&[std::ffi::OsString::from("--install-extensions")]).is_err());
        assert!(parse_args(&[
            std::ffi::OsString::from("--export-profile"),
            std::ffi::OsString::from("backup.json"),
            std::ffi::OsString::from("--install-extensions"),
        ])
        .is_err());
    }

    #[test]
    fn parses_migrate_vscode_flags_and_rejects_conflicts() {
        assert_eq!(
            parse_args(&[std::ffi::OsString::from("--migrate-vscode")]).unwrap(),
            LaunchArgs::Profile(ProfileAction::MigrateVscode {
                dry_run: false,
                install_extensions: true,
                vscode_user_dir: None,
                vscode_extensions_dir: None,
            })
        );
        assert_eq!(
            parse_args(&[
                std::ffi::OsString::from("--dry-run"),
                std::ffi::OsString::from("--vscode-user-dir"),
                std::ffi::OsString::from("C:/Code/User"),
                std::ffi::OsString::from("--vscode-extensions-dir"),
                std::ffi::OsString::from("C:/vscode/extensions"),
                std::ffi::OsString::from("--migrate-vscode"),
            ])
            .unwrap(),
            LaunchArgs::Profile(ProfileAction::MigrateVscode {
                dry_run: true,
                install_extensions: true,
                vscode_user_dir: Some(PathBuf::from("C:/Code/User")),
                vscode_extensions_dir: Some(PathBuf::from("C:/vscode/extensions")),
            })
        );
        assert_eq!(
            parse_args(&[
                std::ffi::OsString::from("--migrate-vscode"),
                std::ffi::OsString::from("--no-install-extensions"),
            ])
            .unwrap(),
            LaunchArgs::Profile(ProfileAction::MigrateVscode {
                dry_run: false,
                install_extensions: false,
                vscode_user_dir: None,
                vscode_extensions_dir: None,
            })
        );
        assert!(parse_args(&[std::ffi::OsString::from("--dry-run")]).is_err());
        assert!(parse_args(&[
            std::ffi::OsString::from("--import-profile"),
            std::ffi::OsString::from("a.json"),
            std::ffi::OsString::from("--dry-run"),
        ])
        .is_err());
        assert!(parse_args(&[
            std::ffi::OsString::from("--migrate-vscode"),
            std::ffi::OsString::from("--install-extensions"),
            std::ffi::OsString::from("--no-install-extensions"),
        ])
        .is_err());
    }

    #[test]
    fn parses_doctor_and_bundle_flags() {
        assert_eq!(
            parse_args(&[std::ffi::OsString::from("--doctor")]).unwrap(),
            LaunchArgs::Doctor { bundle: None }
        );
        assert_eq!(
            parse_args(&[
                std::ffi::OsString::from("--doctor"),
                std::ffi::OsString::from("--bundle"),
                std::ffi::OsString::from("diag.zip"),
            ])
            .unwrap(),
            LaunchArgs::Doctor {
                bundle: Some(PathBuf::from("diag.zip"))
            }
        );
        assert_eq!(
            parse_args(&[
                std::ffi::OsString::from("--bundle"),
                std::ffi::OsString::from("diag.zip"),
                std::ffi::OsString::from("--doctor"),
            ])
            .unwrap(),
            LaunchArgs::Doctor {
                bundle: Some(PathBuf::from("diag.zip"))
            }
        );
        assert!(parse_args(&[
            std::ffi::OsString::from("--bundle"),
            std::ffi::OsString::from("diag.zip"),
        ])
        .is_err());
        assert!(parse_args(&[
            std::ffi::OsString::from("--doctor"),
            std::ffi::OsString::from("--bundle"),
        ])
        .is_err());
        assert!(parse_args(&[
            std::ffi::OsString::from("--doctor"),
            std::ffi::OsString::from("--bundle"),
            std::ffi::OsString::from("a.zip"),
            std::ffi::OsString::from("--bundle"),
            std::ffi::OsString::from("b.zip"),
        ])
        .is_err());
        assert!(parse_args(&[
            std::ffi::OsString::from("--doctor"),
            std::ffi::OsString::from("--new-window"),
        ])
        .is_err());
    }
}
