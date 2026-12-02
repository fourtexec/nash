//! Integration tests for `nashed plugin` management commands.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "nashed_plugin_test_{}_{}_{}",
        label,
        std::process::id(),
        id
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_nashed(data_dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nashed"))
        .env("NASH_DATA_DIR", data_dir)
        .env("HOME", data_dir)
        .args(args)
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn plugin_pack_info_install_list_toggle_remove() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let src_dir = workspace_root.join("examples/plugins/bookmarks");
    let nap_file = workspace_root.join("examples/plugins/bookmarks.nap");
    assert!(nap_file.is_file(), "examples/plugins/bookmarks.nap must exist");

    let tmp = temp_dir("lifecycle");
    let repacked = tmp.join("repacked.nap");

    // help & dir
    let o = run_nashed(&tmp, &["plugin", "--help"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(stdout(&o).contains("nashed plugin <subcommand>"));

    let o = run_nashed(&tmp, &["plugin", "dir"]);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(stdout(&o).trim(), tmp.join("plugins").to_string_lossy());

    // pack & info
    let o = run_nashed(
        &tmp,
        &[
            "plugin",
            "pack",
            src_dir.to_str().unwrap(),
            repacked.to_str().unwrap(),
        ],
    );
    assert_eq!(o.status.code(), Some(0), "stderr: {}", stderr(&o));
    assert!(stdout(&o).contains("packed bookmarks 1.0.0"));

    let o = run_nashed(&tmp, &["plugin", "info", repacked.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", stderr(&o));
    let info = stdout(&o);
    assert!(info.contains("name:        bookmarks"), "info: {}", info);
    assert!(info.contains("lib/store.nash"), "info: {}", info);

    // install
    let o = run_nashed(&tmp, &["plugin", "install", nap_file.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", stderr(&o));
    assert!(stdout(&o).contains("installed plugin bookmarks 1.0.0"));
    assert!(tmp.join("plugins/bookmarks.nap").is_file());

    // duplicate install without --force fails; --force succeeds
    let o = run_nashed(&tmp, &["plugin", "install", nap_file.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("already installed"));

    let o = run_nashed(
        &tmp,
        &["plugin", "install", "--force", nap_file.to_str().unwrap()],
    );
    assert_eq!(o.status.code(), Some(0), "stderr: {}", stderr(&o));

    // list shows enabled
    let o = run_nashed(&tmp, &["plugin", "list"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(stdout(&o).contains("bookmarks"));
    assert!(stdout(&o).contains("enabled"));

    // disable -> list shows disabled -> enable -> list shows enabled
    let o = run_nashed(&tmp, &["plugin", "disable", "bookmarks"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(tmp.join("plugins/bookmarks.nap.disabled").is_file());

    let o = run_nashed(&tmp, &["plugin", "list"]);
    assert!(stdout(&o).contains("disabled"));

    let o = run_nashed(&tmp, &["plugin", "enable", "bookmarks"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(tmp.join("plugins/bookmarks.nap").is_file());

    // remove clears archive and cache
    std::fs::create_dir_all(tmp.join("plugins/.cache/bookmarks")).unwrap();
    let o = run_nashed(&tmp, &["plugin", "remove", "bookmarks"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(!tmp.join("plugins/bookmarks.nap").exists());
    assert!(!tmp.join("plugins/.cache/bookmarks").exists());

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn plugin_new_pack_and_security_rejections() {
    let tmp = temp_dir("new_sec");
    let scaffold_dir = tmp.join("greeter");
    let packed = tmp.join("greeter.nap");

    let o = run_nashed(
        &tmp,
        &["plugin", "new", "greeter", scaffold_dir.to_str().unwrap()],
    );
    assert_eq!(o.status.code(), Some(0), "stderr: {}", stderr(&o));
    assert!(scaffold_dir.join("plugin.toml").is_file());
    assert!(scaffold_dir.join("init.nash").is_file());

    let o = run_nashed(
        &tmp,
        &[
            "plugin",
            "pack",
            scaffold_dir.to_str().unwrap(),
            packed.to_str().unwrap(),
        ],
    );
    assert_eq!(o.status.code(), Some(0), "stderr: {}", stderr(&o));

    let o = run_nashed(&tmp, &["plugin", "install", packed.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", stderr(&o));

    // Security: traversal, symlink, CRC corruption rejected by `nashed plugin install`.
    let py = r##"
import zipfile, os, sys
d = sys.argv[1]
with zipfile.ZipFile(os.path.join(d, "trav.nap"), "w") as z:
    z.writestr("../escape.nash", "echo bad\n")
with zipfile.ZipFile(os.path.join(d, "sym.nap"), "w") as z:
    info = zipfile.ZipInfo("init.nash")
    info.create_system = 3
    info.external_attr = (0o120777 << 16)
    z.writestr(info, "/etc/passwd")
with zipfile.ZipFile(os.path.join(d, "badcrc.nap"), "w") as z:
    z.writestr("plugin.toml", 'name = "badcrc"\nversion = "1.0.0"\n')
    z.writestr("init.nash", "echo ok\n")
b = bytearray(open(os.path.join(d, "badcrc.nap"), "rb").read())
b[b.index(b"echo ok")] ^= 1
open(os.path.join(d, "badcrc.nap"), "wb").write(b)
"##;
    let py_out = Command::new("python3")
        .args(["-c", py])
        .arg(&tmp)
        .output()
        .unwrap();
    assert!(py_out.status.success());

    for (file, needle) in [
        ("trav.nap", "escapes archive root"),
        ("sym.nap", "symlink"),
        ("badcrc.nap", "CRC-32 mismatch"),
    ] {
        let p = tmp.join(file);
        let o = run_nashed(&tmp, &["plugin", "install", p.to_str().unwrap()]);
        assert_eq!(o.status.code(), Some(1), "expected failure for {}", file);
        assert!(
            stderr(&o).contains(needle),
            "expected `{}` in stderr for {}, got: {}",
            needle,
            file,
            stderr(&o)
        );
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn parallel_pack_install_and_list_many_plugins() {
    let tmp = temp_dir("parallel_ops");
    let mut nap_paths = Vec::new();

    for idx in 0..4 {
        let name = format!("batch{}", idx);
        let dir = tmp.join(format!("src_{}", name));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(
            dir.join("plugin.toml"),
            format!(
                "name = \"{}\"\nversion = \"2.{}.0\"\ndescription = \"Batch plugin {}\"\nentry = \"init.nash\"\n",
                name, idx, idx
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("init.nash"),
            format!("fn {}_run() {{ echo {}; }}\n", name, name),
        )
        .unwrap();
        // Write 6 data files (>16KB total) to trigger parallel file read + parallel CRC-32 write_zip + parallel ZIP decode.
        for f in 0..6 {
            let body = format!("plugin={} file={} {}\n", name, f, "0123456789abcdef".repeat(256));
            std::fs::write(dir.join(format!("data/blob_{}.txt", f)), body).unwrap();
        }
        let out_nap = tmp.join(format!("{}.nap", name));
        let o = run_nashed(
            &tmp,
            &[
                "plugin",
                "pack",
                dir.to_str().unwrap(),
                out_nap.to_str().unwrap(),
            ],
        );
        assert_eq!(o.status.code(), Some(0), "pack failed: {}", stderr(&o));
        assert!(stdout(&o).contains("(8 files)"), "out: {}", stdout(&o));
        nap_paths.push(out_nap);
    }

    // Parallel multi-plugin install in one invocation.
    let mut install_args = vec!["plugin", "install"];
    let path_strs: Vec<String> = nap_paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    for s in &path_strs {
        install_args.push(s.as_str());
    }
    let o = run_nashed(&tmp, &install_args);
    assert_eq!(o.status.code(), Some(0), "install failed: {}", stderr(&o));
    let inst_out = stdout(&o);
    for idx in 0..4 {
        assert!(
            inst_out.contains(&format!("installed plugin batch{} 2.{}.0", idx, idx)),
            "inst_out: {}",
            inst_out
        );
    }

    // Parallel list across all 4 installed plugins.
    let o = run_nashed(&tmp, &["plugin", "list"]);
    assert_eq!(o.status.code(), Some(0), "list failed: {}", stderr(&o));
    let list_out = stdout(&o);
    for idx in 0..4 {
        assert!(list_out.contains(&format!("batch{}", idx)), "list_out: {}", list_out);
        assert!(list_out.contains(&format!("2.{}.0", idx)), "list_out: {}", list_out);
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn top_level_install_accepts_local_nap_archive() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let nap_file = workspace_root.join("examples/plugins/bookmarks.nap");
    assert!(nap_file.is_file(), "examples/plugins/bookmarks.nap must exist");

    let tmp = temp_dir("top_level_nap");
    let o = run_nashed(&tmp, &["install", nap_file.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", stderr(&o));
    assert!(stdout(&o).contains("installed plugin bookmarks 1.0.0"));
    assert!(tmp.join("plugins/bookmarks.nap").is_file());

    // Duplicate install without --force fails; -f succeeds
    let o = run_nashed(&tmp, &["install", nap_file.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("already installed"));

    let o = run_nashed(&tmp, &["install", "-f", nap_file.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", stderr(&o));

    let _ = std::fs::remove_dir_all(&tmp);
}


