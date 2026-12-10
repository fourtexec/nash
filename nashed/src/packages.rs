//! Remote `.nap` package registry client for `github.com/fourtexec/nash-packages`.
//!
//! Expected repository layout:
//!   manifest.yaml
//!     remotemainfolder: "packages"
//!     requiredlatestversionofnashed: 1.0.0
//!
//!   <remotemainfolder>/<package>/manifest.yaml
//!     versions:
//!       latest: 1.0.0
//!       others:
//!         stable:
//!           - 1.0.0
//!         dev:
//!           - dev
//!     info:
//!       description: "..."
//!       package: <package>
//!
//!   <remotemainfolder>/<package>/<version>/<package>.nap

use crate::plugin::{self, PluginManifest};
use crate::release::{self, Fetcher, Json};
use crate::sys;
use std::cmp::Ordering;
use std::path::Path;

pub const DEFAULT_PACKAGES_URL: &str =
    "https://raw.githubusercontent.com/fourtexec/nash-packages/main";
pub const DEFAULT_PACKAGES_API_URL: &str =
    "https://api.github.com/repos/fourtexec/nash-packages";

const RESERVED_NAMES: &[&str] = &["dev", "stable", "latest", "nash", "nashed"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryManifest {
    pub remote_main_folder: String,
    pub required_nashed_version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageManifest {
    pub package: String,
    pub description: String,
    pub latest: Option<String>,
    pub stable_versions: Vec<String>,
    pub dev_versions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageSpec {
    pub name: String,
    pub version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallTarget {
    /// Install `nash` itself (None = latest stable, Some("dev"), Some("1.0.1"), etc.).
    Nash(Option<String>),
    /// Install a local `nash` binary from a filesystem path.
    LocalNashBinary(String),
    /// Install a local `.nap` plugin archive from a filesystem path.
    LocalPlugin(String),
    /// Install a remote plugin package from `fourtexec/nash-packages`.
    RemotePlugin(PackageSpec),
}

pub fn packages_base_url() -> Result<String, String> {
    let url = std::env::var("NASH_PACKAGES_URL")
        .ok()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| DEFAULT_PACKAGES_URL.to_string());
    let url = url.trim_end_matches('/').to_string();
    release::validate_https_url(&url)?;
    Ok(url)
}

pub fn packages_api_url() -> Result<String, String> {
    let url = std::env::var("NASH_PACKAGES_API_URL")
        .ok()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| DEFAULT_PACKAGES_API_URL.to_string());
    let url = url.trim_end_matches('/').to_string();
    release::validate_https_url(&url)?;
    Ok(url)
}

/// Validate a remote package name (no path traversal, no `@`, not a reserved channel/binary name).
pub fn is_valid_package_name(name: &str) -> bool {
    if !plugin::is_valid_plugin_name(name) {
        return false;
    }
    if RESERVED_NAMES.iter().any(|&r| r == name) {
        return false;
    }
    true
}

/// Validate a single URL path segment (such as a version directory name).
pub fn is_safe_path_segment(seg: &str) -> bool {
    if seg.is_empty() || seg.len() > 64 || seg == "." || seg == ".." || seg.contains("..") {
        return false;
    }
    seg.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'))
}

/// Validate a relative folder path from the root manifest (e.g. `"packages"` or `"v1/packages"`).
fn sanitize_remote_folder(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Err("remotemainfolder in manifest.yaml cannot be empty".into());
    }
    if trimmed.contains('\\') || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(format!("invalid remotemainfolder `{}` in manifest.yaml", raw));
    }
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if !is_safe_path_segment(seg) {
            return Err(format!("unsafe remotemainfolder `{}` in manifest.yaml", raw));
        }
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

/// Parse `<name>` or `<name>@<version>` into a validated `PackageSpec`.
pub fn parse_package_spec(raw: &str) -> Result<PackageSpec, String> {
    if let Some((name, ver)) = raw.split_once('@') {
        if ver.contains('@') {
            return Err(format!("invalid package specifier `{}'", raw));
        }
        if !is_valid_package_name(name) {
            return Err(format!("invalid package name `{}'", name));
        }
        if ver.is_empty() || !is_safe_path_segment(ver) {
            return Err(format!("invalid package version `{}' in `{}'", ver, raw));
        }
        Ok(PackageSpec {
            name: name.to_string(),
            version: Some(ver.to_string()),
        })
    } else {
        if !is_valid_package_name(raw) {
            return Err(format!("invalid package name `{}'", raw));
        }
        Ok(PackageSpec {
            name: raw.to_string(),
            version: None,
        })
    }
}

/// Returns true if `arg` looks like a malformed `nash` version attempt
/// (e.g. `1.0.bad` or `v1.x`) rather than a plugin package name.
fn looks_like_bad_version(arg: &str) -> bool {
    let bytes = arg.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if bytes[0].is_ascii_digit() {
        return true;
    }
    if bytes[0] == b'v' && bytes.len() >= 2 && bytes[1].is_ascii_digit() {
        return true;
    }
    false
}

/// Classify a single positional argument to `nashed install`.
pub fn classify_install_target(arg: &str) -> Result<InstallTarget, String> {
    if arg.is_empty() {
        return Err("empty install target".into());
    }

    // If `@` appears before any `/` (and this isn't a `.nap` path), treat it as
    // a `name@version` specifier rather than a local filesystem path so malformed
    // versions like `bookmarks@../evil` are rejected cleanly.
    let is_at_spec = arg
        .split_once('@')
        .map(|(before, _)| !before.contains('/') && !arg.ends_with(".nap"))
        .unwrap_or(false);

    // Explicit filesystem path (contains '/').
    if !is_at_spec && arg.contains('/') {
        if arg.ends_with(".nap") {
            return Ok(InstallTarget::LocalPlugin(arg.to_string()));
        }
        return Ok(InstallTarget::LocalNashBinary(arg.to_string()));
    }

    // Local `.nap` archive in the current directory.
    if arg.ends_with(".nap") {
        return Ok(InstallTarget::LocalPlugin(arg.to_string()));
    }

    // Reserved channel and binary names.
    match arg {
        "stable" | "latest" | "nash" => return Ok(InstallTarget::Nash(Some("stable".into()))),
        "dev" => return Ok(InstallTarget::Nash(Some("dev".into()))),
        "nashed" => {
            return Err("to update nashed itself, run `nashed update self'".into());
        }
        _ => {}
    }

    // Explicit `nash@<version>` syntax.
    if let Some(rest) = arg.strip_prefix("nash@") {
        if rest == "stable" || rest == "latest" {
            return Ok(InstallTarget::Nash(Some("stable".into())));
        }
        if rest == "dev" {
            return Ok(InstallTarget::Nash(Some("dev".into())));
        }
        if release::dev_number(rest).is_some() || release::parse_version_strict(rest).is_some() {
            return Ok(InstallTarget::Nash(Some(rest.to_string())));
        }
        return Err(format!(
            "`{}' is not a version (1.0.1, dev7), `dev' or `stable'",
            rest
        ));
    }

    // Exact `nash` version (`1.0.1`, `v1.0.1`, `dev7`).
    if release::dev_number(arg).is_some() || release::parse_version_strict(arg).is_some() {
        return Ok(InstallTarget::Nash(Some(arg.to_string())));
    }

    // Reject obvious malformed version numbers cleanly instead of hitting the package registry.
    if !arg.contains('@') && looks_like_bad_version(arg) {
        return Err(format!(
            "`{}' is not a version (1.0.1, dev7), `dev' or `stable'",
            arg
        ));
    }

    // Otherwise treat as a package (or `package@version`) from fourtexec/nash-packages.
    parse_package_spec(arg).map(InstallTarget::RemotePlugin)
}

/// Strip YAML `#` comments that appear outside single or double quotes.
fn strip_yaml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            continue;
        }
        let at_scalar_start = i == 0
            || bytes[i - 1].is_ascii_whitespace()
            || matches!(bytes[i - 1], b':' | b'[' | b',' | b'-');
        match b {
            b'"' if at_scalar_start => in_double = true,
            b'\'' if at_scalar_start => in_single = true,
            b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => {
                return &line[..i];
            }
            _ => {}
        }
    }
    line
}

fn unquote_yaml_scalar(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(String::new());
    }
    if let Some(inner) = s.strip_prefix('"') {
        let Some(body) = inner.strip_suffix('"') else {
            return Err("unterminated double-quoted string in manifest.yaml".into());
        };
        let mut out = String::with_capacity(body.len());
        let mut chars = body.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => return Err("unterminated escape in manifest.yaml".into()),
                }
            } else {
                out.push(c);
            }
        }
        return Ok(out);
    }
    if let Some(inner) = s.strip_prefix('\'') {
        let Some(body) = inner.strip_suffix('\'') else {
            return Err("unterminated single-quoted string in manifest.yaml".into());
        };
        return Ok(body.replace("''", "'"));
    }
    Ok(s.to_string())
}

/// Split a YAML `key: value` line on the first `:` that is at end-of-line or followed by whitespace.
fn split_yaml_kv(trimmed: &str) -> Option<(&str, &str)> {
    let bytes = trimmed.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b':' && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) {
            let key = trimmed[..i].trim();
            let val = trimmed[i + 1..].trim();
            if !key.is_empty() {
                return Some((key, val));
            }
        }
    }
    None
}

/// Parse the root `manifest.yaml` of `fourtexec/nash-packages`.
pub fn parse_registry_manifest(text: &str) -> Result<RegistryManifest, String> {
    let mut remote_main_folder = String::from("packages");
    let mut required_nashed_version: Option<String> = None;

    for (idx, raw_line) in text.lines().enumerate() {
        let clean = strip_yaml_comment(raw_line.trim_end_matches('\r')).trim();
        if clean.is_empty() {
            continue;
        }
        let Some((key, val_raw)) = split_yaml_kv(clean) else {
            continue;
        };
        let val = unquote_yaml_scalar(val_raw)
            .map_err(|e| format!("manifest.yaml:{}: {}", idx + 1, e))?;
        match key.to_ascii_lowercase().as_str() {
            "remotemainfolder" => {
                remote_main_folder = sanitize_remote_folder(&val)?;
            }
            "requiredlatestversionofnashed" => {
                if !val.is_empty() {
                    required_nashed_version = Some(val);
                }
            }
            _ => {}
        }
    }

    Ok(RegistryManifest {
        remote_main_folder,
        required_nashed_version,
    })
}

/// Parse a per-package `manifest.yaml` inside `<remotemainfolder>/<package>/manifest.yaml`.
pub fn parse_package_manifest(text: &str, fallback_package: &str) -> Result<PackageManifest, String> {
    let mut package: Option<String> = None;
    let mut description = String::new();
    let mut latest: Option<String> = None;
    let mut stable_versions: Vec<String> = Vec::new();
    let mut dev_versions: Vec<String> = Vec::new();

    let mut stack: Vec<(usize, String)> = Vec::new();

    for (idx, raw_line) in text.lines().enumerate() {
        let no_cr = raw_line.trim_end_matches('\r');
        let no_comment = strip_yaml_comment(no_cr);
        let trimmed = no_comment.trim();
        if trimmed.is_empty() {
            continue;
        }

        let indent = no_comment.bytes().take_while(|&b| b == b' ').count();
        let seq_item = trimmed
            .strip_prefix('-')
            .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace));

        while let Some(&(top_indent, _)) = stack.last() {
            let should_pop = if seq_item.is_some() {
                top_indent > indent
            } else {
                top_indent >= indent
            };
            if should_pop {
                stack.pop();
            } else {
                break;
            }
        }

        if let Some(item_raw) = seq_item {
            let item = unquote_yaml_scalar(item_raw)
                .map_err(|e| format!("manifest.yaml:{}: {}", idx + 1, e))?;
            if !item.is_empty() {
                let path: Vec<&str> = stack.iter().map(|(_, k)| k.as_str()).collect();
                match path.as_slice() {
                    ["versions", "others", "stable"] | ["versions", "stable"] => {
                        stable_versions.push(item);
                    }
                    ["versions", "others", "dev"] | ["versions", "dev"] => {
                        dev_versions.push(item);
                    }
                    _ => {}
                }
            }
            continue;
        }

        let Some((key, val_raw)) = split_yaml_kv(trimmed) else {
            continue;
        };
        let key_lc = key.to_ascii_lowercase();

        if val_raw.is_empty() {
            stack.push((indent, key_lc));
            continue;
        }

        let mut path: Vec<&str> = stack.iter().map(|(_, k)| k.as_str()).collect();
        path.push(key_lc.as_str());

        let is_list_path = matches!(
            path.as_slice(),
            ["versions", "others", "stable"]
                | ["versions", "stable"]
                | ["versions", "others", "dev"]
                | ["versions", "dev"]
        );

        // Handle inline YAML lists such as `stable: [1.0.0, 1.1.0]` only for list fields.
        if is_list_path {
            if let Some(inner) = val_raw.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                let mut items = Vec::new();
                for part in inner.split(',') {
                    let item = unquote_yaml_scalar(part)
                        .map_err(|e| format!("manifest.yaml:{}: {}", idx + 1, e))?;
                    if !item.is_empty() {
                        items.push(item);
                    }
                }
                match path.as_slice() {
                    ["versions", "others", "stable"] | ["versions", "stable"] => {
                        stable_versions.extend(items);
                    }
                    ["versions", "others", "dev"] | ["versions", "dev"] => {
                        dev_versions.extend(items);
                    }
                    _ => {}
                }
                continue;
            }
        }

        let val = unquote_yaml_scalar(val_raw)
            .map_err(|e| format!("manifest.yaml:{}: {}", idx + 1, e))?;

        match path.as_slice() {
            ["versions", "latest"] | ["latest"] => {
                if !val.is_empty() {
                    latest = Some(val);
                }
            }
            ["info", "description"] | ["description"] => {
                description = val;
            }
            ["info", "package"] | ["package"] => {
                if !val.is_empty() {
                    package = Some(val);
                }
            }
            _ => {}
        }
    }

    let resolved_package = package.unwrap_or_else(|| fallback_package.to_string());
    if !plugin::is_valid_plugin_name(&resolved_package) {
        return Err(format!(
            "invalid package name `{}' in package manifest.yaml",
            resolved_package
        ));
    }

    Ok(PackageManifest {
        package: resolved_package,
        description,
        latest,
        stable_versions,
        dev_versions,
    })
}

/// Compare two parsed version vectors with trailing-zero padding (e.g. `1.1` == `1.1.0`).
fn cmp_version_parts(a: &[u64], b: &[u64]) -> Ordering {
    let n = a.len().max(b.len());
    for i in 0..n {
        let av = a.get(i).copied().unwrap_or(0);
        let bv = b.get(i).copied().unwrap_or(0);
        match av.cmp(&bv) {
            Ordering::Equal => continue,
            ord => return ord,
        }
    }
    Ordering::Equal
}

/// Verify that the running `nashed` version satisfies `requiredlatestversionofnashed`.
pub fn check_min_nashed(current: &str, required: &str) -> Result<(), String> {
    if current.starts_with("dev") {
        return Ok(());
    }
    let Some(req) = release::parse_version(required) else {
        return Err(format!(
            "invalid requiredlatestversionofnashed `{}` in registry manifest",
            required
        ));
    };
    let Some(cur) = release::parse_version(current) else {
        return Ok(());
    };
    if cmp_version_parts(&cur, &req) == Ordering::Less {
        return Err(format!(
            "package registry requires nashed >= {} (you have {}); run `nashed update self'",
            required, current
        ));
    }
    Ok(())
}

/// Collect all available versions of a package for error reporting.
fn available_versions(manifest: &PackageManifest) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |v: &str| {
        if !v.is_empty() && !out.iter().any(|existing: &String| existing == v) {
            out.push(v.to_string());
        }
    };
    if let Some(ref l) = manifest.latest {
        push_unique(l);
    }
    for v in &manifest.stable_versions {
        push_unique(v);
    }
    for v in &manifest.dev_versions {
        push_unique(v);
    }
    out
}

/// Resolve the target version folder name from a `PackageManifest`.
pub fn resolve_package_version(
    manifest: &PackageManifest,
    want: Option<&str>,
) -> Result<String, String> {
    let chosen = match want {
        None | Some("latest") | Some("stable") => manifest
            .latest
            .clone()
            .or_else(|| manifest.stable_versions.first().cloned())
            .ok_or_else(|| {
                format!(
                    "package `{}' has no stable version listed in manifest.yaml",
                    manifest.package
                )
            })?,
        Some("dev") => {
            if manifest.dev_versions.iter().any(|v| v == "dev") {
                "dev".to_string()
            } else if let Some(best) = manifest
                .dev_versions
                .iter()
                .max_by_key(|v| release::dev_number(v).unwrap_or(0))
            {
                best.clone()
            } else {
                return Err(format!(
                    "package `{}' has no dev version listed in manifest.yaml",
                    manifest.package
                ));
            }
        }
        Some(exact) => {
            let trimmed = exact.strip_prefix('v').unwrap_or(exact);
            let all = available_versions(manifest);
            if let Some(found) = all.iter().find(|v| v.as_str() == exact || v.as_str() == trimmed) {
                found.clone()
            } else {
                let avail = if all.is_empty() {
                    "none".to_string()
                } else {
                    all.join(", ")
                };
                return Err(format!(
                    "package `{}' has no version `{}' (available: {})",
                    manifest.package, exact, avail
                ));
            }
        }
    };

    if !is_safe_path_segment(&chosen) {
        return Err(format!(
            "unsafe version `{}' in manifest.yaml for package `{}'",
            chosen, manifest.package
        ));
    }

    Ok(chosen)
}

fn is_not_found_error(err: &str) -> bool {
    err.contains("404") || err.contains("Not Found")
}

/// Check if an installed plugin already satisfies the requested version, or whether we should upgrade.
fn check_existing_installation(
    plugins_dir: &Path,
    pkg_name: &str,
    target_version: &str,
    is_channel: bool,
    force: bool,
) -> Result<Option<String>, String> {
    let enabled = plugins_dir.join(format!("{}.nap", pkg_name));
    let disabled = plugins_dir.join(format!("{}.nap.disabled", pkg_name));
    if !enabled.exists() && !disabled.exists() {
        return Ok(None);
    }
    if force {
        return Ok(None);
    }

    if enabled.is_file() {
        if let Ok((_, installed)) = plugin::inspect_nap(&enabled) {
            if installed.version == target_version && target_version != "dev" {
                return Ok(Some(format!(
                    "plugin {} {} is already installed at {}",
                    installed.name,
                    installed.version,
                    enabled.display()
                )));
            }
            if is_channel && target_version != "dev" {
                if let (Some(cur_v), Some(new_v)) = (
                    release::parse_version(&installed.version),
                    release::parse_version(target_version),
                ) {
                    if cmp_version_parts(&new_v, &cur_v) == Ordering::Greater {
                        return Ok(None);
                    }
                    if cmp_version_parts(&cur_v, &new_v) != Ordering::Less {
                        return Ok(Some(format!(
                            "plugin {} {} is already installed at {}",
                            installed.name,
                            installed.version,
                            enabled.display()
                        )));
                    }
                }
            }
            return Err(format!(
                "plugin `{}' ({}) is already installed (use --force to overwrite)",
                installed.name, installed.version
            ));
        }
    }

    Err(format!(
        "plugin `{}' is already installed (use --force to overwrite)",
        pkg_name
    ))
}

/// Fetch root registry manifest and validate `nashed` compatibility.
fn fetch_registry_manifest(fetch: &Fetcher, base_url: &str) -> Result<RegistryManifest, String> {
    let manifest_url = format!("{}/manifest.yaml", base_url);
    let text = fetch
        .text(&manifest_url)
        .map_err(|e| format!("cannot fetch registry manifest from {}: {}", manifest_url, e))?;
    let reg = parse_registry_manifest(&text)?;
    if let Some(ref req) = reg.required_nashed_version {
        check_min_nashed(crate::version(), req)?;
    }
    Ok(reg)
}

/// Download, validate, and install a single package from `fourtexec/nash-packages`.
pub fn install_remote_package(
    fetch: &Fetcher,
    base_url: &str,
    reg: &RegistryManifest,
    spec: &PackageSpec,
    force: bool,
    nash_ver: Option<&str>,
    ctx: &str,
) -> Result<(), String> {
    let pkg_manifest_url = format!(
        "{}/{}/{}/manifest.yaml",
        base_url, reg.remote_main_folder, spec.name
    );
    let pkg_manifest_text = fetch.text(&pkg_manifest_url).map_err(|e| {
        if is_not_found_error(&e) {
            format!("package `{}' not found in fourtexec/nash-packages", spec.name)
        } else {
            format!("cannot fetch manifest for `{}': {}", spec.name, e)
        }
    })?;
    let pkg_manifest = parse_package_manifest(&pkg_manifest_text, &spec.name)?;
    if pkg_manifest.package != spec.name {
        return Err(format!(
            "package manifest mismatch: requested `{}' but manifest declares `{}'",
            spec.name, pkg_manifest.package
        ));
    }

    let resolved_version = resolve_package_version(&pkg_manifest, spec.version.as_deref())?;
    let is_channel = matches!(spec.version.as_deref(), None | Some("latest") | Some("stable"));

    let dir = plugin::plugins_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return Err(format!("{}: {}", dir.display(), e));
    }

    if let Some(already_msg) =
        check_existing_installation(&dir, &spec.name, &resolved_version, is_channel, force)?
    {
        println!("{}", already_msg);
        return Ok(());
    }

    let nap_url = format!(
        "{}/{}/{}/{}/{}.nap",
        base_url, reg.remote_main_folder, spec.name, resolved_version, spec.name
    );
    release::validate_https_url(&nap_url)?;

    let dir_str = dir.to_string_lossy();
    let tmp_prefix = format!(".{}.nap.dl.", spec.name);
    let (tmp_path, tmp_file) = sys::create_temp_file(&dir_str, &tmp_prefix, 0o644)
        .map_err(|e| format!("failed to create temp file in {}: {}", dir.display(), e))?;
    drop(tmp_file);

    let cleanup = |msg: String| -> String {
        let _ = std::fs::remove_file(&tmp_path);
        msg
    };

    println!(
        "downloading plugin {} ({}) from fourtexec/nash-packages",
        spec.name, resolved_version
    );
    if let Err(e) = fetch.file(&nap_url, &tmp_path) {
        let msg = if is_not_found_error(&e) {
            format!(
                "archive `{}.nap' for version `{}' not found in fourtexec/nash-packages",
                spec.name, resolved_version
            )
        } else {
            format!("cannot download {}: {}", nap_url, e)
        };
        return Err(cleanup(msg));
    }

    let (_, nap_manifest): (_, PluginManifest) =
        match plugin::inspect_nap_with_fallback(Path::new(&tmp_path), &spec.name) {
        Ok(v) => v,
        Err(e) => {
            return Err(cleanup(format!(
                "downloaded archive for `{}' is invalid: {}",
                spec.name, e
            )));
        }
    };

    if nap_manifest.name != spec.name {
        return Err(cleanup(format!(
            "downloaded archive declares plugin `{}' instead of `{}'",
            nap_manifest.name, spec.name
        )));
    }

    if let (Some(ref req), Some(cur)) = (&nap_manifest.min_nash, nash_ver) {
        if let Err(e) = plugin::check_min_nash(cur, req) {
            return Err(cleanup(format!("{}: {}", spec.name, e)));
        }
    }

    let dest = dir.join(format!("{}.nap", nap_manifest.name));
    let disabled = dir.join(format!("{}.nap.disabled", nap_manifest.name));
    let had_prev = dest
        .is_file()
        .then(|| plugin::inspect_nap(&dest).ok().map(|(_, m)| m.version))
        .flatten();

    if let Err(e) = std::fs::rename(&tmp_path, &dest) {
        return Err(cleanup(format!(
            "{}: failed to install `{}': {}",
            ctx, nap_manifest.name, e
        )));
    }
    let _ = std::fs::remove_file(&disabled);
    let cache = dir.join(".cache").join(&nap_manifest.name);
    if cache.exists() {
        let _ = std::fs::remove_dir_all(&cache);
    }

    match had_prev {
        Some(old_ver) if old_ver != nap_manifest.version => {
            println!(
                "updated plugin {} from {} to {} -> {}",
                nap_manifest.name,
                old_ver,
                nap_manifest.version,
                dest.display()
            );
        }
        _ => {
            println!(
                "installed plugin {} {} -> {}",
                nap_manifest.name,
                nap_manifest.version,
                dest.display()
            );
        }
    }
    Ok(())
}

/// Install one or more remote packages from `fourtexec/nash-packages`.
pub fn install_remote_packages(specs: &[PackageSpec], force: bool, ctx: &str) -> i32 {
    let base_url = match packages_base_url() {
        Ok(u) => u,
        Err(e) => {
            eprintln!("{}: {}", ctx, e);
            return 2;
        }
    };
    let fetch = match Fetcher::new() {
        Some(f) => f,
        None => {
            eprintln!("{}: needs curl or wget", ctx);
            return 1;
        }
    };
    let reg = match fetch_registry_manifest(&fetch, &base_url) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{}: {}", ctx, e);
            return 1;
        }
    };

    let nash_ver = plugin::installed_nash_version();
    let mut code = 0;
    for spec in specs {
        if let Err(e) = install_remote_package(
            &fetch,
            &base_url,
            &reg,
            spec,
            force,
            nash_ver.as_deref(),
            ctx,
        ) {
            eprintln!("{}: {}", ctx, e);
            code = 1;
        }
    }
    code
}

/// Extract directory names from a GitHub Contents API JSON array response.
pub fn parse_github_package_dirs(json: &Json) -> Vec<String> {
    let mut names = Vec::new();
    if let Json::Arr(items) = json {
        for item in items {
            if item.str("type") == Some("dir") {
                if let Some(name) = item.str("name") {
                    if is_valid_package_name(name) {
                        names.push(name.to_string());
                    }
                }
            }
        }
    }
    names.sort();
    names
}

/// List available packages in `github.com/fourtexec/nash-packages`, optionally filtered by `query`.
pub fn cmd_list_packages(query: Option<&str>, ctx: &str) -> i32 {
    let base_url = match packages_base_url() {
        Ok(u) => u,
        Err(e) => {
            eprintln!("{}: {}", ctx, e);
            return 2;
        }
    };
    let api_url = match packages_api_url() {
        Ok(u) => u,
        Err(e) => {
            eprintln!("{}: {}", ctx, e);
            return 2;
        }
    };
    let fetch = match Fetcher::new() {
        Some(f) => f,
        None => {
            eprintln!("{}: needs curl or wget", ctx);
            return 1;
        }
    };
    let reg = match fetch_registry_manifest(&fetch, &base_url) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{}: {}", ctx, e);
            return 1;
        }
    };

    let endpoint = format!("contents/{}", reg.remote_main_folder);
    let listing = match fetch.json(&api_url, &endpoint) {
        Ok(j) => j,
        Err(e) => {
            eprintln!(
                "{}: cannot list packages from fourtexec/nash-packages: {}",
                ctx, e
            );
            return 1;
        }
    };

    let dirs = parse_github_package_dirs(&listing);
    let q_lc = query.map(|q| q.to_ascii_lowercase());

    struct Row {
        name: String,
        latest: String,
        description: String,
    }

    let mut rows = Vec::new();
    for name in dirs {
        let pkg_url = format!("{}/{}/{}/manifest.yaml", base_url, reg.remote_main_folder, name);
        let (latest, description) = match fetch
            .text(&pkg_url)
            .and_then(|t| parse_package_manifest(&t, &name))
        {
            Ok(m) => (
                m.latest
                    .or_else(|| m.stable_versions.first().cloned())
                    .unwrap_or_else(|| "-".into()),
                m.description,
            ),
            Err(_) => ("-".into(), String::new()),
        };

        if let Some(ref q) = q_lc {
            let hit = name.to_ascii_lowercase().contains(q)
                || description.to_ascii_lowercase().contains(q);
            if !hit {
                continue;
            }
        }
        rows.push(Row {
            name,
            latest,
            description,
        });
    }

    if rows.is_empty() {
        match query {
            Some(q) => println!("no packages matching `{}' in fourtexec/nash-packages", q),
            None => println!("no packages available in fourtexec/nash-packages"),
        }
        return 0;
    }

    let name_w = rows.iter().map(|r| r.name.len()).max().unwrap_or(7).max(7);
    let ver_w = rows.iter().map(|r| r.latest.len()).max().unwrap_or(6).max(6);
    println!(
        "{:<nw$}  {:<vw$}  {}",
        "PACKAGE",
        "LATEST",
        "DESCRIPTION",
        nw = name_w,
        vw = ver_w
    );
    for r in rows {
        println!(
            "{:<nw$}  {:<vw$}  {}",
            r.name,
            r.latest,
            r.description,
            nw = name_w,
            vw = ver_w
        );
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_registry_manifest() {
        let raw = "remotemainfolder: \"packages\"\nrequiredlatestversionofnashed: 1.0.0\n";
        let m = parse_registry_manifest(raw).unwrap();
        assert_eq!(m.remote_main_folder, "packages");
        assert_eq!(m.required_nashed_version.as_deref(), Some("1.0.0"));

        assert!(parse_registry_manifest("remotemainfolder: \"../evil\"\n").is_err());
        assert!(parse_registry_manifest("remotemainfolder: \"\"\n").is_err());
    }

    #[test]
    fn parses_real_bookmarks_manifest() {
        let raw = "\
versions:
  latest: 1.0.0
  others:
    stable:
      - 1.0.0
    dev:
      - dev
info:
  description: \"Free bookmarks extension for nash which add bookmarks\"
  package: bookmarks # package mustn't start with \"v\", be \"dev\", \"latest\", \"nash\", \"nashed\", contain profane language, digits and \"@\"
";
        let m = parse_package_manifest(raw, "fallback").unwrap();
        assert_eq!(m.package, "bookmarks");
        assert_eq!(
            m.description,
            "Free bookmarks extension for nash which add bookmarks"
        );
        assert_eq!(m.latest.as_deref(), Some("1.0.0"));
        assert_eq!(m.stable_versions, vec!["1.0.0"]);
        assert_eq!(m.dev_versions, vec!["dev"]);

        assert_eq!(resolve_package_version(&m, None).unwrap(), "1.0.0");
        assert_eq!(resolve_package_version(&m, Some("latest")).unwrap(), "1.0.0");
        assert_eq!(resolve_package_version(&m, Some("1.0.0")).unwrap(), "1.0.0");
        assert_eq!(resolve_package_version(&m, Some("v1.0.0")).unwrap(), "1.0.0");
        assert_eq!(resolve_package_version(&m, Some("dev")).unwrap(), "dev");
        assert!(resolve_package_version(&m, Some("9.9.9")).is_err());
    }

    #[test]
    fn classifies_install_targets() {
        assert_eq!(
            classify_install_target("stable").unwrap(),
            InstallTarget::Nash(Some("stable".into()))
        );
        assert_eq!(
            classify_install_target("dev").unwrap(),
            InstallTarget::Nash(Some("dev".into()))
        );
        assert_eq!(
            classify_install_target("1.0.1").unwrap(),
            InstallTarget::Nash(Some("1.0.1".into()))
        );
        assert_eq!(
            classify_install_target("v1.0.1").unwrap(),
            InstallTarget::Nash(Some("v1.0.1".into()))
        );
        assert_eq!(
            classify_install_target("dev7").unwrap(),
            InstallTarget::Nash(Some("dev7".into()))
        );
        assert_eq!(
            classify_install_target("./target/release/nash").unwrap(),
            InstallTarget::LocalNashBinary("./target/release/nash".into())
        );
        assert_eq!(
            classify_install_target("./bookmarks.nap").unwrap(),
            InstallTarget::LocalPlugin("./bookmarks.nap".into())
        );
        assert_eq!(
            classify_install_target("bookmarks.nap").unwrap(),
            InstallTarget::LocalPlugin("bookmarks.nap".into())
        );
        assert_eq!(
            classify_install_target("bookmarks").unwrap(),
            InstallTarget::RemotePlugin(PackageSpec {
                name: "bookmarks".into(),
                version: None,
            })
        );
        assert_eq!(
            classify_install_target("bookmarks@1.0.0").unwrap(),
            InstallTarget::RemotePlugin(PackageSpec {
                name: "bookmarks".into(),
                version: Some("1.0.0".into()),
            })
        );
        assert_eq!(
            classify_install_target("bookmarks@dev").unwrap(),
            InstallTarget::RemotePlugin(PackageSpec {
                name: "bookmarks".into(),
                version: Some("dev".into()),
            })
        );

        assert!(classify_install_target("nashed").is_err());
        assert!(classify_install_target("1.0.bad").is_err());
        assert!(classify_install_target("v1.0.bad").is_err());
        assert!(classify_install_target("bookmarks@../evil").is_err());
        assert!(classify_install_target("bookmarks@").is_err());
        assert!(classify_install_target("@1.0.0").is_err());
    }

    #[test]
    fn min_nashed_version_checks() {
        assert!(check_min_nashed("1.1.0", "1.0.0").is_ok());
        assert!(check_min_nashed("1.0.0", "1.0.0").is_ok());
        assert!(check_min_nashed("1.0.0", "1.1.0").is_err());
        assert!(check_min_nashed("dev5", "9.9.9").is_ok());
    }

    #[test]
    fn github_directory_listing_parsing() {
        let raw = r#"[
            {"name": "bookmarks", "type": "dir"},
            {"name": "README.md", "type": "file"},
            {"name": "../bad", "type": "dir"},
            {"name": "dev", "type": "dir"}
        ]"#;
        let json = release::parse_json(raw).unwrap();
        assert_eq!(parse_github_package_dirs(&json), vec!["bookmarks"]);
    }
}
