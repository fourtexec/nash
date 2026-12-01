//! End-to-end tests for nash's runtime `.nap` plugin loader.
//!
//! Plugin management (`install`, `remove`, `list`, `pack`, `new`, `enable`,
//! `disable`, `info`) lives in `nashed plugin`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "nash_plugin_runtime_{}_{}_{}",
        label,
        std::process::id(),
        id
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_nash(data_dir: &Path, extra_args: &[&str], script: &str) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nash"));
    cmd.env("NASH_DATA_DIR", data_dir);
    cmd.env("HOME", data_dir);
    cmd.env("NASH_RESTORE_DIR", "0");
    cmd.args(extra_args);
    cmd.args(["-c", script]);
    cmd.output().unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn plugin_builtin_removed_from_nash() {
    let tmp = temp_dir("no_builtin");
    let o = run_nash(&tmp, &["--norc"], "builtin plugin 2>&1");
    assert_eq!(o.status.code(), Some(1));
    assert!(
        stdout(&o).contains("not a shell builtin"),
        "expected plugin not to be a builtin, got: {}",
        stdout(&o)
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn example_bookmarks_plugin_autoload_and_runtime() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let nap_file = root.join("examples/plugins/bookmarks.nap");
    assert!(nap_file.is_file(), "examples/plugins/bookmarks.nap must exist");

    let tmp = temp_dir("bookmarks");
    let plugins_dir = tmp.join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::copy(&nap_file, plugins_dir.join("bookmarks.nap")).unwrap();

    let proj_dir = tmp.join("work/alpha");
    std::fs::create_dir_all(&proj_dir).unwrap();

    // Interactive shell auto-loads bookmarks.nap and exercises mark/marks/bm/jump/chpwd_functions/unmark.
    let script = format!(
        r#"
cd '{proj}'
mark proj
echo "active1=$NASH_BOOKMARK_ACTIVE"
cd '{tmp}'
echo "active2=${{NASH_BOOKMARK_ACTIVE:-none}}"
bm
jump proj
echo "pwd=$PWD"
echo "active3=$NASH_BOOKMARK_ACTIVE"
unmark proj
echo "active4=${{NASH_BOOKMARK_ACTIVE:-none}}"
"#,
        proj = proj_dir.display(),
        tmp = tmp.display()
    );
    let o = run_nash(&tmp, &["-i"], &script);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", stderr(&o));
    let out = stdout(&o);
    assert!(out.contains("active1=proj"), "out: {}", out);
    assert!(out.contains("active2=none"), "out: {}", out);
    assert!(out.contains(&format!("-> {}", proj_dir.display())), "out: {}", out);
    assert!(out.contains(&format!("pwd={}", proj_dir.display())), "out: {}", out);
    assert!(out.contains("active3=proj"), "out: {}", out);
    assert!(out.contains("active4=none"), "out: {}", out);

    // --no-plugins and --norc skip auto-loading.
    let o = run_nash(
        &tmp,
        &["-i", "--no-plugins"],
        "type mark >/dev/null 2>&1 && echo yes || echo skipped",
    );
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(stdout(&o).trim(), "skipped");

    let o = run_nash(
        &tmp,
        &["-i", "--norc"],
        "type mark >/dev/null 2>&1 && echo yes || echo skipped",
    );
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(stdout(&o).trim(), "skipped");

    // Disabled (.nap.disabled) archives are not auto-loaded.
    std::fs::rename(
        plugins_dir.join("bookmarks.nap"),
        plugins_dir.join("bookmarks.nap.disabled"),
    )
    .unwrap();
    let o = run_nash(
        &tmp,
        &["-i"],
        "type mark >/dev/null 2>&1 && echo yes || echo disabled_ok",
    );
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(stdout(&o).trim(), "disabled_ok");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn deflated_wrapped_archives_and_runtime_security() {
    let tmp = temp_dir("runtime_sec");
    let plugins_dir = tmp.join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();

    let py = r##"
import zipfile, os, sys

d = sys.argv[1]

# 1. Deflated archive with single top-level wrapper folder
with zipfile.ZipFile(os.path.join(d, "wrapped.nap"), "w", compression=zipfile.ZIP_DEFLATED) as z:
    z.writestr("wrapped-plug/plugin.toml", 'name = "wrapped"\nversion = "2.1.0"\nentry = "init.nash"\n')
    big_comment = "# " + ("deflate-lz77-repeat-pattern-" * 80) + "\n"
    z.writestr("wrapped-plug/init.nash", big_comment + 'fn wrapped_hi(x=ok) { echo "wrapped:$x"; }\n')

# 2. Traversal archive
with zipfile.ZipFile(os.path.join(d, "evil_traversal.nap"), "w", compression=zipfile.ZIP_STORED) as z:
    z.writestr("../escape.nash", "echo pwned\n")

# 3. Symlink archive
with zipfile.ZipFile(os.path.join(d, "evil_symlink.nap"), "w", compression=zipfile.ZIP_STORED) as z:
    info = zipfile.ZipInfo("init.nash")
    info.create_system = 3
    info.external_attr = (0o120777 << 16)
    z.writestr(info, "/etc/passwd")

# 4. Incompatible min_nash archive
with zipfile.ZipFile(os.path.join(d, "future.nap"), "w", compression=zipfile.ZIP_DEFLATED) as z:
    z.writestr("plugin.toml", 'name = "future"\nversion = "1.0.0"\nmin_nash = "99.0.0"\n')
    z.writestr("init.nash", "echo hi\n")

# 5. Failing init.nash rollback test
with zipfile.ZipFile(os.path.join(d, "broken.nap"), "w", compression=zipfile.ZIP_DEFLATED) as z:
    z.writestr("plugin.toml", 'name = "broken"\nversion = "1.0.0"\n')
    z.writestr("init.nash", "fn leaked_fn() { echo bad; }\nalias leaked_al='echo bad'\nreturn 1\n")

# 6. Corrupted CRC archive
with zipfile.ZipFile(os.path.join(d, "corrupt_crc.nap"), "w", compression=zipfile.ZIP_STORED) as z:
    z.writestr("plugin.toml", 'name = "corrupt"\nversion = "1.0.0"\n')
    z.writestr("init.nash", "echo ok\n")
bad_crc = bytearray(open(os.path.join(d, "corrupt_crc.nap"), "rb").read())
idx = bad_crc.index(b"echo ok")
bad_crc[idx] ^= 0x01
open(os.path.join(d, "corrupt_crc.nap"), "wb").write(bad_crc)

# 7. Tampered LFH filename archive
bad_lfh = bytearray(open(os.path.join(d, "wrapped.nap"), "rb").read())
bad_lfh[45] ^= 0xFF
open(os.path.join(d, "corrupt_lfh.nap"), "wb").write(bad_lfh)
"##;
    let py_out = Command::new("python3")
        .args(["-c", py])
        .arg(&plugins_dir)
        .output()
        .unwrap();
    assert!(py_out.status.success(), "python3 failed: {}", stderr(&py_out));

    // All bad plugins are rejected with warnings, while the valid Deflated+wrapped plugin loads cleanly
    // and failing init.nash rolls back its functions and aliases.
    let o = run_nash(
        &tmp,
        &["-i"],
        "wrapped_hi yes; type leaked_fn >/dev/null 2>&1 || echo fn_rolled_back; alias leaked_al >/dev/null 2>&1 || echo alias_rolled_back",
    );
    assert_eq!(o.status.code(), Some(0));
    let out = stdout(&o);
    let err = stderr(&o);
    assert!(out.contains("wrapped:yes"), "out: {} err: {}", out, err);
    assert!(out.contains("fn_rolled_back"), "out: {}", out);
    assert!(out.contains("alias_rolled_back"), "out: {}", out);
    assert!(err.contains("escapes archive root"), "err: {}", err);
    assert!(err.contains("symlink"), "err: {}", err);
    assert!(err.contains("requires nash >="), "err: {}", err);
    assert!(err.contains("CRC-32 mismatch"), "err: {}", err);
    assert!(err.contains("local header name mismatch"), "err: {}", err);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn parallel_multi_plugin_autoload_and_warm_cache() {
    let tmp = temp_dir("parallel_warm");
    let plugins_dir = tmp.join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();

    // Generate 6 multi-entry deflated .nap plugins (>16KB total each) to exercise
    // parallel plugin preparation, parallel ZIP entry decompression, and Slicing-by-8 CRC-32.
    let py = r##"
import zipfile, os, sys
d = sys.argv[1]
for idx in range(6):
    name = f"p{idx:02d}"
    path = os.path.join(d, f"{name}.nap")
    with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_DEFLATED) as z:
        z.writestr("plugin.toml", f'name = "{name}"\nversion = "1.{idx}.0"\nentry = "init.nash"\n')
        z.writestr(
            "init.nash",
            f'LOAD_ORDER+=" {name}"\nfn fn_{name}() {{ echo "{name}:$NASH_PLUGIN_VERSION"; }}\n',
        )
        for j in range(5):
            payload = (f"# {name} asset {j} " + ("abcdefgh01234567" * 256) + "\n")
            z.writestr(f"assets/part_{j}.txt", payload)
"##;
    let py_out = Command::new("python3")
        .args(["-c", py])
        .arg(&plugins_dir)
        .output()
        .unwrap();
    assert!(py_out.status.success(), "python3 failed: {}", stderr(&py_out));

    // Cold startup: parallel extract + deterministic sorted sourcing.
    let o1 = run_nash(&tmp, &["-i"], "echo \"ORDER:$LOAD_ORDER\"; fn_p00; fn_p05");
    assert_eq!(o1.status.code(), Some(0), "stderr: {}", stderr(&o1));
    let out1 = stdout(&o1);
    assert!(out1.contains("ORDER: p00 p01 p02 p03 p04 p05"), "out1: {}", out1);
    assert!(out1.contains("p00:"), "out1: {}", out1);
    assert!(out1.contains("p05:"), "out1: {}", out1);

    // Verify v2 warm-cache stamp was written for every plugin.
    let stamp = std::fs::read_to_string(plugins_dir.join(".cache/p03/.nap_stamp")).unwrap();
    assert!(stamp.contains("\nv2\tp03\t1.3.0\tinit.nash\t"), "stamp: {}", stamp);

    // Warm startup: hits zero-decompression stamp fast path with identical deterministic order.
    let o2 = run_nash(&tmp, &["-i"], "echo \"WARM:$LOAD_ORDER\"");
    assert_eq!(o2.status.code(), Some(0), "stderr: {}", stderr(&o2));
    assert!(
        stdout(&o2).contains("WARM: p00 p01 p02 p03 p04 p05"),
        "out2: {}",
        stdout(&o2)
    );

    // Self-healing: deleting an extracted entry while .nap_index exists transparently recovers.
    std::fs::remove_file(plugins_dir.join(".cache/p02/init.nash")).unwrap();
    let o3 = run_nash(&tmp, &["-i"], "echo \"HEAL:$LOAD_ORDER\"; fn_p02");
    assert_eq!(o3.status.code(), Some(0), "stderr: {}", stderr(&o3));
    assert!(
        stdout(&o3).contains("HEAL: p00 p01 p02 p03 p04 p05"),
        "out3: {}",
        stdout(&o3)
    );
    assert!(stdout(&o3).contains("p02:"), "out3: {}", stdout(&o3));

    // Updating a .nap archive invalidates .nap_index and loads the new version.
    let py_upd = r##"
import zipfile, os, sys
p = os.path.join(sys.argv[1], "p02.nap")
with zipfile.ZipFile(p, "w", compression=zipfile.ZIP_DEFLATED) as z:
    z.writestr("plugin.toml", 'name = "p02"\nversion = "9.9.9"\nentry = "init.nash"\n')
    z.writestr("init.nash", 'LOAD_ORDER+=" p02v9"\nP02_VER="$NASH_PLUGIN_VERSION"\nfn fn_p02() { echo "p02:$P02_VER"; }\n')
"##;
    let upd_out = Command::new("python3")
        .args(["-c", py_upd])
        .arg(&plugins_dir)
        .output()
        .unwrap();
    assert!(upd_out.status.success(), "python3 update failed");
    let o4 = run_nash(&tmp, &["-i"], "echo \"UPD:$LOAD_ORDER\"; fn_p02");
    assert_eq!(o4.status.code(), Some(0), "stderr: {}", stderr(&o4));
    assert!(stdout(&o4).contains("UPD: p00 p01 p02v9 p03 p04 p05"), "out4: {}", stdout(&o4));
    assert!(stdout(&o4).contains("p02:9.9.9"), "out4: {}", stdout(&o4));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn failing_plugin_rollback_restores_overwritten_definitions() {
    let tmp = temp_dir("rollback_overwrite");
    let plugins_dir = tmp.join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();

    std::fs::write(
        tmp.join(".nashrc"),
        "fn keep_fn() { echo original; }\nalias keep_al='echo orig_alias'\ncomplete -W 'alpha beta' keep_cmd\n",
    )
    .unwrap();

    let py = r##"
import zipfile, os, sys
p = os.path.join(sys.argv[1], "bad_overwrite.nap")
with zipfile.ZipFile(p, "w", compression=zipfile.ZIP_DEFLATED) as z:
    z.writestr("plugin.toml", 'name = "bad_overwrite"\nversion = "1.0.0"\n')
    z.writestr(
        "init.nash",
        "fn keep_fn() { echo hijacked; }\nalias keep_al='echo hijacked'\ncomplete -W 'evil' keep_cmd\nfn extra_fn() { echo bad; }\nreturn 2\n",
    )
"##;
    let py_out = Command::new("python3")
        .args(["-c", py])
        .arg(&plugins_dir)
        .output()
        .unwrap();
    assert!(py_out.status.success());

    let o = run_nash(
        &tmp,
        &["-i"],
        "keep_fn; alias keep_al; complete; type extra_fn >/dev/null 2>&1 || echo no_extra",
    );
    assert_eq!(o.status.code(), Some(0));
    let out = stdout(&o);
    assert!(out.contains("original"), "out: {}", out);
    assert!(out.contains("orig_alias"), "out: {}", out);
    assert!(out.contains("alpha beta"), "out: {}", out);
    assert!(!out.contains("hijacked"), "out: {}", out);
    assert!(out.contains("no_extra"), "out: {}", out);

    let _ = std::fs::remove_dir_all(&tmp);
}

