//! Native Windows toast notifications with `native-vscode://` protocol activation.
//!
//! Uses a windowless background PowerShell WinRT bridge so the host avoids
//! adding `UI_Notifications` Cargo features or new dependencies, and degrades
//! silently with a lightweight host log entry when unavailable.

/// Default Application User Model ID matching `jump_list::APP_USER_MODEL_ID`
/// and the Inno Setup Start Menu / desktop shortcuts.
pub const DEFAULT_AUMID: &str = "NativeVSCode.Desktop";

/// Supported native toast notification payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToastKind {
    /// A newer host release has been downloaded and is ready to install.
    UpdateReady { version: String },
    /// A Dev Container build finished with success or failure.
    DevContainerBuilt {
        name: String,
        success: bool,
        detail: Option<String>,
    },
}

/// Escapes XML text and attribute special characters (`&`, `<`, `>`, `"`, `'`).
pub fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Returns the controlled `native-vscode://` protocol activation URI for `kind`.
pub fn activation_uri(kind: &ToastKind) -> String {
    match kind {
        ToastKind::UpdateReady { .. } => "native-vscode://action/apply-update".to_owned(),
        ToastKind::DevContainerBuilt { .. } => "native-vscode://action/focus-window".to_owned(),
    }
}

/// Builds a standard Windows `ToastGeneric` XML payload with protocol activation.
pub fn build_toast_xml(kind: &ToastKind) -> String {
    let uri = escape_xml(&activation_uri(kind));
    let (title, body, button_label) = match kind {
        ToastKind::UpdateReady { version } => (
            "Native VS Code update ready".to_owned(),
            format!(
                "Version {} has been downloaded and is ready to install. \
                 It will apply on exit, or restart now to update.",
                escape_xml(version)
            ),
            "Restart to Update",
        ),
        ToastKind::DevContainerBuilt {
            name,
            success,
            detail,
        } => {
            let escaped_name = escape_xml(name);
            let mut body = if *success {
                format!("{escaped_name} is ready.")
            } else {
                format!("Failed to build {escaped_name}.")
            };
            if let Some(extra) = detail.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                body.push(' ');
                body.push_str(&escape_xml(extra));
            }
            let title = if *success {
                "Dev Container ready".to_owned()
            } else {
                "Dev Container build failed".to_owned()
            };
            (title, body, "Open Window")
        }
    };

    format!(
        "<toast launch=\"{uri}\" activationType=\"protocol\">\
<visual><binding template=\"ToastGeneric\">\
<text>{title}</text><text>{body}</text>\
</binding></visual>\
<actions><action content=\"{button_label}\" activationType=\"protocol\" \
arguments=\"{uri}\"/></actions>\
</toast>"
    )
}

#[cfg(any(windows, test))]
fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(any(windows, test))]
fn encode_utf16le_base64(text: &str) -> String {
    let mut bytes = Vec::with_capacity(text.len() * 2);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    encode_base64(&bytes)
}

/// Builds the PowerShell script that displays `xml` under `aumid`.
///
/// Both dynamic inputs are embedded strictly as Base64 literals so no
/// unescaped user text can break quoting or inject script syntax.
#[cfg(any(windows, test))]
fn build_powershell_script(aumid: &str, xml: &str) -> String {
    let aumid_b64 = encode_base64(aumid.as_bytes());
    let xml_b64 = encode_base64(xml.as_bytes());
    format!(
        "$ErrorActionPreference = 'Stop'\n\
[Windows.UI.Notifications.ToastNotificationManager, \
Windows.UI.Notifications, ContentType = WindowsRuntime] > $null\n\
[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, \
ContentType = WindowsRuntime] > $null\n\
$aumid = [System.Text.Encoding]::UTF8.GetString(\
[System.Convert]::FromBase64String('{aumid_b64}'))\n\
$xmlText = [System.Text.Encoding]::UTF8.GetString(\
[System.Convert]::FromBase64String('{xml_b64}'))\n\
$doc = New-Object Windows.Data.Xml.Dom.XmlDocument\n\
$doc.LoadXml($xmlText)\n\
$toast = [Windows.UI.Notifications.ToastNotification]::new($doc)\n\
[Windows.UI.Notifications.ToastNotificationManager]::\
CreateToastNotifier($aumid).Show($toast)\n"
    )
}

/// Fires a native Windows toast notification asynchronously without blocking the UI thread.
///
/// On non-Windows targets or when PowerShell/WinRT fails, this degrades silently
/// and records a lightweight `host_log!` entry.
#[cfg(windows)]
pub fn send_toast(aumid: &str, kind: &ToastKind) {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let target = if aumid.trim().is_empty() {
        DEFAULT_AUMID
    } else {
        aumid
    };
    let xml = build_toast_xml(kind);
    let script = build_powershell_script(target, &xml);
    let encoded = encode_utf16le_base64(&script);

    if let Err(err) = std::thread::Builder::new()
        .name("toast-notify".to_owned())
        .spawn(move || {
            let status = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded])
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            match status {
                Ok(exit) if exit.success() => {}
                Ok(exit) => crate::host_log!("WARN", "toast notification exited with {exit}"),
                Err(err) => crate::host_log!("WARN", "toast notification failed to spawn: {err}"),
            }
        })
    {
        crate::host_log!("WARN", "toast worker failed to spawn: {err}");
    }
}

#[cfg(not(windows))]
pub fn send_toast(aumid: &str, kind: &ToastKind) {
    let target = if aumid.trim().is_empty() {
        DEFAULT_AUMID
    } else {
        aumid
    };
    crate::host_log!(
        "INFO",
        "toast skipped on non-Windows host (aumid={target}, uri={})",
        activation_uri(kind)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_aumid_matches_installer_identity() {
        assert_eq!(DEFAULT_AUMID, "NativeVSCode.Desktop");
    }

    #[test]
    fn escape_xml_handles_all_reserved_characters() {
        assert_eq!(
            escape_xml(r#"<tag attr="a&b" note='c>d'>"#),
            "&lt;tag attr=&quot;a&amp;b&quot; note=&apos;c&gt;d&apos;&gt;"
        );
        assert_eq!(escape_xml("plain text 1.2.3"), "plain text 1.2.3");
        assert_eq!(escape_xml(""), "");
    }

    #[test]
    fn activation_uri_maps_kinds_to_controlled_protocol_uris() {
        assert_eq!(
            activation_uri(&ToastKind::UpdateReady {
                version: "0.13.0".to_owned()
            }),
            "native-vscode://action/apply-update"
        );
        assert_eq!(
            activation_uri(&ToastKind::DevContainerBuilt {
                name: "rust-dev".to_owned(),
                success: true,
                detail: None,
            }),
            "native-vscode://action/focus-window"
        );
    }

    #[test]
    fn build_toast_xml_for_update_ready_uses_protocol_activation_and_escapes_version() {
        let xml = build_toast_xml(&ToastKind::UpdateReady {
            version: "0.13.0-<beta>&\"test\"'1'".to_owned(),
        });
        assert_eq!(
            xml,
            concat!(
                "<toast launch=\"native-vscode://action/apply-update\" ",
                "activationType=\"protocol\">",
                "<visual><binding template=\"ToastGeneric\">",
                "<text>Native VS Code update ready</text>",
                "<text>Version 0.13.0-&lt;beta&gt;&amp;&quot;test&quot;&apos;1&apos; ",
                "has been downloaded and is ready to install. ",
                "It will apply on exit, or restart now to update.</text>",
                "</binding></visual>",
                "<actions><action content=\"Restart to Update\" activationType=\"protocol\" ",
                "arguments=\"native-vscode://action/apply-update\"/></actions>",
                "</toast>"
            )
        );
    }

    #[test]
    fn build_toast_xml_for_devcontainer_success_and_failure() {
        let ok_xml = build_toast_xml(&ToastKind::DevContainerBuilt {
            name: "app & api".to_owned(),
            success: true,
            detail: None,
        });
        assert_eq!(
            ok_xml,
            concat!(
                "<toast launch=\"native-vscode://action/focus-window\" ",
                "activationType=\"protocol\">",
                "<visual><binding template=\"ToastGeneric\">",
                "<text>Dev Container ready</text>",
                "<text>app &amp; api is ready.</text>",
                "</binding></visual>",
                "<actions><action content=\"Open Window\" activationType=\"protocol\" ",
                "arguments=\"native-vscode://action/focus-window\"/></actions>",
                "</toast>"
            )
        );

        let err_xml = build_toast_xml(&ToastKind::DevContainerBuilt {
            name: "node<20>".to_owned(),
            success: false,
            detail: Some("exit=\"1\" & 'oom'".to_owned()),
        });
        assert_eq!(
            err_xml,
            concat!(
                "<toast launch=\"native-vscode://action/focus-window\" ",
                "activationType=\"protocol\">",
                "<visual><binding template=\"ToastGeneric\">",
                "<text>Dev Container build failed</text>",
                "<text>Failed to build node&lt;20&gt;. ",
                "exit=&quot;1&quot; &amp; &apos;oom&apos;</text>",
                "</binding></visual>",
                "<actions><action content=\"Open Window\" activationType=\"protocol\" ",
                "arguments=\"native-vscode://action/focus-window\"/></actions>",
                "</toast>"
            )
        );
    }

    #[test]
    fn powershell_script_embeds_only_base64_payloads() {
        let raw_aumid = "NativeVSCode.Desktop'); Remove-Item C:\\ #";
        let raw_xml = "<toast><text>hi</text></toast>";
        let script = build_powershell_script(raw_aumid, raw_xml);
        assert!(!script.contains("Remove-Item"));
        assert!(!script.contains("<toast>"));
        assert!(script.contains(&encode_base64(raw_aumid.as_bytes())));
        assert!(script.contains(&encode_base64(raw_xml.as_bytes())));
        let encoded = encode_utf16le_base64(&script);
        assert!(!encoded.is_empty());
        assert!(encoded
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'='));
    }

    #[test]
    fn encode_base64_matches_rfc4648_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
    }
}
