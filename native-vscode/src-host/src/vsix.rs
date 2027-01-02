//! Minimal VSIX reader: locate one zip entry and return its bytes.
//! ponytail: no CRC verification and no zip64; add either when a real VSIX needs it.
use flate2::read::DeflateDecoder;
use serde_json::Value;
use std::{
    cmp::Ordering,
    fmt,
    fs::File,
    io::{self, Error, ErrorKind, Read},
    path::Path,
};

const MAX_VSIX: u64 = 64 * 1024 * 1024;
const MAX_ENTRY: usize = 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
const EOCD: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
const CENTRAL: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
const LOCAL: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];
const ENGINE_PROPERTY_ID: &str = "Microsoft.VisualStudio.Code.Engine";

/// Metadata extracted during pre-install VSIX compatibility checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VsixCompatibility {
    pub extension_id: Option<String>,
    pub version: Option<String>,
    pub engine_range: Option<String>,
    pub target_platform: Option<String>,
}

/// Specific incompatibility detected between a VSIX archive and the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VsixIncompatibility {
    EngineVersion { required: String, host: String },
    TargetPlatform { required: String, host: String },
}

/// Error returned when a VSIX cannot be read or fails compatibility validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VsixCompatError {
    Io(String),
    Incompatible {
        extension_id: Option<String>,
        issues: Vec<VsixIncompatibility>,
    },
}

impl fmt::Display for VsixCompatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(message) => write!(f, "{message}"),
            Self::Incompatible {
                extension_id,
                issues,
            } => {
                let target = extension_id.as_deref().unwrap_or("extension");
                write!(f, "incompatible VSIX '{target}': ")?;
                for (index, issue) in issues.iter().enumerate() {
                    if index > 0 {
                        write!(f, "; ")?;
                    }
                    match issue {
                        VsixIncompatibility::EngineVersion { required, host } => write!(
                            f,
                            "requires VS Code engine '{required}', but host is '{host}'"
                        )?,
                        VsixIncompatibility::TargetPlatform { required, host } => write!(
                            f,
                            "requires target platform '{required}', but host is '{host}'"
                        )?,
                    }
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for VsixCompatError {}

impl From<VsixCompatError> for io::Error {
    fn from(error: VsixCompatError) -> Self {
        Error::new(ErrorKind::InvalidData, error.to_string())
    }
}

/// Target platform identifier for the current Windows host binary.
pub fn current_host_platform() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "win32-arm64"
    } else {
        "win32-x64"
    }
}

/// Reads the bundled upstream VS Code version from `vendor/vscode-server/product.json`.
pub fn read_host_vscode_version(vendor: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(vendor.join("vscode-server/product.json")).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    parsed
        .get("version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Read extension/package.json out of a VSIX archive.
pub fn manifest(path: &Path) -> io::Result<Value> {
    let bytes = read_vsix_bytes(path)?;
    manifest_from_bytes(&bytes)
}

/// Validate that a VSIX archive is compatible with the host VS Code version and platform.
pub fn check_compatibility(
    path: &Path,
    host_vscode_version: Option<&str>,
    host_platform: &str,
) -> Result<VsixCompatibility, VsixCompatError> {
    let bytes = read_vsix_bytes(path).map_err(|e| VsixCompatError::Io(e.to_string()))?;
    check_compatibility_bytes(&bytes, host_vscode_version, host_platform)
}

fn check_compatibility_bytes(
    bytes: &[u8],
    host_vscode_version: Option<&str>,
    host_platform: &str,
) -> Result<VsixCompatibility, VsixCompatError> {
    let manifest = manifest_from_bytes(bytes).map_err(|e| VsixCompatError::Io(e.to_string()))?;
    let vsix_xml = entry(bytes, "extension.vsixmanifest")
        .map_err(|e| VsixCompatError::Io(e.to_string()))?
        .and_then(|raw| String::from_utf8(raw).ok());

    let extension_id = extension_id(&manifest);
    let version = manifest
        .get("version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);

    let package_engine = manifest
        .get("engines")
        .and_then(|engines| engines.get("vscode"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);

    let (xml_platform, xml_engine) = match vsix_xml.as_deref() {
        Some(xml) => (extract_target_platform(xml), extract_vsix_engine(xml)),
        None => (None, None),
    };

    let engine_range = package_engine.or(xml_engine);
    let target_platform = xml_platform;

    let mut issues = Vec::new();
    if let (Some(required), Some(host)) = (engine_range.as_deref(), host_vscode_version) {
        let host = host.trim();
        if !host.is_empty() && !matches_engine_range(required, host) {
            issues.push(VsixIncompatibility::EngineVersion {
                required: required.to_owned(),
                host: host.to_owned(),
            });
        }
    }

    if let Some(required) = target_platform.as_deref() {
        if !matches_target_platform(required, host_platform) {
            issues.push(VsixIncompatibility::TargetPlatform {
                required: required.to_owned(),
                host: host_platform.trim().to_owned(),
            });
        }
    }

    if !issues.is_empty() {
        return Err(VsixCompatError::Incompatible {
            extension_id,
            issues,
        });
    }

    Ok(VsixCompatibility {
        extension_id,
        version,
        engine_range,
        target_platform,
    })
}

fn extension_id(manifest: &Value) -> Option<String> {
    let publisher = manifest
        .get("publisher")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    let name = manifest
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    Some(format!("{publisher}.{name}"))
}

fn read_vsix_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    if length > MAX_VSIX {
        return Err(invalid("VSIX exceeds the 64 MiB limit"));
    }
    let mut bytes = Vec::with_capacity(length as usize);
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn manifest_from_bytes(bytes: &[u8]) -> io::Result<Value> {
    let entry = entry(bytes, "extension/package.json")?
        .ok_or_else(|| invalid("VSIX has no extension/package.json"))?;
    let manifest: Value = serde_json::from_slice(&entry)
        .map_err(|error| invalid(format!("invalid VSIX manifest: {error}")))?;
    if !manifest.is_object() {
        return Err(invalid("VSIX manifest must be an object"));
    }
    Ok(manifest)
}

fn extract_target_platform(xml: &str) -> Option<String> {
    for tag in iter_xml_tags(xml, "Identity") {
        if let Some(value) = xml_attr(tag, "TargetPlatform") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn extract_vsix_engine(xml: &str) -> Option<String> {
    for tag in iter_xml_tags(xml, "Property") {
        let Some(id) = xml_attr(tag, "Id") else {
            continue;
        };
        if id.trim().eq_ignore_ascii_case(ENGINE_PROPERTY_ID) {
            if let Some(value) = xml_attr(tag, "Value") {
                let decoded = value
                    .trim()
                    .replace("&gt;", ">")
                    .replace("&lt;", "<")
                    .replace("&amp;", "&");
                if !decoded.is_empty() {
                    return Some(decoded);
                }
            }
        }
    }
    None
}

fn find_xml_tag_end(input: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (idx, &byte) in input.as_bytes().iter().enumerate() {
        if let Some(q) = quote {
            if byte == q {
                quote = None;
            }
        } else if byte == b'"' || byte == b'\'' {
            quote = Some(byte);
        } else if byte == b'>' {
            return Some(idx);
        }
    }
    None
}

fn iter_xml_tags<'a>(xml: &'a str, tag_name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    let mut rest = xml;
    std::iter::from_fn(move || {
        while let Some(open) = rest.find('<') {
            let after_open = &rest[open..];
            if after_open.starts_with("<!--") {
                if let Some(end_comment) = after_open.find("-->") {
                    rest = &after_open[end_comment + 3..];
                    continue;
                }
                return None;
            }
            let close = find_xml_tag_end(after_open)?;
            let tag = &after_open[..=close];
            rest = &after_open[close + 1..];

            let inner = tag.strip_prefix('<')?.trim_start();
            if inner.starts_with('/') || inner.starts_with('?') || inner.starts_with('!') {
                continue;
            }
            let name_end = inner
                .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
                .unwrap_or(inner.len());
            if inner[..name_end].eq_ignore_ascii_case(tag_name) {
                return Some(tag);
            }
        }
        None
    })
}

fn xml_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = tag.strip_prefix('<')?.strip_suffix('>')?.trim_end();
    if let Some(stripped) = rest.strip_suffix('/') {
        rest = stripped.trim_end();
    }
    let name_end = rest
        .find(|c: char| c.is_ascii_whitespace())
        .unwrap_or(rest.len());
    rest = &rest[name_end..];

    while !rest.is_empty() {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let eq = rest.find('=')?;
        let attr_name = rest[..eq].trim();
        let after_eq = rest[eq + 1..].trim_start();
        let quote = after_eq.chars().next()?;
        if quote != '"' && quote != '\'' {
            return None;
        }
        let value_start = &after_eq[quote.len_utf8()..];
        let value_end = value_start.find(quote)?;
        let value = &value_start[..value_end];
        rest = &value_start[value_end + quote.len_utf8()..];
        if attr_name.eq_ignore_ascii_case(name) {
            return Some(value);
        }
    }
    None
}

fn matches_target_platform(required: &str, host_platform: &str) -> bool {
    let required = required.trim();
    if required.is_empty()
        || required.eq_ignore_ascii_case("universal")
        || required.eq_ignore_ascii_case("web")
    {
        return true;
    }
    required.eq_ignore_ascii_case(host_platform.trim())
}

type PartialSemVer = (u64, Option<u64>, Option<u64>, Option<Vec<String>>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<Vec<String>>,
}

impl SemVer {
    fn parse_exact(input: &str) -> Option<Self> {
        let stripped = input
            .trim()
            .strip_prefix(['v', 'V'])
            .unwrap_or_else(|| input.trim());
        let without_build = stripped.split('+').next().unwrap_or(stripped);
        let (core, pre) = match without_build.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts.next()?.parse::<u64>().ok()?;
        let patch = parts.next()?.parse::<u64>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        let prerelease = match pre {
            Some(p) => Some(parse_prerelease(p)?),
            None => None,
        };
        Some(Self {
            major,
            minor,
            patch,
            prerelease,
        })
    }

    fn parse_partial(input: &str) -> Option<PartialSemVer> {
        let stripped = input
            .trim()
            .strip_prefix(['v', 'V'])
            .unwrap_or_else(|| input.trim());
        let without_build = stripped.split('+').next().unwrap_or(stripped);
        let (core, pre) = match without_build.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = match parts.next() {
            Some(part) if part != "*" && !part.eq_ignore_ascii_case("x") => {
                Some(part.parse::<u64>().ok()?)
            }
            Some(_) => None,
            None => None,
        };
        let patch = match parts.next() {
            Some(part) if part != "*" && !part.eq_ignore_ascii_case("x") => {
                Some(part.parse::<u64>().ok()?)
            }
            Some(_) => None,
            None => None,
        };
        if parts.next().is_some() {
            return None;
        }
        let prerelease = match pre {
            Some(p) => Some(parse_prerelease(p)?),
            None => None,
        };
        Some((major, minor, patch, prerelease))
    }

    fn without_prerelease(&self) -> Self {
        Self {
            major: self.major,
            minor: self.minor,
            patch: self.patch,
            prerelease: None,
        }
    }

    fn cmp_semver(&self, other: &Self) -> Ordering {
        match (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch)) {
            Ordering::Equal => {
                compare_prerelease(self.prerelease.as_deref(), other.prerelease.as_deref())
            }
            ord => ord,
        }
    }
}

fn parse_prerelease(input: &str) -> Option<Vec<String>> {
    if input.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for segment in input.split('.') {
        if segment.is_empty() {
            return None;
        }
        parts.push(segment.to_owned());
    }
    Some(parts)
}

fn compare_prerelease(left: Option<&[String]>, right: Option<&[String]>) -> Ordering {
    match (left, right) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => {
            for (seg_a, seg_b) in a.iter().zip(b.iter()) {
                let ord = match (seg_a.parse::<u64>(), seg_b.parse::<u64>()) {
                    (Ok(na), Ok(nb)) => na.cmp(&nb),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => seg_a.cmp(seg_b),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            a.len().cmp(&b.len())
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum CompOp {
    Eq,
    Gt,
    Gte,
    Lt,
    Lte,
}

#[derive(Debug, Clone)]
struct Comparator {
    op: CompOp,
    version: SemVer,
}

impl Comparator {
    fn matches(&self, host: &SemVer) -> bool {
        let effective_host = if self.version.prerelease.is_none() && host.prerelease.is_some() {
            host.without_prerelease()
        } else {
            host.clone()
        };
        let ord = effective_host.cmp_semver(&self.version);
        match self.op {
            CompOp::Eq => ord == Ordering::Equal,
            CompOp::Gt => ord == Ordering::Greater,
            CompOp::Gte => ord != Ordering::Less,
            CompOp::Lt => ord == Ordering::Less,
            CompOp::Lte => ord != Ordering::Greater,
        }
    }
}

fn parse_comparator_token(token: &str) -> Option<Vec<Comparator>> {
    let token = token.trim();
    if token.is_empty() || token == "*" || token.eq_ignore_ascii_case("x") {
        return Some(Vec::new());
    }

    if let Some(rest) = token.strip_prefix('^') {
        let (major, minor, patch, prerelease) = SemVer::parse_partial(rest)?;
        let lower = SemVer {
            major,
            minor: minor.unwrap_or(0),
            patch: patch.unwrap_or(0),
            prerelease,
        };
        let upper = if major > 0 {
            SemVer {
                major: major + 1,
                minor: 0,
                patch: 0,
                prerelease: None,
            }
        } else if let Some(min) = minor {
            if min > 0 {
                SemVer {
                    major: 0,
                    minor: min + 1,
                    patch: 0,
                    prerelease: None,
                }
            } else if patch.is_some() {
                SemVer {
                    major: 0,
                    minor: 0,
                    patch: patch.unwrap_or(0) + 1,
                    prerelease: None,
                }
            } else {
                SemVer {
                    major: 0,
                    minor: 1,
                    patch: 0,
                    prerelease: None,
                }
            }
        } else {
            SemVer {
                major: 1,
                minor: 0,
                patch: 0,
                prerelease: None,
            }
        };
        return Some(vec![
            Comparator {
                op: CompOp::Gte,
                version: lower,
            },
            Comparator {
                op: CompOp::Lt,
                version: upper,
            },
        ]);
    }

    if let Some(rest) = token.strip_prefix('~') {
        let (major, minor, patch, prerelease) = SemVer::parse_partial(rest)?;
        let lower = SemVer {
            major,
            minor: minor.unwrap_or(0),
            patch: patch.unwrap_or(0),
            prerelease,
        };
        let upper = if let Some(min) = minor {
            SemVer {
                major,
                minor: min + 1,
                patch: 0,
                prerelease: None,
            }
        } else {
            SemVer {
                major: major + 1,
                minor: 0,
                patch: 0,
                prerelease: None,
            }
        };
        return Some(vec![
            Comparator {
                op: CompOp::Gte,
                version: lower,
            },
            Comparator {
                op: CompOp::Lt,
                version: upper,
            },
        ]);
    }

    let (op, rest) = if let Some(r) = token.strip_prefix(">=") {
        (CompOp::Gte, r)
    } else if let Some(r) = token.strip_prefix("<=") {
        (CompOp::Lte, r)
    } else if let Some(r) = token.strip_prefix('>') {
        (CompOp::Gt, r)
    } else if let Some(r) = token.strip_prefix('<') {
        (CompOp::Lt, r)
    } else if let Some(r) = token.strip_prefix('=') {
        (CompOp::Eq, r)
    } else {
        (CompOp::Eq, token)
    };

    let (major, minor, patch, prerelease) = SemVer::parse_partial(rest)?;
    if matches!(op, CompOp::Eq) && (minor.is_none() || patch.is_none()) {
        let lower = SemVer {
            major,
            minor: minor.unwrap_or(0),
            patch: patch.unwrap_or(0),
            prerelease,
        };
        let upper = if let Some(min) = minor {
            SemVer {
                major,
                minor: min + 1,
                patch: 0,
                prerelease: None,
            }
        } else {
            SemVer {
                major: major + 1,
                minor: 0,
                patch: 0,
                prerelease: None,
            }
        };
        return Some(vec![
            Comparator {
                op: CompOp::Gte,
                version: lower,
            },
            Comparator {
                op: CompOp::Lt,
                version: upper,
            },
        ]);
    }

    Some(vec![Comparator {
        op,
        version: SemVer {
            major,
            minor: minor.unwrap_or(0),
            patch: patch.unwrap_or(0),
            prerelease,
        },
    }])
}

fn is_standalone_operator(token: &str) -> bool {
    matches!(token, ">=" | "<=" | ">" | "<" | "=" | "^" | "~")
}

fn parse_hyphen_range(low: &str, high: &str) -> Option<Vec<Comparator>> {
    let (low_major, low_minor, low_patch, low_pre) = SemVer::parse_partial(low)?;
    let (high_major, high_minor, high_patch, high_pre) = SemVer::parse_partial(high)?;
    let lower = Comparator {
        op: CompOp::Gte,
        version: SemVer {
            major: low_major,
            minor: low_minor.unwrap_or(0),
            patch: low_patch.unwrap_or(0),
            prerelease: low_pre,
        },
    };
    let upper = match (high_minor, high_patch) {
        (Some(min), Some(pat)) => Comparator {
            op: CompOp::Lte,
            version: SemVer {
                major: high_major,
                minor: min,
                patch: pat,
                prerelease: high_pre,
            },
        },
        (Some(min), None) => Comparator {
            op: CompOp::Lt,
            version: SemVer {
                major: high_major,
                minor: min + 1,
                patch: 0,
                prerelease: None,
            },
        },
        (None, _) => Comparator {
            op: CompOp::Lt,
            version: SemVer {
                major: high_major + 1,
                minor: 0,
                patch: 0,
                prerelease: None,
            },
        },
    };
    Some(vec![lower, upper])
}

fn parse_group_comparators(group: &str) -> Option<Vec<Comparator>> {
    let tokens: Vec<&str> = group.split_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }
    let mut comparators = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if i + 2 < tokens.len() && tokens[i + 1] == "-" {
            comparators.extend(parse_hyphen_range(tokens[i], tokens[i + 2])?);
            i += 3;
            continue;
        }
        if is_standalone_operator(tokens[i]) {
            let next = tokens.get(i + 1)?;
            let combined = format!("{}{}", tokens[i], next);
            comparators.extend(parse_comparator_token(&combined)?);
            i += 2;
            continue;
        }
        comparators.extend(parse_comparator_token(tokens[i])?);
        i += 1;
    }
    Some(comparators)
}

/// Checks whether a host VS Code version satisfies an `engines.vscode` SemVer range.
pub fn matches_engine_range(range: &str, host_version: &str) -> bool {
    let range = range.trim();
    if range.is_empty() || range == "*" || range.eq_ignore_ascii_case("x") {
        return true;
    }
    let Some(host) = SemVer::parse_exact(host_version) else {
        return true;
    };

    let mut any_parsed = false;
    for group in range.split("||") {
        let Some(group_comparators) = parse_group_comparators(group) else {
            continue;
        };
        any_parsed = true;
        if group_comparators.iter().all(|cmp| cmp.matches(&host)) {
            return true;
        }
    }

    !any_parsed
}

fn entry(bytes: &[u8], name: &str) -> io::Result<Option<Vec<u8>>> {
    let eocd = (0..=bytes.len().saturating_sub(22))
        .rev()
        .take(66_000)
        .find(|start| bytes[*start..].starts_with(&EOCD))
        .ok_or_else(|| invalid("VSIX is not a zip archive"))?;
    let count = u16_at(bytes, eocd + 10)? as usize;
    let mut cursor = u32_at(bytes, eocd + 16)? as usize;
    if count > MAX_ENTRIES {
        return Err(invalid("VSIX has too many entries"));
    }
    for _ in 0..count {
        if bytes.get(cursor..cursor + 4) != Some(&CENTRAL[..]) {
            return Err(invalid("VSIX central directory is corrupt"));
        }
        let method = u16_at(bytes, cursor + 10)?;
        let size = u32_at(bytes, cursor + 20)? as usize;
        let name_len = u16_at(bytes, cursor + 28)? as usize;
        let extra = u16_at(bytes, cursor + 30)? as usize;
        let comment = u16_at(bytes, cursor + 32)? as usize;
        let local = u32_at(bytes, cursor + 42)? as usize;
        let start = cursor + 46;
        let current = bytes
            .get(start..start + name_len)
            .ok_or_else(|| invalid("VSIX central directory is corrupt"))?;
        cursor = start + name_len + extra + comment;
        if current != name.as_bytes() {
            continue;
        }
        if size > MAX_ENTRY {
            return Err(invalid("VSIX manifest is too large"));
        }
        if bytes.get(local..local + 4) != Some(&LOCAL[..]) {
            return Err(invalid("VSIX entry header is corrupt"));
        }
        let header_name = u16_at(bytes, local + 26)? as usize;
        let header_extra = u16_at(bytes, local + 28)? as usize;
        let data = local + 30 + header_name + header_extra;
        let raw = bytes
            .get(data..data + size)
            .ok_or_else(|| invalid("VSIX entry is truncated"))?;
        let mut out = Vec::with_capacity(size);
        match method {
            0 => out.extend_from_slice(raw),
            8 => {
                DeflateDecoder::new(raw)
                    .take(MAX_ENTRY as u64)
                    .read_to_end(&mut out)?;
            }
            _ => return Err(invalid("VSIX entry uses an unsupported compression")),
        }
        return Ok(Some(out));
    }
    Ok(None)
}

fn u16_at(bytes: &[u8], at: usize) -> io::Result<u16> {
    bytes
        .get(at..at + 2)
        .and_then(|slice| slice.try_into().ok())
        .map(u16::from_le_bytes)
        .ok_or_else(|| invalid("VSIX is truncated"))
}

fn u32_at(bytes: &[u8], at: usize) -> io::Result<u32> {
    bytes
        .get(at..at + 4)
        .and_then(|slice| slice.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or_else(|| invalid("VSIX is truncated"))
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use flate2::{write::DeflateEncoder, Compression};
    use std::io::Write;

    pub(crate) fn archive(name: &str, payload: &[u8], method: u16, stored: &[u8]) -> Vec<u8> {
        archive_many(&[(name, payload, method, stored)])
    }

    fn archive_many(entries: &[(&str, &[u8], u16, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut locals = Vec::with_capacity(entries.len());
        for (name, payload, method, stored) in entries {
            locals.push(out.len() as u32);
            out.extend_from_slice(&LOCAL);
            out.extend_from_slice(&[20, 0, 0, 0]);
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
            out.extend_from_slice(&(stored.len() as u32).to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(stored);
        }
        let central = out.len() as u32;
        for ((name, payload, method, stored), local) in entries.iter().zip(locals.iter()) {
            out.extend_from_slice(&CENTRAL);
            out.extend_from_slice(&[20, 0, 20, 0]);
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
            out.extend_from_slice(&(stored.len() as u32).to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&[0, 0, 0, 0]);
            out.extend_from_slice(&[0, 0, 0, 0]);
            out.extend_from_slice(&[0, 0, 0, 0]);
            out.extend_from_slice(&local.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
        }
        let size = (out.len() as u32) - central;
        let count = entries.len() as u16;
        out.extend_from_slice(&EOCD);
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&central.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out
    }

    fn deflate(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = DeflateEncoder::new(&mut out, Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap();
        out
    }

    const MANIFEST: &[u8] = br#"{"publisher":"probe","name":"parity","version":"0.0.1"}"#;

    #[test]
    fn reads_a_stored_manifest() {
        let bytes = archive("extension/package.json", MANIFEST, 0, MANIFEST);
        let found = entry(&bytes, "extension/package.json").unwrap().unwrap();
        assert_eq!(found, MANIFEST);
        assert!(entry(&bytes, "extension/other.json").unwrap().is_none());
    }

    #[test]
    fn reads_a_deflated_manifest() {
        let stored = deflate(MANIFEST);
        let bytes = archive("extension/package.json", MANIFEST, 8, &stored);
        let found = entry(&bytes, "extension/package.json").unwrap().unwrap();
        let value: Value = serde_json::from_slice(&found).unwrap();
        assert_eq!(value["name"], "parity");
    }

    #[test]
    fn rejects_a_non_zip() {
        assert!(entry(b"not a zip archive at all", "extension/package.json").is_err());
    }

    #[test]
    fn semver_engine_ranges() {
        assert!(matches_engine_range("*", "1.95.0"));
        assert!(matches_engine_range("1.95.0", "1.95.0"));
        assert!(!matches_engine_range("1.95.0", "1.95.1"));
        assert!(matches_engine_range("^1.95.0", "1.95.0"));
        assert!(matches_engine_range("^1.95.0", "1.99.2"));
        assert!(!matches_engine_range("^1.95.0", "1.94.9"));
        assert!(!matches_engine_range("^1.95.0", "2.0.0"));
        assert!(matches_engine_range("^0.5.1", "0.5.9"));
        assert!(!matches_engine_range("^0.5.1", "0.6.0"));
        assert!(matches_engine_range("^0.0.3", "0.0.3"));
        assert!(!matches_engine_range("^0.0.3", "0.0.4"));
        assert!(matches_engine_range("~1.95.0", "1.95.4"));
        assert!(!matches_engine_range("~1.95.0", "1.96.0"));
        assert!(matches_engine_range(">=1.95.0", "1.95.0"));
        assert!(matches_engine_range(">=1.95.0", "2.0.0"));
        assert!(!matches_engine_range(">=1.95.0", "1.94.9"));
        assert!(matches_engine_range(">1.95.0 <1.98.0", "1.96.0"));
        assert!(!matches_engine_range(">1.95.0 <1.98.0", "1.95.0"));
        assert!(!matches_engine_range(">1.95.0 <1.98.0", "1.98.0"));
        assert!(matches_engine_range(">=1.95.0 <=1.95.0", "1.95.0"));
        assert!(matches_engine_range("^1.95.0", "1.95.0-insider"));
        assert!(!matches_engine_range("^1.95.0", "1.94.0-insider"));
        assert!(matches_engine_range(">=1.95.0-beta.2", "1.95.0-beta.2"));
        assert!(matches_engine_range(">=1.95.0-beta.2", "1.95.0"));
        assert!(!matches_engine_range(">=1.95.0-beta.2", "1.95.0-beta.1"));
        assert!(matches_engine_range("^1.90.0 || ^1.95.0", "1.96.0"));
    }

    #[test]
    fn xml_extracts_target_platform_and_engine() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<PackageManifest Version="2.0.0">
  <Metadata>
    <!-- <Identity TargetPlatform="linux-x64" /> -->
    <Identity Language="en-US" Id="demo" Version="1.0.0" TargetPlatform="win32-x64" />
    <Properties>
      <Property Value="^1.95.0" Id="Microsoft.VisualStudio.Code.Engine" />
    </Properties>
  </Metadata>
</PackageManifest>"#;
        assert_eq!(extract_target_platform(xml).as_deref(), Some("win32-x64"));
        assert_eq!(extract_vsix_engine(xml).as_deref(), Some("^1.95.0"));

        let missing = concat!(
            r#"<PackageManifest><Metadata>"#,
            r#"<Identity Id="demo" /></Metadata></PackageManifest>"#
        );
        assert_eq!(extract_target_platform(missing), None);
        assert_eq!(extract_vsix_engine(missing), None);
    }

    #[test]
    fn target_platform_matching() {
        assert!(matches_target_platform("universal", "win32-x64"));
        assert!(matches_target_platform("web", "win32-arm64"));
        assert!(matches_target_platform("win32-x64", "win32-x64"));
        assert!(matches_target_platform("WIN32-ARM64", "win32-arm64"));
        assert!(!matches_target_platform("linux-x64", "win32-x64"));
        assert!(!matches_target_platform("win32-arm64", "win32-x64"));
    }

    #[test]
    fn check_compatibility_end_to_end_stored_and_deflated() {
        let pkg = concat!(
            r#"{"publisher":"acme","name":"ext","version":"1.2.3","#,
            r#""engines":{"vscode":"^1.95.0"}}"#
        )
        .as_bytes();
        let xml = concat!(
            r#"<PackageManifest><Metadata>"#,
            r#"<Identity Id="ext" TargetPlatform="win32-x64" />"#,
            r#"</Metadata></PackageManifest>"#
        )
        .as_bytes();
        let stored_vsix = archive_many(&[
            ("extension/package.json", pkg, 0, pkg),
            ("extension.vsixmanifest", xml, 0, xml),
        ]);
        let ok = check_compatibility_bytes(&stored_vsix, Some("1.96.0"), "win32-x64").unwrap();
        assert_eq!(ok.extension_id.as_deref(), Some("acme.ext"));
        assert_eq!(ok.version.as_deref(), Some("1.2.3"));
        assert_eq!(ok.engine_range.as_deref(), Some("^1.95.0"));
        assert_eq!(ok.target_platform.as_deref(), Some("win32-x64"));

        let pkg_def = deflate(pkg);
        let xml_def = deflate(xml);
        let deflated_vsix = archive_many(&[
            ("extension/package.json", pkg, 8, &pkg_def),
            ("extension.vsixmanifest", xml, 8, &xml_def),
        ]);
        let err =
            check_compatibility_bytes(&deflated_vsix, Some("1.94.0"), "win32-arm64").unwrap_err();
        let message = err.to_string();
        assert!(message.contains("acme.ext"));
        assert!(message.contains("^1.95.0"));
        assert!(message.contains("1.94.0"));
        assert!(message.contains("win32-x64"));
        assert!(message.contains("win32-arm64"));
        assert_eq!(
            err,
            VsixCompatError::Incompatible {
                extension_id: Some("acme.ext".to_owned()),
                issues: vec![
                    VsixIncompatibility::EngineVersion {
                        required: "^1.95.0".to_owned(),
                        host: "1.94.0".to_owned(),
                    },
                    VsixIncompatibility::TargetPlatform {
                        required: "win32-x64".to_owned(),
                        host: "win32-arm64".to_owned(),
                    },
                ],
            }
        );

        let fallback_pkg = br#"{"publisher":"acme","name":"xmlonly","version":"0.1.0"}"#;
        let fallback_xml = concat!(
            r#"<PackageManifest><Metadata>"#,
            r#"<Identity Id="xmlonly" TargetPlatform="universal" />"#,
            r#"<Properties><Property Id="Microsoft.VisualStudio.Code.Engine" "#,
            r#"Value=">=1.100.0" /></Properties>"#,
            r#"</Metadata></PackageManifest>"#
        )
        .as_bytes();
        let fallback_vsix = archive_many(&[
            ("extension/package.json", fallback_pkg, 0, fallback_pkg),
            ("extension.vsixmanifest", fallback_xml, 0, fallback_xml),
        ]);
        assert!(check_compatibility_bytes(&fallback_vsix, Some("1.99.0"), "win32-x64").is_err());
        assert!(check_compatibility_bytes(&fallback_vsix, Some("1.100.0"), "win32-arm64").is_ok());
    }
    #[test]
    fn matches_engine_range_handles_spaced_comparators_and_hyphen_ranges() {
        assert!(matches_engine_range(">= 1.90.0 < 2.0.0", "1.95.0"));
        assert!(!matches_engine_range(">= 1.90.0 < 2.0.0", "1.89.9"));
        assert!(!matches_engine_range(">= 1.90.0 < 2.0.0", "2.0.0"));
        assert!(matches_engine_range("^ 1.85.0", "1.99.0"));
        assert!(!matches_engine_range("^ 1.85.0", "1.84.9"));
        assert!(matches_engine_range("1.80.0 - 1.95.0", "1.80.0"));
        assert!(matches_engine_range("1.80.0 - 1.95.0", "1.95.0"));
        assert!(!matches_engine_range("1.80.0 - 1.95.0", "1.79.9"));
        assert!(!matches_engine_range("1.80.0 - 1.95.0", "1.95.1"));
        assert!(matches_engine_range("1.80 - 1.95", "1.95.9"));
        assert!(!matches_engine_range("1.80 - 1.95", "1.96.0"));
    }
}
