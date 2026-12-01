//! Runtime loader for `.nap` plugin archives in `nash`.
//!
//! Plugin installation and management are handled by `nashed plugin ...`.
//! At interactive startup, `nash` auto-loads enabled `*.nap` archives from
//! `$NASH_PLUGINS_DIR` (default: `~/.local/share/nash/plugins`).

use crate::shell::{Flow, Shell, Val};
use crate::zip::{self, ZipArchive};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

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

    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = line[1..line.len() - 1].trim();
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
        let val = unquote_toml_value(v).map_err(|e| format!("plugin.toml:{}: {}", idx + 1, e))?;
        match key {
            "name" => name = Some(val),
            "version" => version = val,
            "entry" | "main" => entry = val,
            "min_nash" => {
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

fn parse_semver(s: &str) -> Option<(u64, u64, u64)> {
    let trimmed = s.trim().strip_prefix('v').unwrap_or(s.trim());
    let core = trimmed.split(['-', '+']).next().unwrap_or(trimmed);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch))
}

pub fn check_min_nash(current: &str, required: &str) -> Result<(), String> {
    if current.starts_with("dev") {
        return Ok(());
    }
    let Some(req) = parse_semver(required) else {
        return Err(format!("invalid min_nash version `{}`", required));
    };
    let Some(cur) = parse_semver(current) else {
        return Ok(());
    };
    if cur < req {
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

fn archive_stamp(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {}", path.display(), e))?;
    let canon = std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| format!("{}.{}", d.as_secs(), d.subsec_nanos()))
        .unwrap_or_else(|| "0.0".into());
    Ok(format!("{}\t{}\t{}", canon, meta.len(), mtime))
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
    if name != stem || !is_valid_plugin_name(&name) || entry.is_empty() {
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

fn extract_archive(arch: &ZipArchive, dest: &Path, stamp_body: &str) -> Result<(), String> {
    if dest.exists() {
        std::fs::remove_dir_all(dest)
            .map_err(|e| format!("failed to clear plugin cache {}: {}", dest.display(), e))?;
    }
    std::fs::create_dir_all(dest)
        .map_err(|e| format!("failed to create plugin cache {}: {}", dest.display(), e))?;

    for entry in &arch.entries {
        let target = dest.join(&entry.name);
        if !target.starts_with(dest) {
            return Err(format!("unsafe archive path `{}`", entry.name));
        }
        if entry.is_dir {
            std::fs::create_dir_all(&target)
                .map_err(|e| format!("failed to create {}: {}", target.display(), e))?;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {}", parent.display(), e))?;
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

    std::fs::write(dest.join(".nap_stamp"), stamp_body.as_bytes())
        .map_err(|e| format!("failed to write plugin cache stamp: {}", e))?;
    Ok(())
}

struct PreparedPlugin {
    manifest: PluginManifest,
    runtime_dir: PathBuf,
    entry_path: PathBuf,
    archive_abs: String,
}

fn prepare_plugin(path: &Path, cache_root: &Path, current_ver: &str) -> Result<PreparedPlugin, String> {
    let stamp = archive_stamp(path)?;
    let archive_abs = std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned();

    // Warm-cache fast path: avoid reading or decompressing the .nap ZIP at all
    // when the archive metadata (path, size, mtime) matches the cached stamp.
    let stem = fallback_name_from_path(path);
    if let Some((manifest, runtime_dir, entry_path)) = try_read_warm_cache(cache_root, &stem, &stamp) {
        if let Some(ref req) = manifest.min_nash {
            check_min_nash(current_ver, req)?;
        }
        return Ok(PreparedPlugin {
            manifest,
            runtime_dir,
            entry_path,
            archive_abs,
        });
    }

    let (arch, manifest) = inspect_nap(path)?;
    if let Some(ref req) = manifest.min_nash {
        check_min_nash(current_ver, req)?;
    }

    let runtime_dir = cache_root.join(&manifest.name);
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
        match self.get("NASH_PLUGINS_DIR") {
            Some(d) if !d.is_empty() => d,
            _ => format!("{}/plugins", self.data_dir()),
        }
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
    /// Archive validation and extraction run in parallel across worker threads
    /// (joined before sourcing), then scripts are sourced sequentially in
    /// deterministic sorted order on the main shell thread.
    pub fn autoload_plugins(&mut self) {
        if self.get("NASH_NO_PLUGINS").as_deref() == Some("1") {
            return;
        }
        let dir = self.plugins_dir();
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return;
        };
        let mut archives: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("nap"))
            .collect();
        archives.sort();

        let pending: Vec<PathBuf> = archives
            .into_iter()
            .filter(|path| {
                let stem = fallback_name_from_path(path);
                !self.loaded_plugins.iter().any(|n| n == &stem)
            })
            .collect();
        if pending.is_empty() {
            return;
        }

        let cache_root = PathBuf::from(&dir).join(".cache");
        let current_ver = crate::version();
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(8);

        let prepared: Vec<(PathBuf, Result<PreparedPlugin, String>)> =
            if pending.len() >= 2 && threads > 1 {
                let workers = threads.min(pending.len());
                let chunk_size = (pending.len() + workers - 1) / workers;
                let mut results: Vec<(usize, Result<PreparedPlugin, String>)> =
                    Vec::with_capacity(pending.len());
                std::thread::scope(|s| {
                    let mut handles = Vec::with_capacity(workers);
                    for (chunk_idx, chunk) in pending.chunks(chunk_size).enumerate() {
                        let base = chunk_idx * chunk_size;
                        let cache_ref = &cache_root;
                        handles.push(s.spawn(move || {
                            let mut local = Vec::with_capacity(chunk.len());
                            for (offset, p) in chunk.iter().enumerate() {
                                local.push((base + offset, prepare_plugin(p, cache_ref, current_ver)));
                            }
                            local
                        }));
                    }
                    for h in handles {
                        if let Ok(part) = h.join() {
                            results.extend(part);
                        }
                    }
                });
                results.sort_by_key(|(idx, _)| *idx);
                pending
                    .into_iter()
                    .zip(results.into_iter().map(|(_, r)| r))
                    .collect()
            } else {
                pending
                    .into_iter()
                    .map(|p| {
                        let r = prepare_plugin(&p, &cache_root, current_ver);
                        (p, r)
                    })
                    .collect()
            };

        for (path, res) in prepared {
            match res {
                Ok(prep) => {
                    if let Err(e) = self.source_prepared_plugin(prep) {
                        sherr!("plugin: failed to load `{}`: {}", path.display(), e);
                    }
                }
                Err(e) => {
                    sherr!("plugin: failed to load `{}`: {}", path.display(), e);
                }
            }
        }
    }

    fn source_prepared_plugin(&mut self, prep: PreparedPlugin) -> Result<(), String> {
        let PreparedPlugin {
            manifest,
            runtime_dir,
            entry_path,
            archive_abs,
        } = prep;

        if self.loaded_plugins.iter().any(|n| n == &manifest.name) {
            return Ok(());
        }

        let runtime_str = runtime_dir.to_string_lossy().into_owned();
        let entry_str = entry_path.to_string_lossy().into_owned();

        let prev_funcs: HashSet<String> = self.funcs.keys().cloned().collect();
        let prev_aliases: HashSet<String> = self.aliases.keys().cloned().collect();
        let prev_comps: HashSet<String> = self
            .completions
            .keys()
            .chain(self.completion_funcs.keys())
            .cloned()
            .collect();

        let saved_vars = SavedVars::push(
            self,
            &[
                ("NASH_PLUGIN_NAME", manifest.name.clone()),
                ("NASH_PLUGIN_VERSION", manifest.version.clone()),
                ("NASH_PLUGIN_DIR", runtime_str),
                ("NASH_PLUGIN_FILE", archive_abs),
            ],
        );

        let res = self.source_file(&entry_str, &[]);
        saved_vars.restore(self);

        let failed = match res {
            Ok(0) => None,
            Ok(code) => Some(format!("`{}` exited with status {}", manifest.entry, code)),
            Err(Flow::Return(0)) => None,
            Err(Flow::Return(code)) => Some(format!("`{}` returned status {}", manifest.entry, code)),
            Err(Flow::Exit(code)) => Some(format!("`{}` called exit {}", manifest.entry, code)),
            Err(_) => Some(format!("`{}` aborted during load", manifest.entry)),
        };

        if let Some(reason) = failed {
            let added_funcs: Vec<String> = self
                .funcs
                .keys()
                .filter(|k| !prev_funcs.contains(*k))
                .cloned()
                .collect();
            let added_aliases: Vec<String> = self
                .aliases
                .keys()
                .filter(|k| !prev_aliases.contains(*k))
                .cloned()
                .collect();
            let added_comps: Vec<String> = self
                .completions
                .keys()
                .chain(self.completion_funcs.keys())
                .filter(|k| !prev_comps.contains(*k))
                .cloned()
                .collect();
            for f in added_funcs {
                self.funcs.remove(&f);
            }
            for a in added_aliases {
                Rc::make_mut(&mut self.aliases).remove(&a);
            }
            for c in added_comps {
                self.completions.remove(&c);
                self.completion_funcs.remove(&c);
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
