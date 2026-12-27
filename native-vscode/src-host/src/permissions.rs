//! Answers WebView2 permission requests on the page's behalf.
//!
//! APIs such as the Local Font Access API make Chromium show its own native
//! permission prompt, and the page's promise stays pending until that prompt is
//! dismissed. The Workbench never sees the request, so the user gets a dialog
//! that looks unrelated to anything they asked for. The host answers every
//! request itself instead: camera, microphone, location and the other device
//! sensors are denied by default, and `VSCODE_WEBVIEW2_PERMISSIONS` overrides
//! the whole policy.

use webview2_com::{
    take_pwstr,
    Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_PERMISSION_KIND, COREWEBVIEW2_PERMISSION_KIND_AUTOPLAY,
        COREWEBVIEW2_PERMISSION_KIND_CAMERA, COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ,
        COREWEBVIEW2_PERMISSION_KIND_FILE_READ_WRITE, COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION,
        COREWEBVIEW2_PERMISSION_KIND_LOCAL_FONTS, COREWEBVIEW2_PERMISSION_KIND_MICROPHONE,
        COREWEBVIEW2_PERMISSION_KIND_MIDI_SYSTEM_EXCLUSIVE_MESSAGES,
        COREWEBVIEW2_PERMISSION_KIND_MULTIPLE_AUTOMATIC_DOWNLOADS,
        COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS, COREWEBVIEW2_PERMISSION_KIND_OTHER_SENSORS,
        COREWEBVIEW2_PERMISSION_KIND_UNKNOWN_PERMISSION,
        COREWEBVIEW2_PERMISSION_KIND_WINDOW_MANAGEMENT, COREWEBVIEW2_PERMISSION_STATE_ALLOW,
        COREWEBVIEW2_PERMISSION_STATE_DENY,
    },
    PermissionRequestedEventHandler,
};
use windows::core::PWSTR;
use wry::{WebView, WebViewExtWindows};

pub const ENV: &str = "VSCODE_WEBVIEW2_PERMISSIONS";

/// The permission names `VSCODE_WEBVIEW2_PERMISSIONS` accepts.
const KINDS: &[(&str, COREWEBVIEW2_PERMISSION_KIND)] = &[
    ("autoplay", COREWEBVIEW2_PERMISSION_KIND_AUTOPLAY),
    ("camera", COREWEBVIEW2_PERMISSION_KIND_CAMERA),
    (
        "clipboard-read",
        COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ,
    ),
    (
        "file-read-write",
        COREWEBVIEW2_PERMISSION_KIND_FILE_READ_WRITE,
    ),
    ("geolocation", COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION),
    ("local-fonts", COREWEBVIEW2_PERMISSION_KIND_LOCAL_FONTS),
    ("microphone", COREWEBVIEW2_PERMISSION_KIND_MICROPHONE),
    (
        "midi-system-exclusive-messages",
        COREWEBVIEW2_PERMISSION_KIND_MIDI_SYSTEM_EXCLUSIVE_MESSAGES,
    ),
    (
        "multiple-automatic-downloads",
        COREWEBVIEW2_PERMISSION_KIND_MULTIPLE_AUTOMATIC_DOWNLOADS,
    ),
    ("notifications", COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS),
    ("other-sensors", COREWEBVIEW2_PERMISSION_KIND_OTHER_SENSORS),
    ("unknown", COREWEBVIEW2_PERMISSION_KIND_UNKNOWN_PERMISSION),
    (
        "window-management",
        COREWEBVIEW2_PERMISSION_KIND_WINDOW_MANAGEMENT,
    ),
];

/// Kinds denied when `VSCODE_WEBVIEW2_PERMISSIONS` does not say otherwise:
/// device capture, location and sensor access have no default use in the editor.
const DEFAULT_DENIED: &[COREWEBVIEW2_PERMISSION_KIND] = &[
    COREWEBVIEW2_PERMISSION_KIND_CAMERA,
    COREWEBVIEW2_PERMISSION_KIND_MICROPHONE,
    COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION,
    COREWEBVIEW2_PERMISSION_KIND_MIDI_SYSTEM_EXCLUSIVE_MESSAGES,
    COREWEBVIEW2_PERMISSION_KIND_OTHER_SENSORS,
];

/// What the host answers for permission requests it receives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Policy {
    /// Answer every request with allow (an explicit policy).
    All,
    /// Allow only the listed kinds and deny the rest (`allow:...`).
    Only(Vec<COREWEBVIEW2_PERMISSION_KIND>),
    /// Allow everything except the listed kinds (`deny:...`, or a bare list).
    Except(Vec<COREWEBVIEW2_PERMISSION_KIND>),
}

impl Policy {
    /// Reads the comma-separated configuration: `deny:camera,local-fonts` denies
    /// those and allows the rest, `allow:local-fonts` allows only those, and a
    /// bare list is a deny list. An empty value keeps the default policy: the
    /// sensitive kinds stay denied.
    pub fn parse(value: &str) -> Result<Self, String> {
        let value = value.trim();
        if value.is_empty() {
            return Ok(Self::Except(DEFAULT_DENIED.to_vec()));
        }
        let (allow, names) = match value.split_once(':') {
            Some(("allow", names)) => (true, names),
            Some(("deny", names)) => (false, names),
            Some((mode, _)) => {
                return Err(format!(
                    "unknown mode {mode:?}; expected \"allow:\" or \"deny:\""
                ));
            }
            None => (false, value),
        };
        let mut kinds = Vec::new();
        for name in names
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            let Some((_, kind)) = KINDS.iter().find(|(known, _)| *known == name) else {
                let known: Vec<&str> = KINDS.iter().map(|(name, _)| *name).collect();
                return Err(format!(
                    "unknown permission {name:?}; expected one of: {}",
                    known.join(", ")
                ));
            };
            if !kinds.contains(kind) {
                kinds.push(*kind);
            }
        }
        Ok(if allow {
            Self::Only(kinds)
        } else {
            Self::Except(kinds)
        })
    }

    pub fn allows(&self, kind: COREWEBVIEW2_PERMISSION_KIND) -> bool {
        match self {
            Self::All => true,
            Self::Only(kinds) => kinds.contains(&kind),
            Self::Except(kinds) => !kinds.contains(&kind),
        }
    }
}

fn configured() -> Policy {
    match std::env::var_os(ENV) {
        Some(value) => match value.into_string() {
            Ok(value) => Policy::parse(&value).unwrap_or_else(|error| {
                // Fail closed: a typo must never silently allow the sensitive kinds.
                crate::host_log!("WARN", "{ENV}: {error}; denying every permission");
                Policy::Only(Vec::new())
            }),
            Err(_) => {
                crate::host_log!(
                    "WARN",
                    "{ENV}: value is not valid Unicode; denying every permission"
                );
                Policy::Only(Vec::new())
            }
        },
        None => Policy::Except(DEFAULT_DENIED.to_vec()),
    }
}

/// Only the Workbench's own origin is trusted. Webview content runs on
/// subdomains of it, and a third-party frame must not inherit high-risk
/// permissions just because it lives in the same WebView2.
fn same_origin(uri: &str, origin: &str) -> bool {
    fn parts(value: &str) -> Option<(&str, &str)> {
        let (scheme, rest) = value.split_once("://")?;
        Some((scheme, rest.split(['/', '?', '#']).next()?))
    }
    match (parts(uri), parts(origin)) {
        (Some((scheme, host)), Some((origin_scheme, origin_host))) => {
            scheme.eq_ignore_ascii_case(origin_scheme) && host.eq_ignore_ascii_case(origin_host)
        }
        _ => false,
    }
}

/// Answers every permission request this webview raises, for its whole lifetime.
pub fn install(webview: &WebView, origin: &str) -> windows::core::Result<()> {
    let policy = configured();
    let origin = origin.to_owned();
    // SAFETY: Wry created the controller on this UI apartment; the callback runs
    // on the same apartment and only reads its own owned policy.
    let core = unsafe { webview.controller().CoreWebView2()? };
    let handler = PermissionRequestedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else {
            return Ok(());
        };
        let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
        // SAFETY: WebView2 hands a live arguments object to its own callback.
        unsafe { args.PermissionKind(&mut kind)? };
        let mut uri = PWSTR::null();
        // SAFETY: same live object; the returned string is owned by us.
        unsafe { args.Uri(&mut uri)? };
        let requested = take_pwstr(uri);
        let state = if same_origin(&requested, &origin) && policy.allows(kind) {
            COREWEBVIEW2_PERMISSION_STATE_ALLOW
        } else {
            COREWEBVIEW2_PERMISSION_STATE_DENY
        };
        // SAFETY: same live object as PermissionKind.
        unsafe { args.SetState(state) }
    }));
    let mut token = 0;
    // SAFETY: WebView2 keeps its own reference to the handler for the life of the
    // webview, so dropping this one when `install` returns is safe.
    unsafe { core.add_PermissionRequested(&handler, &mut token) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusts_only_the_workbench_origin() {
        let origin = "http://localhost:51789";
        assert!(same_origin("http://localhost:51789/", origin));
        assert!(same_origin("http://LOCALHOST:51789/path?q=1", origin));
        assert!(!same_origin("http://webview.localhost:51789/", origin));
        assert!(!same_origin("http://localhost:51790/", origin));
        assert!(!same_origin("https://localhost:51789/", origin));
        assert!(!same_origin("", origin));
    }

    #[test]
    fn denies_sensitive_kinds_without_configuration() {
        let policy = Policy::parse("").unwrap();
        assert_eq!(policy, Policy::Except(DEFAULT_DENIED.to_vec()));
        assert_eq!(Policy::parse("   ").unwrap(), policy);
        for kind in [
            COREWEBVIEW2_PERMISSION_KIND_CAMERA,
            COREWEBVIEW2_PERMISSION_KIND_MICROPHONE,
            COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION,
        ] {
            assert!(!policy.allows(kind));
        }
        assert!(policy.allows(COREWEBVIEW2_PERMISSION_KIND_LOCAL_FONTS));
        assert!(policy.allows(COREWEBVIEW2_PERMISSION_KIND_AUTOPLAY));
    }

    #[test]
    fn parses_allow_and_deny_lists() {
        let deny = Policy::parse("deny:camera, local-fonts").unwrap();
        assert_eq!(
            deny,
            Policy::Except(vec![
                COREWEBVIEW2_PERMISSION_KIND_CAMERA,
                COREWEBVIEW2_PERMISSION_KIND_LOCAL_FONTS,
            ])
        );
        assert!(!deny.allows(COREWEBVIEW2_PERMISSION_KIND_LOCAL_FONTS));
        assert!(deny.allows(COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ));

        let only = Policy::parse("allow:local-fonts").unwrap();
        assert!(only.allows(COREWEBVIEW2_PERMISSION_KIND_LOCAL_FONTS));
        assert!(!only.allows(COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ));

        let bare = Policy::parse("camera").unwrap();
        assert_eq!(
            bare,
            Policy::Except(vec![COREWEBVIEW2_PERMISSION_KIND_CAMERA])
        );
        assert!(bare.allows(COREWEBVIEW2_PERMISSION_KIND_LOCAL_FONTS));
    }

    #[test]
    fn reports_unknown_names_and_modes() {
        let error = Policy::parse("deny:camra").unwrap_err();
        assert!(error.contains("camra"), "{error}");
        assert!(error.contains("camera"), "{error}");
        let error = Policy::parse("block:camera").unwrap_err();
        assert!(error.contains("block"), "{error}");
    }

    #[test]
    fn names_every_kind_once() {
        let mut names: Vec<&str> = KINDS.iter().map(|(name, _)| *name).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count, "permission names must be unique");
        assert_eq!(count, 13, "one name per WebView2 permission kind");
    }
}
