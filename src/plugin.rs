//! Runtime loader for `.nap` plugin archives in `nash`.
//!
//! Plugin installation and management are handled by `nashed plugin ...`.
//! At interactive startup, `nash` auto-loads enabled `*.nap` archives from
//! `$NASH_PLUGINS_DIR` (default: `~/.local/share/nash/plugins`).

use crate::shell::{fx_map, Flow, FxHashMap, PluginRollback, Shell, Val};
use crate::zip::{self, ZipArchive};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginManifest {
    pub name: String,
    pub version: String,
    pub entry: String,
    pub min_nash: Option<String>,
}

pub fn is_valid_plugin_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    if name.starts_with('.') || name.starts_with('-') || name.contains("..") {
        return false;
    }
    name.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn unquote_toml_value(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(String::new());
    }
    if let Some(inner) = s.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = inner.chars();
        let mut closed = false;
        while let Some(c) = chars.next() {
            if c == '"' {
                closed = true;
                break;
            }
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
                    None => return Err("unterminated escape in plugin.toml".into()),
                }
            } else {
                out.push(c);
            }
        }
        if !closed {
            return Err("unterminated double-quoted string in plugin.toml".into());
        }
        let trailing = chars.as_str().trim();
        if !trailing.is_empty() && !trailing.starts_with('#') {
            return Err(format!("unexpected trailing text `{}` in plugin.toml", trailing));
        }
        return Ok(out);
    }
    if let Some(inner) = s.strip_prefix('\'') {
        let Some((body, trailing)) = inner.split_once('\'') else {
            return Err("unterminated single-quoted string in plugin.toml".into());
        };
        let trailing = trailing.trim();
        if !trailing.is_empty() && !trailing.starts_with('#') {
            return Err(format!("unexpected trailing text `{}` in plugin.toml", trailing));
        }
        return Ok(body.to_string());
    }
    let bare = match s.find('#') {
        Some(i) => s[..i].trim(),
        None => s,
    };
    Ok(bare.to_string())
}

pub fn parse_manifest(text: &str, fallback_name: &str) -> Result<PluginManifest, String> {
    let mut name: Option<String> = None;
    let mut version = String::from("0.0.0");
    let mut entry = String::new();
    let mut min_nash: Option<String> = None;
    let mut in_plugin_section = true;
    let mut skip_multiline_quote: Option<&str> = None;
    let mut skip_bracket_depth: usize = 0;

    for (idx, raw_line) in text.lines().enumerate() {
        if let Some(delim) = skip_multiline_quote {
            if raw_line.contains(delim) {
                skip_multiline_quote = None;
            }
            continue;
        }
        if skip_bracket_depth > 0 {
            let mut in_dq = false;
            let mut in_sq = false;
            let mut esc = false;
            for b in raw_line.bytes() {
                if in_dq {
                    if esc {
                        esc = false;
                    } else if b == b'\\' {
                        esc = true;
                    } else if b == b'"' {
                        in_dq = false;
                    }
                    continue;
                }
                if in_sq {
                    if b == b'\'' {
                        in_sq = false;
                    }
                    continue;
                }
                match b {
                    b'"' => in_dq = true,
                    b'\'' => in_sq = true,
                    b'#' => break,
                    b'[' => skip_bracket_depth += 1,
                    b']' => skip_bracket_depth = skip_bracket_depth.saturating_sub(1),
                    _ => {}
                }
            }
            continue;
        }

        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            let Some((section_raw, trailing)) = rest.split_once(']') else {
                return Err(format!("plugin.toml:{}: unterminated section header", idx + 1));
            };
            let trailing = trailing.trim();
            if !trailing.is_empty() && !trailing.starts_with('#') {
                return Err(format!(
                    "plugin.toml:{}: unexpected trailing content after section header",
                    idx + 1
                ));
            }
            let section = section_raw.trim();
            in_plugin_section = section == "plugin";
            continue;
        }
        if !in_plugin_section {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(format!("plugin.toml:{}: expected `key = value`", idx + 1));
        };
        let key = k.trim();
        let v_trim = v.trim();
        let known = matches!(key, "name" | "version" | "entry" | "main" | "min_nash");
        if !known {
            if let Some(rest) = v_trim.strip_prefix("\"\"\"") {
                if !rest.contains("\"\"\"") {
                    skip_multiline_quote = Some("\"\"\"");
                }
                continue;
            }
            if let Some(rest) = v_trim.strip_prefix("'''") {
                if !rest.contains("'''") {
                    skip_multiline_quote = Some("'''");
                }
                continue;
            }
            if v_trim.starts_with('[') {
                let mut depth = 0usize;
                let mut in_dq = false;
                let mut in_sq = false;
                let mut esc = false;
                for b in v_trim.bytes() {
                    if in_dq {
                        if esc {
                            esc = false;
                        } else if b == b'\\' {
                            esc = true;
                        } else if b == b'"' {
                            in_dq = false;
                        }
                        continue;
                    }
                    if in_sq {
                        if b == b'\'' {
                            in_sq = false;
                        }
                        continue;
                    }
                    match b {
                        b'"' => in_dq = true,
                        b'\'' => in_sq = true,
                        b'#' => break,
                        b'[' => depth += 1,
                        b']' => depth = depth.saturating_sub(1),
                        _ => {}
                    }
                }
                skip_bracket_depth = depth;
                continue;
            }
        }
        let val = unquote_toml_value(v).map_err(|e| format!("plugin.toml:{}: {}", idx + 1, e))?;
        match key {
            "name" => name = Some(val),
            "version" => {
                if has_ctrl_or_tab(&val) {
                    return Err(format!(
                        "plugin.toml:{}: version contains invalid control characters",
                        idx + 1
                    ));
                }
                version = val;
            }
            "entry" | "main" => {
                if has_ctrl_or_tab(&val) {
                    return Err(format!(
                        "plugin.toml:{}: entry contains invalid control characters",
                        idx + 1
                    ));
                }
                entry = val;
            }
            "min_nash" => {
                if has_ctrl_or_tab(&val) {
                    return Err(format!(
                        "plugin.toml:{}: min_nash contains invalid control characters",
                        idx + 1
                    ));
                }
                if !val.is_empty() {
                    min_nash = Some(val);
                }
            }
            _ => {}
        }
    }

    let resolved_name = name
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_name.to_string());
    if !is_valid_plugin_name(&resolved_name) {
        return Err(format!(
            "invalid plugin name `{}` (use ASCII letters, digits, `-`, `_`, `.`)",
            resolved_name
        ));
    }

    if !entry.is_empty() {
        let (clean, is_dir) = zip::sanitize_entry_name(&entry)?;
        if is_dir || clean.is_empty() {
            return Err(format!("invalid entry path `{}` in plugin.toml", entry));
        }
        entry = clean;
    }

    Ok(PluginManifest {
        name: resolved_name,
        version,
        entry,
        min_nash,
    })
}

fn parse_semver(s: &str) -> Option<(Vec<u64>, bool)> {
    let trimmed = s.trim();
    let trimmed = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let without_build = trimmed.split('+').next().unwrap_or(trimmed);
    let (core, is_prerelease) = match without_build.split_once('-') {
        Some((c, pre)) => (c, !pre.is_empty()),
        None => (without_build, false),
    };
    if core.is_empty() {
        return None;
    }
    let parts: Option<Vec<u64>> = core
        .split('.')
        .map(|p| {
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            p.parse::<u64>().ok()
        })
        .collect();
    Some((parts?, is_prerelease))
}

fn cmp_version_parts(a: &[u64], b: &[u64]) -> std::cmp::Ordering {
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        match x.cmp(&y) {
            std::cmp::Ordering::Equal => {}
            ord => return ord,
        }
    }
    std::cmp::Ordering::Equal
}

pub fn check_min_nash(current: &str, required: &str) -> Result<(), String> {
    if current.starts_with("dev") {
        return Ok(());
    }
    let Some((req_parts, req_pre)) = parse_semver(required) else {
        return Err(format!("invalid min_nash version `{}`", required));
    };
    let Some((cur_parts, cur_pre)) = parse_semver(current) else {
        return Ok(());
    };
    let ord = cmp_version_parts(&cur_parts, &req_parts).then_with(|| (!cur_pre).cmp(&!req_pre));
    if ord == std::cmp::Ordering::Less {
        return Err(format!(
            "plugin requires nash >= {} (running {})",
            required, current
        ));
    }
    Ok(())
}

fn fallback_name_from_path(path: &Path) -> String {
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("plugin");
    fname
        .strip_suffix(".nap.disabled")
        .or_else(|| fname.strip_suffix(".nap"))
        .or_else(|| fname.strip_suffix(".zip"))
        .unwrap_or(fname)
        .to_string()
}

fn inspect_nap(path: &Path) -> Result<(ZipArchive, PluginManifest), String> {
    let mut arch = ZipArchive::from_file(path)?;
    arch.strip_single_root();

    let fallback = fallback_name_from_path(path);
    let manifest_entry = arch.get("plugin.toml").or_else(|| arch.get("manifest.toml"));
    let mut manifest = match manifest_entry {
        Some(e) => {
            let text = std::str::from_utf8(&e.data)
                .map_err(|_| "plugin.toml is not valid UTF-8".to_string())?;
            parse_manifest(text, &fallback)?
        }
        None => {
            if arch.get("init.nash").is_none() && arch.get("init.sh").is_none() {
                return Err("not a valid .nap plugin (missing plugin.toml and init.nash)".into());
            }
            if !is_valid_plugin_name(&fallback) {
                return Err(format!(
                    "missing plugin.toml and filename `{}` is not a valid plugin name",
                    fallback
                ));
            }
            PluginManifest {
                name: fallback,
                version: "0.0.0".into(),
                entry: String::new(),
                min_nash: None,
            }
        }
    };

    if manifest.entry.is_empty() {
        if arch.get("init.nash").is_some() {
            manifest.entry = "init.nash".into();
        } else if arch.get("init.sh").is_some() {
            manifest.entry = "init.sh".into();
        } else {
            return Err("plugin archive is missing entry script `init.nash`".into());
        }
    } else if arch.get(&manifest.entry).is_none() {
        return Err(format!(
            "plugin entry script `{}` not found in archive",
            manifest.entry
        ));
    }

    Ok((arch, manifest))
}

fn archive_meta(path: &Path, canon_dir: &Path, fname: &str, is_symlink: bool) -> Result<(String, u64, u64, u32), String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {}", path.display(), e))?;
    let archive_abs = if is_symlink {
        std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .into_owned()
    } else {
        canon_dir.join(fname).to_string_lossy().into_owned()
    };
    let (mtime_sec, mtime_nsec) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    Ok((archive_abs, meta.len(), mtime_sec, mtime_nsec))
}

#[inline]
fn format_archive_stamp(archive_abs: &str, len: u64, mtime_sec: u64, mtime_nsec: u32) -> String {
    format!("{}\t{}\t{}.{}", archive_abs, len, mtime_sec, mtime_nsec)
}

#[inline]
fn is_clean_entry_rel(entry: &str) -> bool {
    !entry.is_empty()
        && !entry.starts_with('/')
        && !entry.contains('\\')
        && !entry.contains('\0')
        && !entry.contains(['\t', '\n', '\r'])
        && entry.split('/').all(|s| !s.is_empty() && s != "." && s != "..")
}

#[inline]
fn has_ctrl_or_tab(s: &str) -> bool {
    s.bytes().any(|b| b == b'\t' || b == b'\n' || b == b'\r' || b == 0)
}

#[derive(Clone)]
struct IndexEntry {
    archive_abs: String,
    len: u64,
    mtime_sec: u64,
    mtime_nsec: u32,
    manifest: PluginManifest,
}

fn read_plugin_index(cache_root: &Path) -> FxHashMap<String, IndexEntry> {
    let mut map = fx_map();
    let Ok(text) = std::fs::read_to_string(cache_root.join(".nap_index")) else {
        return map;
    };
    let mut lines = text.lines();
    if lines.next() != Some("idx1") {
        return map;
    }
    for line in lines {
        let mut cols = line.split('\t');
        let (
            Some(stem),
            Some(archive_abs),
            Some(len_s),
            Some(sec_s),
            Some(nsec_s),
            Some(name),
            Some(version),
            Some(entry),
            Some(min_raw),
        ) = (
            cols.next(),
            cols.next(),
            cols.next(),
            cols.next(),
            cols.next(),
            cols.next(),
            cols.next(),
            cols.next(),
            cols.next(),
        )
        else {
            continue;
        };
        if cols.next().is_some()
            || !is_valid_plugin_name(stem)
            || !is_valid_plugin_name(name)
            || !is_clean_entry_rel(entry)
        {
            continue;
        }
        let (Ok(len), Ok(mtime_sec), Ok(mtime_nsec)) = (
            len_s.parse::<u64>(),
            sec_s.parse::<u64>(),
            nsec_s.parse::<u32>(),
        ) else {
            continue;
        };
        let min_nash = if min_raw.is_empty() {
            None
        } else {
            Some(min_raw.to_string())
        };
        map.insert(
            stem.to_string(),
            IndexEntry {
                archive_abs: archive_abs.to_string(),
                len,
                mtime_sec,
                mtime_nsec,
                manifest: PluginManifest {
                    name: name.to_string(),
                    version: version.to_string(),
                    entry: entry.to_string(),
                    min_nash,
                },
            },
        );
    }
    map
}

fn write_plugin_index(cache_root: &Path, entries: &BTreeMap<String, IndexEntry>) {
    if entries.is_empty() {
        return;
    }
    if std::fs::create_dir_all(cache_root).is_err() {
        return;
    }
    let mut body = String::from("idx1\n");
    for (stem, e) in entries {
        if has_ctrl_or_tab(stem)
            || has_ctrl_or_tab(&e.archive_abs)
            || has_ctrl_or_tab(&e.manifest.name)
            || has_ctrl_or_tab(&e.manifest.version)
            || has_ctrl_or_tab(&e.manifest.entry)
            || e.manifest.min_nash.as_deref().is_some_and(has_ctrl_or_tab)
        {
            continue;
        }
        let min = e.manifest.min_nash.as_deref().unwrap_or("");
        body.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            stem,
            e.archive_abs,
            e.len,
            e.mtime_sec,
            e.mtime_nsec,
            e.manifest.name,
            e.manifest.version,
            e.manifest.entry,
            min
        ));
    }
    let index_path = cache_root.join(".nap_index");
    let _ = crate::sys::write_atomic_private(&index_path.to_string_lossy(), body.as_bytes());
}

fn format_stamp_file(stamp: &str, manifest: &PluginManifest) -> String {
    let min = manifest.min_nash.as_deref().unwrap_or("");
    format!(
        "{}\nv2\t{}\t{}\t{}\t{}\n",
        stamp, manifest.name, manifest.version, manifest.entry, min
    )
}

fn try_read_warm_cache(
    cache_root: &Path,
    stem: &str,
    expected_stamp: &str,
) -> Option<(PluginManifest, PathBuf, PathBuf)> {
    if !is_valid_plugin_name(stem) {
        return None;
    }
    let runtime_dir = cache_root.join(stem);
    let text = std::fs::read_to_string(runtime_dir.join(".nap_stamp")).ok()?;
    let mut lines = text.lines();
    let stamp_line = lines.next()?;
    if stamp_line != expected_stamp {
        return None;
    }
    let meta_line = lines.next()?;
    let mut cols = meta_line.split('\t');
    if cols.next()? != "v2" {
        return None;
    }
    let name = cols.next()?.to_string();
    let version = cols.next()?.to_string();
    let entry = cols.next()?.to_string();
    let min_raw = cols.next().unwrap_or("");
    if !is_valid_plugin_name(&name) || entry.is_empty() {
        return None;
    }
    let (clean_entry, is_dir) = zip::sanitize_entry_name(&entry).ok()?;
    if is_dir || clean_entry != entry {
        return None;
    }
    let entry_path = runtime_dir.join(&entry);
    if !entry_path.is_file() {
        return None;
    }
    let min_nash = if min_raw.is_empty() {
        None
    } else {
        Some(min_raw.to_string())
    };
    Some((
        PluginManifest {
            name,
            version,
            entry,
            min_nash,
        },
        runtime_dir,
        entry_path,
    ))
}

fn remove_path_any(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn extract_archive(arch: &ZipArchive, dest: &Path, stamp_body: &str) -> Result<(), String> {
    let parent = dest
        .parent()
        .ok_or_else(|| format!("invalid plugin cache path {}", dest.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create plugin cache root {}: {}", parent.display(), e))?;

    let base = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("plugin");
    let pid = crate::sys::getpid();
    let staging = parent.join(format!(
        ".staging-{}-{}-{:016x}",
        base,
        pid,
        crate::sys::random_u64()
    ));
    std::fs::create_dir_all(&staging)
        .map_err(|e| format!("failed to create plugin staging dir {}: {}", staging.display(), e))?;

    let populate = || -> Result<(), String> {
        for entry in &arch.entries {
            let target = staging.join(&entry.name);
            if !target.starts_with(&staging) {
                return Err(format!("unsafe archive path `{}`", entry.name));
            }
            if entry.is_dir {
                std::fs::create_dir_all(&target)
                    .map_err(|e| format!("failed to create {}: {}", target.display(), e))?;
                continue;
            }
            if let Some(p) = target.parent() {
                std::fs::create_dir_all(p)
                    .map_err(|e| format!("failed to create {}: {}", p.display(), e))?;
            }
            std::fs::write(&target, &entry.data)
                .map_err(|e| format!("failed to extract {}: {}", entry.name, e))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let perm = if entry.mode & 0o111 != 0 { 0o755 } else { 0o644 };
                let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(perm));
            }
        }
        std::fs::write(staging.join(".nap_stamp"), stamp_body.as_bytes())
            .map_err(|e| format!("failed to write plugin cache stamp: {}", e))?;
        Ok(())
    };

    if let Err(e) = populate() {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }

    // Atomically swap staging into dest, moving any existing dest (including broken symlinks) aside first.
    let mut old_aside: Option<PathBuf> = None;
    if std::fs::symlink_metadata(dest).is_ok() {
        let aside = parent.join(format!(
            ".old-{}-{}-{:016x}",
            base,
            pid,
            crate::sys::random_u64()
        ));
        if std::fs::rename(dest, &aside).is_ok() {
            old_aside = Some(aside);
        } else {
            let _ = remove_path_any(dest);
        }
    }

    match std::fs::rename(&staging, dest) {
        Ok(()) => {
            if let Some(aside) = old_aside {
                let _ = remove_path_any(&aside);
            }
            Ok(())
        }
        Err(e) => {
            // If another concurrent nash process already moved a complete cache into `dest`,
            // accept it and clean up our staging directory.
            if dest.join(".nap_stamp").is_file() {
                let _ = std::fs::remove_dir_all(&staging);
                if let Some(aside) = old_aside {
                    let _ = remove_path_any(&aside);
                }
                Ok(())
            } else {
                let _ = std::fs::remove_dir_all(&staging);
                if let Some(aside) = old_aside {
                    let _ = std::fs::rename(&aside, dest);
                }
                Err(format!(
                    "failed to install plugin cache {}: {}",
                    dest.display(),
                    e
                ))
            }
        }
    }
}

struct PreparedPlugin {
    manifest: PluginManifest,
    runtime_dir: PathBuf,
    entry_path: PathBuf,
    archive_abs: String,
    from_index: bool,
}

fn prepare_plugin_cold(
    path: &Path,
    stem: &str,
    cache_root: &Path,
    current_ver: &str,
    archive_abs: String,
    len: u64,
    mtime_sec: u64,
    mtime_nsec: u32,
) -> Result<PreparedPlugin, String> {
    let stamp = format_archive_stamp(&archive_abs, len, mtime_sec, mtime_nsec);

    // Warm-cache fast path: avoid reading or decompressing the .nap ZIP at all
    // when the archive metadata (path, size, mtime) matches the cached stamp.
    if let Some((manifest, runtime_dir, entry_path)) = try_read_warm_cache(cache_root, stem, &stamp) {
        if let Some(ref req) = manifest.min_nash {
            check_min_nash(current_ver, req)?;
        }
        return Ok(PreparedPlugin {
            manifest,
            runtime_dir,
            entry_path,
            archive_abs,
            from_index: false,
        });
    }

    let (arch, manifest) = inspect_nap(path)?;
    if let Some(ref req) = manifest.min_nash {
        check_min_nash(current_ver, req)?;
    }

    let cache_key = if is_valid_plugin_name(stem) {
        stem
    } else {
        manifest.name.as_str()
    };
    let runtime_dir = cache_root.join(cache_key);
    let stamp_file = runtime_dir.join(".nap_stamp");
    let entry_path = runtime_dir.join(&manifest.entry);
    let stamp_body = format_stamp_file(&stamp, &manifest);

    let cache_valid = entry_path.is_file()
        && std::fs::read_to_string(&stamp_file)
            .ok()
            .and_then(|s| s.lines().next().map(|l| l == stamp.as_str()))
            .unwrap_or(false);
    if !cache_valid {
        extract_archive(&arch, &runtime_dir, &stamp_body)?;
    } else {
        // Upgrade legacy 1-line stamp in place so subsequent startups take the fast path.
        let _ = std::fs::write(&stamp_file, stamp_body.as_bytes());
    }

    Ok(PreparedPlugin {
        manifest,
        runtime_dir,
        entry_path,
        archive_abs,
        from_index: false,
    })
}

struct SavedVars {
    saved: Vec<(&'static str, Option<Val>)>,
}

impl SavedVars {
    fn push(sh: &mut Shell, pairs: &[(&'static str, String)]) -> Self {
        let mut saved = Vec::with_capacity(pairs.len());
        for (k, v) in pairs {
            let prev = sh.var(k).map(|var| var.val.clone());
            saved.push((*k, prev));
            let _ = sh.set_str(k, v.clone());
        }
        Self { saved }
    }

    fn restore(self, sh: &mut Shell) {
        for (k, prev) in self.saved {
            match prev {
                Some(val) => {
                    let _ = sh.set(k, val);
                }
                None => {
                    let _ = sh.unset_var(k);
                }
            }
        }
    }
}

impl Shell {
    /// Directory where installed `.nap` plugin archives are stored.
    pub fn plugins_dir(&mut self) -> String {
        if let Some(d) = self.get_cow("NASH_PLUGINS_DIR") {
            if !d.is_empty() {
                return d.into_owned();
            }
        }
        format!("{}/plugins", self.data_dir())
    }

    /// Run a named shell hook (`precmd`, `preexec`, `chpwd`): invokes the
    /// function of that name (if defined) followed by any functions listed in
    /// the zsh-style `<event>_functions` array variable.
    pub fn run_hooks(&mut self, event: &str, args: &[String]) {
        let st = self.last_status;
        if let Some(f) = self.funcs.get(event).cloned() {
            let _ = self.call_function(&f, args);
        }
        let arr_name = format!("{}_functions", event);
        let extra: Vec<String> = match self.var(&arr_name).map(|v| &v.val) {
            Some(Val::Arr(a)) => a.clone(),
            Some(Val::Str(s)) if !s.is_empty() => vec![s.clone()],
            _ => Vec::new(),
        };
        for fname in extra {
            if fname == event || fname.is_empty() {
                continue;
            }
            if let Some(f) = self.funcs.get(&fname).cloned() {
                let _ = self.call_function(&f, args);
            }
        }
        self.last_status = st;
    }

    /// Auto-load all enabled `*.nap` plugins from the plugins directory at startup.
    /// Warm plugins resolve from a single consolidated `.nap_index` with zero
    /// thread spawning or per-archive ZIP parsing. Cold or changed archives fall
    /// back to parallel ZIP validation/extraction across worker threads, then all
    /// scripts are sourced sequentially in deterministic sorted order.
    pub fn autoload_plugins(&mut self) {
        if self.get_cow("NASH_NO_PLUGINS").as_deref() == Some("1") {
            return;
        }
        let dir = self.plugins_dir();
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return;
        };

        struct PendingArchive {
            path: PathBuf,
            fname: String,
            stem: String,
            is_symlink: bool,
        }

        let mut pending: Vec<PendingArchive> = Vec::new();
        for entry in rd.flatten() {
            let fname_os = entry.file_name();
            let Some(fname) = fname_os.to_str() else {
                continue;
            };
            if !fname.ends_with(".nap") {
                continue;
            }
            let path = entry.path();
            let is_symlink = match entry.file_type() {
                Ok(ft) if ft.is_file() => false,
                Ok(ft) if ft.is_dir() => continue,
                _ => {
                    if !path.is_file() {
                        continue;
                    }
                    true
                }
            };
            let stem = &fname[..fname.len() - 4];
            if self.loaded_plugins.iter().any(|n| n == stem) {
                continue;
            }
            pending.push(PendingArchive {
                path,
                fname: fname.to_string(),
                stem: stem.to_string(),
                is_symlink,
            });
        }
        if pending.is_empty() {
            return;
        }
        pending.sort_by(|a, b| a.path.cmp(&b.path));

        let cache_root = PathBuf::from(&dir).join(".cache");
        let canon_dir = std::fs::canonicalize(&dir).unwrap_or_else(|_| PathBuf::from(&dir));
        let current_ver = crate::version();
        let mut index = read_plugin_index(&cache_root);
        let mut index_dirty = false;

        struct ColdItem<'a> {
            slot: usize,
            pending: &'a PendingArchive,
            archive_abs: String,
            len: u64,
            mtime_sec: u64,
            mtime_nsec: u32,
        }

        let mut prepared: Vec<Option<Result<PreparedPlugin, String>>> =
            (0..pending.len()).map(|_| None).collect();
        let mut meta_table: Vec<Option<(String, u64, u64, u32)>> =
            vec![None; pending.len()];
        let mut cold: Vec<ColdItem<'_>> = Vec::new();

        for (slot, item) in pending.iter().enumerate() {
            let Ok((archive_abs, len, mtime_sec, mtime_nsec)) =
                archive_meta(&item.path, &canon_dir, &item.fname, item.is_symlink)
            else {
                prepared[slot] = Some(Err(format!("failed to stat {}", item.path.display())));
                continue;
            };
            if let Some(hit) = index.get(&item.stem) {
                if hit.archive_abs == archive_abs
                    && hit.len == len
                    && hit.mtime_sec == mtime_sec
                    && hit.mtime_nsec == mtime_nsec
                {
                    if let Some(ref req) = hit.manifest.min_nash {
                        if let Err(e) = check_min_nash(current_ver, req) {
                            prepared[slot] = Some(Err(e));
                            continue;
                        }
                    }
                    let runtime_dir = cache_root.join(&hit.manifest.name);
                    let entry_path = runtime_dir.join(&hit.manifest.entry);
                    meta_table[slot] = Some((archive_abs.clone(), len, mtime_sec, mtime_nsec));
                    prepared[slot] = Some(Ok(PreparedPlugin {
                        manifest: hit.manifest.clone(),
                        runtime_dir,
                        entry_path,
                        archive_abs,
                        from_index: true,
                    }));
                    continue;
                }
            }
            meta_table[slot] = Some((archive_abs.clone(), len, mtime_sec, mtime_nsec));
            cold.push(ColdItem {
                slot,
                pending: item,
                archive_abs,
                len,
                mtime_sec,
                mtime_nsec,
            });
        }

        if !cold.is_empty() {
            let threads = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .min(8);
            let cold_results: Vec<(usize, Result<PreparedPlugin, String>)> =
                if cold.len() >= 2 && threads > 1 {
                    let workers = threads.min(cold.len());
                    let chunk_size = cold.len().div_ceil(workers);
                    let mut out = Vec::with_capacity(cold.len());
                    std::thread::scope(|s| {
                        let mut handles = Vec::with_capacity(workers);
                        for chunk in cold.chunks(chunk_size) {
                            let cache_ref = &cache_root;
                            handles.push(s.spawn(move || {
                                let mut local = Vec::with_capacity(chunk.len());
                                for c in chunk {
                                    let r = prepare_plugin_cold(
                                        &c.pending.path,
                                        &c.pending.stem,
                                        cache_ref,
                                        current_ver,
                                        c.archive_abs.clone(),
                                        c.len,
                                        c.mtime_sec,
                                        c.mtime_nsec,
                                    );
                                    local.push((c.slot, r));
                                }
                                local
                            }));
                        }
                        for h in handles {
                            if let Ok(part) = h.join() {
                                out.extend(part);
                            }
                        }
                    });
                    out
                } else {
                    cold.into_iter()
                        .map(|c| {
                            let r = prepare_plugin_cold(
                                &c.pending.path,
                                &c.pending.stem,
                                &cache_root,
                                current_ver,
                                c.archive_abs,
                                c.len,
                                c.mtime_sec,
                                c.mtime_nsec,
                            );
                            (c.slot, r)
                        })
                        .collect()
                };

            for (slot, res) in cold_results {
                if let Ok(ref prep) = res {
                    if let Some((ref archive_abs, len, mtime_sec, mtime_nsec)) = meta_table[slot] {
                        index.insert(
                            pending[slot].stem.clone(),
                            IndexEntry {
                                archive_abs: archive_abs.clone(),
                                len,
                                mtime_sec,
                                mtime_nsec,
                                manifest: prep.manifest.clone(),
                            },
                        );
                        index_dirty = true;
                    }
                }
                prepared[slot] = Some(res);
            }
        }

        for (slot, res_opt) in prepared.into_iter().enumerate() {
            let item = &pending[slot];
            let res = res_opt.unwrap_or_else(|| Err("plugin preparation failed".into()));
            match res {
                Ok(mut prep) => {
                    let mut entry_bytes = std::fs::read(&prep.entry_path);
                    if entry_bytes
                        .as_ref()
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                        && prep.from_index
                    {
                        if let Some((archive_abs, len, mtime_sec, mtime_nsec)) =
                            meta_table[slot].clone()
                        {
                            match prepare_plugin_cold(
                                &item.path,
                                &item.stem,
                                &cache_root,
                                current_ver,
                                archive_abs.clone(),
                                len,
                                mtime_sec,
                                mtime_nsec,
                            ) {
                                Ok(rebuilt) => {
                                    index.insert(
                                        item.stem.clone(),
                                        IndexEntry {
                                            archive_abs,
                                            len,
                                            mtime_sec,
                                            mtime_nsec,
                                            manifest: rebuilt.manifest.clone(),
                                        },
                                    );
                                    index_dirty = true;
                                    prep = rebuilt;
                                    entry_bytes = std::fs::read(&prep.entry_path);
                                }
                                Err(e) => {
                                    sherr!("plugin: failed to load `{}`: {}", item.path.display(), e);
                                    continue;
                                }
                            }
                        }
                    }
                    let src = match entry_bytes {
                        Ok(b) => match String::from_utf8(b) {
                            Ok(s) => s,
                            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
                        },
                        Err(e) => {
                            sherr!(
                                "plugin: failed to load `{}`: {}: {}",
                                item.path.display(),
                                prep.entry_path.display(),
                                e
                            );
                            continue;
                        }
                    };
                    if let Err(e) = self.source_prepared_plugin(prep, src) {
                        sherr!("plugin: failed to load `{}`: {}", item.path.display(), e);
                    }
                }
                Err(e) => {
                    sherr!("plugin: failed to load `{}`: {}", item.path.display(), e);
                }
            }
        }

        if index_dirty {
            let mut sorted: BTreeMap<String, IndexEntry> = BTreeMap::new();
            for item in &pending {
                if let Some(e) = index.remove(&item.stem) {
                    sorted.insert(item.stem.clone(), e);
                }
            }
            write_plugin_index(&cache_root, &sorted);
        }
    }

    fn source_prepared_plugin(&mut self, prep: PreparedPlugin, src: String) -> Result<(), String> {
        let PreparedPlugin {
            manifest,
            runtime_dir,
            entry_path,
            archive_abs,
            from_index: _,
        } = prep;

        if self.loaded_plugins.iter().any(|n| n == &manifest.name) {
            return Ok(());
        }

        let runtime_str = runtime_dir.to_string_lossy().into_owned();
        let entry_str = entry_path.to_string_lossy().into_owned();

        let prev_rb = self.plugin_rollback.replace(PluginRollback::new());

        let saved_vars = SavedVars::push(
            self,
            &[
                ("NASH_PLUGIN_NAME", manifest.name.clone()),
                ("NASH_PLUGIN_VERSION", manifest.version.clone()),
                ("NASH_PLUGIN_DIR", runtime_str),
                ("NASH_PLUGIN_FILE", archive_abs),
            ],
        );

        let res = self.source_text(&entry_str, src, &[]);
        saved_vars.restore(self);
        let rb = self.plugin_rollback.take();
        if let Some(prev) = prev_rb {
            self.plugin_rollback = Some(prev);
        }

        let failed = match res {
            Ok(0) => None,
            Ok(code) => Some(format!("`{}` exited with status {}", manifest.entry, code)),
            Err(Flow::Return(0)) => None,
            Err(Flow::Return(code)) => Some(format!("`{}` returned status {}", manifest.entry, code)),
            Err(Flow::Exit(code)) => Some(format!("`{}` called exit {}", manifest.entry, code)),
            Err(_) => Some(format!("`{}` aborted during load", manifest.entry)),
        };

        if let Some(reason) = failed {
            if let Some(rb) = rb {
                self.apply_plugin_rollback(rb);
            }
            return Err(reason);
        }

        self.loaded_plugins.push(manifest.name);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_parsing_and_validation() {
        let text = "\
# comment
[plugin]
name = \"bookmarks\"
version = \"1.2.0\"
entry = \"init.nash\"
min_nash = \"1.0.0\"
";
        let m = parse_manifest(text, "fallback").unwrap();
        assert_eq!(m.name, "bookmarks");
        assert_eq!(m.version, "1.2.0");
        assert_eq!(m.entry, "init.nash");
        assert_eq!(m.min_nash.as_deref(), Some("1.0.0"));

        assert!(parse_manifest("name = \"../evil\"\n", "x").is_err());
        assert!(parse_manifest("entry = \"../init.nash\"\n", "ok").is_err());
        assert!(parse_manifest("name = \"good-plugin_1.0\"\n", "x").is_ok());
    }

    #[test]
    fn min_nash_semver_checks() {
        assert!(check_min_nash("1.0.1", "1.0.0").is_ok());
        assert!(check_min_nash("1.0.1", "1.0.1").is_ok());
        assert!(check_min_nash("1.0.1", "1.1.0").is_err());
        assert!(check_min_nash("1.0.1", "2.0.0").is_err());
        assert!(check_min_nash("dev12", "9.9.9").is_ok());
    }
}
