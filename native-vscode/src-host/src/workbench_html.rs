use std::io::{Error, ErrorKind, Result};

// Only the pinned Workbench template is supported; do not rewrite arbitrary HTML.
pub fn rewrite(html: &str, upstream: &str, authority: &str) -> Result<String> {
    rewrite_with_gallery(html, upstream, authority, None)
}

pub fn rewrite_with_gallery(
    html: &str,
    upstream: &str,
    authority: &str,
    gallery: Option<&serde_json::Value>,
) -> Result<String> {
    let invalid = || {
        Error::new(
            ErrorKind::InvalidData,
            "missing or invalid Workbench configuration",
        )
    };
    let id = "id=\"vscode-workbench-web-configuration\"";
    let attr = "data-settings=\"";
    let after_id = html.find(id).ok_or_else(invalid)? + id.len();
    let tag = html[after_id..].split_once('>').ok_or_else(invalid)?.0;
    let start = after_id + tag.find(attr).ok_or_else(invalid)? + attr.len();
    let raw = html[start..].split_once('"').ok_or_else(invalid)?.0;
    let decoded = raw
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    let mut config: serde_json::Value =
        serde_json::from_str(&decoded.replace(upstream, authority))?;
    config
        .as_object_mut()
        .ok_or_else(invalid)?
        .insert("remoteAuthority".into(), authority.into());
    if let Some(gallery) = gallery {
        config["productConfiguration"]["extensionsGallery"] = gallery.clone();
    }
    let escaped = serde_json::to_string(&config)?
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    Ok(format!(
        "{}{escaped}{}",
        &html[..start],
        &html[start + raw.len()..]
    ))
}
