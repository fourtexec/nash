//! Plugin manager for `nashed` (`.nap` archives — ZIP files renamed to `.nap`).

use crate::packages;
use crate::sys;
use crate::zip::{self, ZipArchive};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const PLUGIN_HELP: &str = "\
usage: nashed plugin <subcommand> [options]

subcommands:
  list, ls                                    list installed .nap plugins
  install [-f|--force] <file.nap|pkg[@ver]>   install local .nap archives or remote packages
  search, available [query]                   list available packages from fourtexec/nash-packages
  remove, rm <name...>                        uninstall one or more plugins and clear cache
  enable <name...>                            enable disabled plugins for auto-loading
  disable <name...>                           disable installed plugins without deleting them
  info <path.nap|name>                        inspect metadata and files of a .nap plugin
  pack <dir> [output.nap]                     package a plugin directory into a .nap archive
  new <name> [dir]                            create a starter plugin directory
  dir                                         print the plugins directory path
  help                                        show this help

A .nap plugin is a standard ZIP archive containing plugin.toml and init.nash.
Installed plugins live in $NASH_PLUGINS_DIR (default: ~/.local/share/nash/plugins)
and are automatically loaded by interactive nash sessions.
";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginManifest {
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: String,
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
    let mut description = String::new();
    let mut author = String::new();
    let mut entry = String::new();
    let mut min_nash: Option<String> = None;
    let mut in_plugin_section = true;

    for (idx, raw_line) in text.lines().enumerate() {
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
                return Err(format!("plugin.toml:{}: unexpected trailing content after section header", idx + 1));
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
        let val = unquote_toml_value(v).map_err(|e| format!("plugin.toml:{}: {}", idx + 1, e))?;
        match key {
            "name" => name = Some(val),
            "version" => version = val,
            "description" => description = val,
            "author" => author = val,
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
        description,
        author,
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
    let ord = crate::release::cmp_version_parts(&cur_parts, &req_parts)
        .then_with(|| (!cur_pre).cmp(&!req_pre));
    if ord == std::cmp::Ordering::Less {
        return Err(format!(
            "plugin requires nash >= {} (installed nash is {})",
            required, current
        ));
    }
    Ok(())
}

pub fn installed_nash_version() -> Option<String> {
    let bin = sys::find_in_path("nash")?;
    let out = Command::new(bin).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let ver = text.trim().strip_prefix("nash ")?.trim();
    if ver.is_empty() {
        None
    } else {
        Some(ver.to_string())
    }
}

fn user_home() -> String {
    sys::user_home().1
}

/// Resolve the plugins directory identically to `nash`:
/// `$NASH_PLUGINS_DIR` -> `$NASH_DATA_DIR/plugins` -> `$XDG_DATA_HOME/nash/plugins` -> `~/.local/share/nash/plugins`.
pub fn plugins_dir() -> PathBuf {
    if let Ok(d) = std::env::var("NASH_PLUGINS_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    if let Ok(d) = std::env::var("NASH_DATA_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d).join("plugins");
        }
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("nash").join("plugins");
        }
    }
    PathBuf::from(user_home())
        .join(".local")
        .join("share")
        .join("nash")
        .join("plugins")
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

pub fn inspect_nap(path: &Path) -> Result<(ZipArchive, PluginManifest), String> {
    let fallback = fallback_name_from_path(path);
    inspect_nap_with_fallback(path, &fallback)
}

pub fn inspect_nap_with_fallback(
    path: &Path,
    fallback: &str,
) -> Result<(ZipArchive, PluginManifest), String> {
    let mut arch = ZipArchive::from_file(path)?;
    arch.strip_single_root();

    let manifest_entry = arch.get("plugin.toml").or_else(|| arch.get("manifest.toml"));
    let mut manifest = match manifest_entry {
        Some(e) => {
            let text = std::str::from_utf8(&e.data)
                .map_err(|_| "plugin.toml is not valid UTF-8".to_string())?;
            parse_manifest(text, fallback)?
        }
        None => {
            if arch.get("init.nash").is_none() && arch.get("init.sh").is_none() {
                return Err("not a valid .nap plugin (missing plugin.toml and init.nash)".into());
            }
            if !is_valid_plugin_name(fallback) {
                return Err(format!(
                    "missing plugin.toml and filename `{}` is not a valid plugin name",
                    fallback
                ));
            }
            PluginManifest {
                name: fallback.to_string(),
                version: "0.0.0".into(),
                description: String::new(),
                author: String::new(),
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

fn resolve_target(spec: &str) -> Result<PathBuf, String> {
    if spec.contains('/') || spec.ends_with(".nap") || spec.ends_with(".nap.disabled") || spec.ends_with(".zip") {
        let p = Path::new(spec);
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        return Err(format!("{}: No such file", spec));
    }
    if !is_valid_plugin_name(spec) {
        return Err(format!("invalid plugin name `{}`", spec));
    }
    let dir = plugins_dir();
    let enabled = dir.join(format!("{}.nap", spec));
    if enabled.is_file() {
        return Ok(enabled);
    }
    let disabled = dir.join(format!("{}.nap.disabled", spec));
    if disabled.is_file() {
        return Ok(disabled);
    }
    Err(format!("plugin `{}` not found", spec))
}

fn collect_pack_paths(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf, u32)>,
) -> Result<(), String> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| format!("{}: {}", dir.display(), e))?
        .filter_map(|e| e.ok())
        .collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let fname = entry.file_name();
        let fname_str = fname.to_string_lossy();
        if matches!(fname_str.as_ref(), ".git" | ".DS_Store" | ".nap_stamp")
            || fname_str.ends_with(".nap")
        {
            continue;
        }
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("{}: {}", path.display(), e))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_pack_paths(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| format!("path error: {}", e))?
                .to_string_lossy()
                .replace('\\', "/");
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                meta.permissions().mode() & 0o777
            };
            #[cfg(not(unix))]
            let mode = 0o644u32;
            out.push((rel, path, mode));
        }
    }
    Ok(())
}

fn read_pack_files_parallel(
    specs: Vec<(String, PathBuf, u32)>,
) -> Result<Vec<(String, Vec<u8>, u32)>, String> {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8);
    if specs.len() < 4 || threads <= 1 {
        let mut out = Vec::with_capacity(specs.len());
        for (rel, path, mode) in specs {
            let data =
                std::fs::read(&path).map_err(|e| format!("{}: {}", path.display(), e))?;
            out.push((rel, data, mode));
        }
        return Ok(out);
    }

    let workers = threads.min(specs.len());
    let chunk_size = (specs.len() + workers - 1) / workers;
    let mut parts: Vec<(usize, Result<(String, Vec<u8>, u32), String>)> =
        Vec::with_capacity(specs.len());
    std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for (chunk_idx, chunk) in specs.chunks(chunk_size).enumerate() {
            let base = chunk_idx * chunk_size;
            handles.push(s.spawn(move || {
                let mut local = Vec::with_capacity(chunk.len());
                for (offset, (rel, path, mode)) in chunk.iter().enumerate() {
                    let res = std::fs::read(path)
                        .map(|data| (rel.clone(), data, *mode))
                        .map_err(|e| format!("{}: {}", path.display(), e));
                    local.push((base + offset, res));
                }
                local
            }));
        }
        for h in handles {
            if let Ok(part) = h.join() {
                parts.extend(part);
            }
        }
    });
    parts.sort_by_key(|(idx, _)| *idx);
    let mut out = Vec::with_capacity(parts.len());
    for (_, res) in parts {
        out.push(res?);
    }
    Ok(out)
}

pub fn pack_directory(
    src_dir: &Path,
    output: Option<&Path>,
) -> Result<(PathBuf, PluginManifest, usize), String> {
    if !src_dir.is_dir() {
        return Err(format!("{}: not a directory", src_dir.display()));
    }
    let manifest_name;
    let manifest_path = if src_dir.join("plugin.toml").symlink_metadata().is_ok() {
        manifest_name = "plugin.toml";
        src_dir.join("plugin.toml")
    } else if src_dir.join("manifest.toml").symlink_metadata().is_ok() {
        manifest_name = "manifest.toml";
        src_dir.join("manifest.toml")
    } else {
        return Err(format!("{}: missing plugin.toml", src_dir.display()));
    };
    let manifest_meta = std::fs::symlink_metadata(&manifest_path)
        .map_err(|e| format!("{}: {}", manifest_path.display(), e))?;
    if manifest_meta.file_type().is_symlink() || !manifest_meta.is_file() {
        return Err(format!(
            "{}: manifest must be a regular file (symlinks are not allowed)",
            manifest_path.display()
        ));
    }

    let canon_dir = src_dir.canonicalize().unwrap_or_else(|_| src_dir.to_path_buf());
    let fallback = canon_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("plugin");
    let manifest_text = std::fs::read_to_string(&manifest_path)
        .map_err(|e| format!("{}: {}", manifest_path.display(), e))?;
    let mut manifest = parse_manifest(&manifest_text, fallback)?;

    let mut specs = Vec::new();
    collect_pack_paths(src_dir, src_dir, &mut specs)?;
    if specs.is_empty() {
        return Err(format!("{}: directory has no files to pack", src_dir.display()));
    }
    let files = read_pack_files_parallel(specs)?;
    if !files.iter().any(|(n, _, _)| n == manifest_name) {
        return Err(format!("{}: missing {} in packed files", src_dir.display(), manifest_name));
    }

    if manifest.entry.is_empty() {
        if files.iter().any(|(n, _, _)| n == "init.nash") {
            manifest.entry = "init.nash".into();
        } else if files.iter().any(|(n, _, _)| n == "init.sh") {
            manifest.entry = "init.sh".into();
        } else {
            return Err(format!("{}: missing entry script `init.nash`", src_dir.display()));
        }
    } else if !files.iter().any(|(n, _, _)| n == &manifest.entry) {
        return Err(format!(
            "{}: entry script `{}` does not exist",
            src_dir.display(),
            manifest.entry
        ));
    }

    let refs: Vec<(&str, &[u8], u32)> = files
        .iter()
        .map(|(n, d, m)| (n.as_str(), d.as_slice(), *m))
        .collect();
    let zip_bytes = zip::write_zip(&refs)?;

    let out_path = match output {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from(format!("{}.nap", manifest.name)),
    };
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("{}: {}", parent.display(), e))?;
        }
    }
    std::fs::write(&out_path, &zip_bytes)
        .map_err(|e| format!("{}: {}", out_path.display(), e))?;
    Ok((out_path, manifest, files.len()))
}

pub fn cmd_plugin(args: &[String]) -> i32 {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("list");
    match sub {
        "help" | "-h" | "--help" => {
            print!("{}", PLUGIN_HELP);
            0
        }
        "dir" => {
            println!("{}", plugins_dir().display());
            0
        }
        "list" | "ls" => cmd_list(),
        "install" => cmd_install(&args[1..]),
        "search" | "available" => cmd_search(&args[1..]),
        "remove" | "uninstall" | "rm" => cmd_remove(&args[1..]),
        "enable" => cmd_toggle(&args[1..], true),
        "disable" => cmd_toggle(&args[1..], false),
        "info" => cmd_info(&args[1..]),
        "pack" => cmd_pack(&args[1..]),
        "new" => cmd_new(&args[1..]),
        other => {
            eprintln!("nashed plugin: unknown subcommand `{}'\n\n{}", other, PLUGIN_HELP);
            2
        }
    }
}

fn cmd_search(args: &[String]) -> i32 {
    let mut query: Option<&str> = None;
    for a in args {
        match a.as_str() {
            "-h" | "--help" => {
                println!("usage: nashed plugin search [query]\n\nLists available packages from github.com/fourtexec/nash-packages.");
                return 0;
            }
            other if other.starts_with('-') || query.is_some() => {
                eprintln!("nashed plugin search: unexpected argument `{}'", other);
                return 2;
            }
            other => query = Some(other),
        }
    }
    packages::cmd_list_packages(query, "nashed plugin search")
}

fn cmd_list() -> i32 {
    struct Row {
        version: String,
        status: String,
        description: String,
    }
    let dir = plugins_dir();
    let mut rows: BTreeMap<String, Row> = BTreeMap::new();

    let mut targets: Vec<(PathBuf, bool)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let path = e.path();
            if !path.is_file() {
                continue;
            }
            let fname = e.file_name().to_string_lossy().into_owned();
            if fname.ends_with(".nap") {
                targets.push((path, false));
            } else if fname.ends_with(".nap.disabled") {
                targets.push((path, true));
            }
        }
    }

    let inspect_row = |(path, disabled): &(PathBuf, bool)| -> (String, Row) {
        match inspect_nap(path) {
            Ok((_, m)) => (
                m.name,
                Row {
                    version: m.version,
                    status: if *disabled {
                        "disabled".into()
                    } else {
                        "enabled".into()
                    },
                    description: m.description,
                },
            ),
            Err(err) => {
                let name = fallback_name_from_path(path);
                (
                    name,
                    Row {
                        version: "?".into(),
                        status: "invalid".into(),
                        description: err,
                    },
                )
            }
        }
    };

    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8);

    if targets.len() >= 2 && threads > 1 {
        let workers = threads.min(targets.len());
        let chunk_size = (targets.len() + workers - 1) / workers;
        let mut results: Vec<(String, Row)> = Vec::with_capacity(targets.len());
        std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for chunk in targets.chunks(chunk_size) {
                handles.push(s.spawn(move || {
                    chunk.iter().map(inspect_row).collect::<Vec<_>>()
                }));
            }
            for h in handles {
                if let Ok(part) = h.join() {
                    results.extend(part);
                }
            }
        });
        for (name, row) in results {
            rows.insert(name, row);
        }
    } else {
        for target in &targets {
            let (name, row) = inspect_row(target);
            rows.insert(name, row);
        }
    }

    if rows.is_empty() {
        println!("no plugins installed (dir: {})", dir.display());
        return 0;
    }

    let name_w = rows.keys().map(|k| k.len()).max().unwrap_or(4).max(4);
    let ver_w = rows.values().map(|r| r.version.len()).max().unwrap_or(7).max(7);
    let st_w = rows.values().map(|r| r.status.len()).max().unwrap_or(6).max(6);
    println!(
        "{:<nw$}  {:<vw$}  {:<sw$}  {}",
        "NAME",
        "VERSION",
        "STATUS",
        "DESCRIPTION",
        nw = name_w,
        vw = ver_w,
        sw = st_w
    );
    for (name, r) in rows {
        println!(
            "{:<nw$}  {:<vw$}  {:<sw$}  {}",
            name,
            r.version,
            r.status,
            r.description,
            nw = name_w,
            vw = ver_w,
            sw = st_w
        );
    }
    0
}

pub fn install_local_files(files: &[String], force: bool, ctx: &str) -> i32 {
    if files.is_empty() {
        return 0;
    }
    let dir = plugins_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("{}: {}: {}", ctx, dir.display(), e);
        return 1;
    }
    let nash_ver = installed_nash_version();

    // Validate and inspect multiple .nap archives in parallel before installing
    // in deterministic argument order.
    let validate_one = |file: &str| -> Result<PluginManifest, String> {
        let src = Path::new(file);
        if !src.is_file() {
            return Err("No such file".into());
        }
        let (_, manifest) = inspect_nap(src)?;
        Ok(manifest)
    };

    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8);

    let inspected: Vec<Result<PluginManifest, String>> = if files.len() >= 2 && threads > 1 {
        let workers = threads.min(files.len());
        let chunk_size = (files.len() + workers - 1) / workers;
        let mut results: Vec<(usize, Result<PluginManifest, String>)> =
            Vec::with_capacity(files.len());
        std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for (chunk_idx, chunk) in files.chunks(chunk_size).enumerate() {
                let base = chunk_idx * chunk_size;
                handles.push(s.spawn(move || {
                    let mut local = Vec::with_capacity(chunk.len());
                    for (offset, file) in chunk.iter().enumerate() {
                        local.push((base + offset, validate_one(file)));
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
        results.into_iter().map(|(_, r)| r).collect()
    } else {
        files.iter().map(|f| validate_one(f)).collect()
    };

    let mut code = 0;

    for (file, manifest_res) in files.iter().zip(inspected) {
        let src = Path::new(file);
        let manifest = match manifest_res {
            Ok(m) => m,
            Err(e) => {
                eprintln!("{}: {}: {}", ctx, file, e);
                code = 1;
                continue;
            }
        };
        if let (Some(ref req), Some(ref cur)) = (&manifest.min_nash, &nash_ver) {
            if let Err(e) = check_min_nash(cur, req) {
                eprintln!("{}: {}: {}", ctx, file, e);
                code = 1;
                continue;
            }
        }
        let dest = dir.join(format!("{}.nap", manifest.name));
        let disabled = dir.join(format!("{}.nap.disabled", manifest.name));
        if (dest.exists() || disabled.exists()) && !force {
            eprintln!(
                "{}: `{}' is already installed (use --force to overwrite)",
                ctx, manifest.name
            );
            code = 1;
            continue;
        }
        let dir_str = dir.to_string_lossy();
        let tmp_prefix = format!(".{}.nap.tmp.", manifest.name);
        let (tmp_path, mut tmp_file) = match sys::create_temp_file(&dir_str, &tmp_prefix, 0o644) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("{}: failed to create temp file: {}", ctx, e);
                code = 1;
                continue;
            }
        };
        let copy_res = std::fs::File::open(src)
            .and_then(|mut r| std::io::copy(&mut r, &mut tmp_file))
            .and_then(|_| std::fs::rename(&tmp_path, &dest));
        if let Err(e) = copy_res {
            let _ = std::fs::remove_file(&tmp_path);
            eprintln!("{}: failed to install `{}': {}", ctx, manifest.name, e);
            code = 1;
            continue;
        }
        let _ = std::fs::remove_file(&disabled);
        let cache = dir.join(".cache").join(&manifest.name);
        if cache.exists() {
            let _ = std::fs::remove_dir_all(&cache);
        }
        println!("installed plugin {} {} -> {}", manifest.name, manifest.version, dest.display());
    }
    code
}

fn cmd_install(args: &[String]) -> i32 {
    let mut force = false;
    let mut targets = Vec::new();
    for a in args {
        match a.as_str() {
            "-h" | "--help" => {
                println!("usage: nashed plugin install [-f|--force] <file.nap|package[@version]>...");
                return 0;
            }
            "-f" | "--force" => force = true,
            other if other.starts_with('-') => {
                eprintln!("nashed plugin install: unknown option `{}'", other);
                return 2;
            }
            _ => targets.push(a.clone()),
        }
    }
    if targets.is_empty() {
        eprintln!("nashed plugin install: usage: nashed plugin install [-f|--force] <file.nap|package[@version]>...");
        return 2;
    }

    let mut local_files = Vec::new();
    let mut remote_specs = Vec::new();
    for t in targets {
        let is_pkg_at_ver = t
            .split_once('@')
            .map(|(before, _)| !before.contains('/') && !t.ends_with(".nap") && !t.ends_with(".nap.disabled") && !t.ends_with(".zip"))
            .unwrap_or(false);
        if !is_pkg_at_ver
            && (t.contains('/')
                || t.ends_with(".nap")
                || t.ends_with(".nap.disabled")
                || t.ends_with(".zip"))
        {
            local_files.push(t);
        } else {
            match packages::parse_package_spec(&t) {
                Ok(spec) => remote_specs.push(spec),
                Err(e) => {
                    eprintln!("nashed plugin install: {}", e);
                    return 2;
                }
            }
        }
    }

    let mut code = 0;
    if !local_files.is_empty() {
        let c = install_local_files(&local_files, force, "nashed plugin install");
        if c != 0 {
            code = c;
        }
    }
    if !remote_specs.is_empty() {
        let c = packages::install_remote_packages(&remote_specs, force, "nashed plugin install");
        if c != 0 {
            code = c;
        }
    }
    code
}

fn cmd_remove(args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("nashed plugin remove: usage: nashed plugin remove <name>...");
        return 2;
    }
    if matches!(args[0].as_str(), "-h" | "--help") {
        println!("usage: nashed plugin remove <name>...");
        return 0;
    }
    let dir = plugins_dir();
    let mut code = 0;
    for name in args {
        if !is_valid_plugin_name(name) {
            eprintln!("nashed plugin remove: invalid plugin name `{}'", name);
            code = 1;
            continue;
        }
        let enabled = dir.join(format!("{}.nap", name));
        let disabled = dir.join(format!("{}.nap.disabled", name));
        let cache = dir.join(".cache").join(name);
        let mut removed = false;
        if enabled.exists() {
            if let Err(e) = std::fs::remove_file(&enabled) {
                eprintln!("nashed plugin remove: {}: {}", enabled.display(), e);
                code = 1;
                continue;
            }
            removed = true;
        }
        if disabled.exists() {
            if let Err(e) = std::fs::remove_file(&disabled) {
                eprintln!("nashed plugin remove: {}: {}", disabled.display(), e);
                code = 1;
                continue;
            }
            removed = true;
        }
        if cache.exists() {
            let _ = std::fs::remove_dir_all(&cache);
        }
        if !removed {
            eprintln!("nashed plugin remove: plugin `{}' not found", name);
            code = 1;
        } else {
            println!("removed plugin {}", name);
        }
    }
    code
}

fn cmd_toggle(args: &[String], enable: bool) -> i32 {
    let verb = if enable { "enable" } else { "disable" };
    if args.is_empty() {
        eprintln!("nashed plugin {}: usage: nashed plugin {} <name>...", verb, verb);
        return 2;
    }
    if matches!(args[0].as_str(), "-h" | "--help") {
        println!("usage: nashed plugin {} <name>...", verb);
        return 0;
    }
    let dir = plugins_dir();
    let mut code = 0;
    for name in args {
        if !is_valid_plugin_name(name) {
            eprintln!("nashed plugin {}: invalid plugin name `{}'", verb, name);
            code = 1;
            continue;
        }
        let enabled = dir.join(format!("{}.nap", name));
        let disabled = dir.join(format!("{}.nap.disabled", name));
        if enable {
            if disabled.is_file() {
                if let Err(e) = std::fs::rename(&disabled, &enabled) {
                    eprintln!("nashed plugin enable: {}: {}", name, e);
                    code = 1;
                    continue;
                }
                println!("enabled plugin {}", name);
            } else if enabled.is_file() {
                println!("plugin {} is already enabled", name);
            } else {
                eprintln!("nashed plugin enable: plugin `{}' is not installed", name);
                code = 1;
            }
        } else if enabled.is_file() {
            if let Err(e) = std::fs::rename(&enabled, &disabled) {
                eprintln!("nashed plugin disable: {}: {}", name, e);
                code = 1;
                continue;
            }
            println!("disabled plugin {}", name);
        } else if disabled.is_file() {
            println!("plugin {} is already disabled", name);
        } else {
            eprintln!("nashed plugin disable: plugin `{}' is not installed", name);
            code = 1;
        }
    }
    code
}

fn cmd_info(args: &[String]) -> i32 {
    let Some(spec) = args.first() else {
        eprintln!("nashed plugin info: usage: nashed plugin info <path.nap|name>");
        return 2;
    };
    if matches!(spec.as_str(), "-h" | "--help") {
        println!("usage: nashed plugin info <path.nap|name>");
        return 0;
    }
    let path = match resolve_target(spec) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("nashed plugin info: {}", e);
            return 1;
        }
    };
    let (arch, m) = match inspect_nap(&path) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("nashed plugin info: {}: {}", spec, e);
            return 1;
        }
    };
    let in_plugins_dir = match (
        path.parent().and_then(|p| p.canonicalize().ok()),
        plugins_dir().canonicalize().ok(),
    ) {
        (Some(p), Some(d)) => p == d,
        _ => path.parent() == Some(plugins_dir().as_path()),
    };
    let status = if in_plugins_dir {
        if path.to_string_lossy().ends_with(".nap.disabled") {
            "disabled"
        } else {
            "enabled"
        }
    } else {
        "not installed"
    };
    println!("name:        {}", m.name);
    println!("version:     {}", m.version);
    if !m.description.is_empty() {
        println!("description: {}", m.description);
    }
    if !m.author.is_empty() {
        println!("author:      {}", m.author);
    }
    println!("entry:       {}", m.entry);
    if let Some(ref req) = m.min_nash {
        println!("min_nash:    {}", req);
    }
    println!("status:      {}", status);
    println!("archive:     {}", path.display());
    let mut files: Vec<&str> = arch
        .entries
        .iter()
        .filter(|e| !e.is_dir)
        .map(|e| e.name.as_str())
        .collect();
    files.sort();
    println!("files ({}):", files.len());
    for f in files {
        println!("  {}", f);
    }
    0
}

fn cmd_pack(args: &[String]) -> i32 {
    let Some(src) = args.first() else {
        eprintln!("nashed plugin pack: usage: nashed plugin pack <dir> [output.nap]");
        return 2;
    };
    if matches!(src.as_str(), "-h" | "--help") {
        println!("usage: nashed plugin pack <dir> [output.nap]");
        return 0;
    }
    let out_arg = args.get(1).map(Path::new);
    match pack_directory(Path::new(src), out_arg) {
        Ok((out_path, m, count)) => {
            println!(
                "packed {} {} ({} files) -> {}",
                m.name,
                m.version,
                count,
                out_path.display()
            );
            0
        }
        Err(e) => {
            eprintln!("nashed plugin pack: {}", e);
            1
        }
    }
}

fn cmd_new(args: &[String]) -> i32 {
    let Some(name) = args.first() else {
        eprintln!("nashed plugin new: usage: nashed plugin new <name> [dir]");
        return 2;
    };
    if matches!(name.as_str(), "-h" | "--help") {
        println!("usage: nashed plugin new <name> [dir]");
        return 0;
    }
    if !is_valid_plugin_name(name) {
        eprintln!("nashed plugin new: invalid plugin name `{}'", name);
        return 2;
    }
    let dir = PathBuf::from(args.get(1).map(|s| s.as_str()).unwrap_or(name.as_str()));
    if dir.exists() {
        eprintln!("nashed plugin new: `{}' already exists", dir.display());
        return 1;
    }
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("nashed plugin new: {}: {}", dir.display(), e);
        return 1;
    }
    let fn_name = name.replace(['-', '.'], "_");
    let manifest = format!(
        "name = \"{}\"\nversion = \"0.1.0\"\ndescription = \"A nash plugin\"\nauthor = \"\"\nentry = \"init.nash\"\nmin_nash = \"1.0.0\"\n",
        name
    );
    let init = format!(
        "# {} plugin entrypoint\n\
         # Available during load: $NASH_PLUGIN_NAME, $NASH_PLUGIN_VERSION, $NASH_PLUGIN_DIR, $NASH_PLUGIN_FILE\n\
         # Hook arrays: precmd_functions+=(fn), preexec_functions+=(fn), chpwd_functions+=(fn)\n\n\
         fn {}(target=world) {{\n\
         \techo \"hello from {}, $target!\"\n\
         }}\n",
        name, fn_name, name
    );
    let readme = format!(
        "# {name}\n\n\
         A `.nap` plugin for `nash`.\n\n\
         ## Package and install\n\n\
         ```sh\n\
         nashed plugin pack {dir} {name}.nap\n\
         nashed plugin install {name}.nap\n\
         ```\n",
        name = name,
        dir = dir.display()
    );
    for (file, body) in [
        ("plugin.toml", manifest),
        ("init.nash", init),
        ("README.md", readme),
    ] {
        if let Err(e) = std::fs::write(dir.join(file), body) {
            eprintln!("nashed plugin new: failed to write {}: {}", file, e);
            return 1;
        }
    }
    println!("created plugin scaffold in {}", dir.display());
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_parsing_and_semver() {
        let m = parse_manifest(
            "name = \"demo\"\nversion = \"1.2.3\"\ndescription = \"Test\"\nentry = \"init.nash\"\nmin_nash = \"1.0.0\"\n",
            "fallback",
        )
        .unwrap();
        assert_eq!(m.name, "demo");
        assert_eq!(m.version, "1.2.3");
        assert!(parse_manifest("name = \"../bad\"\n", "x").is_err());
        assert!(check_min_nash("1.0.1", "1.0.0").is_ok());
        assert!(check_min_nash("1.0.1", "2.0.0").is_err());
        assert!(check_min_nash("dev3", "9.9.9").is_ok());
    }
}
