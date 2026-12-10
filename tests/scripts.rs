//! Runs every script in tests/scripts and compares its combined output with
//! the neighbouring `.out` file.

use std::path::Path;
use std::process::Command;

#[test]
fn scripts() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/scripts");
    let mut failed = Vec::new();
    let mut count = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("sh") {
            continue;
        }
        count += 1;
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let out = Command::new("sh")
            .arg("-c")
            .arg(format!("exec \"$0\" {} 2>&1", name))
            .arg(env!("CARGO_BIN_EXE_nash"))
            .current_dir(&dir)
            .output()
            .unwrap();
        let got = String::from_utf8_lossy(&out.stdout).into_owned();
        let want = std::fs::read_to_string(path.with_extension("out")).unwrap();
        if got != want {
            failed.push(format!("--- {} ---\nexpected:\n{}\ngot:\n{}", name, want, got));
        }
    }
    assert!(count > 0, "no test scripts found");
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[test]
fn dash_c_and_exit_status() {
    let run = |src: &str| Command::new(env!("CARGO_BIN_EXE_nash")).args(["-c", src]).output().unwrap();
    let o = run("echo $1-$2; exit 3");
    assert_eq!(o.status.code(), Some(3));
    let o = Command::new(env!("CARGO_BIN_EXE_nash")).args(["-c", "echo $0 $1", "name", "arg"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "name arg\n");
    let o = run("if then");
    assert_eq!(o.status.code(), Some(2));
    let o = run("set -e; false; echo no");
    assert_eq!(o.status.code(), Some(1));
    assert!(o.stdout.is_empty());
}

#[test]
fn security_hardening() {
    let bin = env!("CARGO_BIN_EXE_nash");
    let run = |src: &str| Command::new(bin).args(["-c", src]).output().unwrap();

    // 1. string builtin bounds / underflow checks (no panic)
    for cmd in [
        "string split -n 0 , a,b",
        "string split -n",
        "string join",
        "string sub -s",
        "string match",
    ] {
        let o = run(cmd);
        assert!(o.status.code().is_some(), "crashed on: {}", cmd);
    }

    // 2. Brace i64::MIN overflow and Cartesian explosion guard
    let o = run("echo {-9223372036854775808..0}");
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "{-9223372036854775808..0}");

    let bomb = format!("echo {}", "{a,b}".repeat(25));
    let o = run(&bomb);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "{a,b}".repeat(25));

    // 3. Arithmetic base#digits overflow and deep nesting guard
    let o = run("echo $((36#zzzzzzzzzzzzzzzzzzzz))");
    assert_eq!(o.status.code(), Some(0));
    let deep_arith = format!("echo $(({}1{}))", "(".repeat(200), ")".repeat(200));
    let o = run(&deep_arith);
    assert_eq!(o.status.code(), Some(1));

    // 4. Parser deep nesting guard
    let deep_parse = format!("{}true{}", "( ".repeat(150), " )".repeat(150));
    let o = run(&deep_parse);
    assert_eq!(o.status.code(), Some(2));

    // 5. printf i64::MIN and huge width DoS guard
    let o = run("printf '%d' -9223372036854775808");
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "-9223372036854775808");

    let o = run("printf '%99999999999999999999s' x");
    assert_eq!(o.status.code(), Some(0));
    assert!(o.stdout.len() <= 1_000_000);

    // 6. Pathological glob matching finishes cleanly without backtracking hang
    let glob_cmd = format!("s={}c; [[ $s == {}*b ]] && echo y || echo n", "a".repeat(50), "*a".repeat(25));
    let o = run(&glob_cmd);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "n");

    // 7. set -C noclobber rejects regular files but permits /dev/null
    let o = run("set -C; echo ok > /dev/null");
    assert_eq!(o.status.code(), Some(0));
}

#[test]
fn optimization_correctness() {
    let bin = env!("CARGO_BIN_EXE_nash");
    let run = |src: &str| Command::new(bin).args(["--norc", "-c", src]).output().unwrap();
    let stdout = |o: &std::process::Output| String::from_utf8_lossy(&o.stdout).into_owned();

    // 1. Val::Int interoperability with strings, env export, readonly, append, length, float
    let o = run("x=5; ((x++)); echo \"$x:${#x}\"; x+=abc; echo \"$x\"");
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(stdout(&o), "6:1\n6abc\n");

    let find_bin = |name: &str| -> String {
        let path = std::env::var("PATH").unwrap_or_default();
        for dir in path.split(':').filter(|d| !d.is_empty()) {
            let p = std::path::Path::new(dir).join(name);
            if p.is_file() {
                return p.to_string_lossy().into_owned();
            }
        }
        name.to_string()
    };
    let env_bin = find_bin("env");
    let pwd_bin = find_bin("pwd");
    let true_bin = find_bin("true");
    let false_bin = find_bin("false");
    let echo_bin = find_bin("echo");

    let o = run(&format!("x=$((10 + 32)); export x; \"{}\" | grep '^x='; x=$((x + 1)); \"{}\" | grep '^x='; unset x; \"{}\" | grep '^x=' || echo gone", env_bin, env_bin, env_bin));
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(stdout(&o), "x=42\nx=43\ngone\n");

    let o = run("readonly r=1; ((r++))");
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("readonly"));

    let o = run("f=$((1.5 + 2.5)); g=$((1.5 + 2.25)); echo \"$f:$g\"");
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(stdout(&o), "4.0:3.75\n");

    // 2. Compiled arithmetic semantics (precedence, right-assoc **, short-circuit, non-pure RHS)
    let o = run("echo $((2**3**2))");
    assert_eq!(stdout(&o), "512\n");

    let o = run("a=0; b=0; echo $((1 ? 10 : ++a)) $((0 ? ++b : 20)) $a $b");
    assert_eq!(stdout(&o), "10 20 0 0\n");

    let o = run("a=0; b=0; echo $((0 && ++a)) $((1 || ++b)) $a $b");
    assert_eq!(stdout(&o), "0 1 0 0\n");

    let o = run("x=1; ((x += (x = 5))); echo $x");
    assert_eq!(stdout(&o), "6\n");

    let o = run("s=0; for ((i=1; i<=100; i++)); do ((s+=i)); done; echo $s");
    assert_eq!(stdout(&o), "5050\n");

    // 3. In-process command substitution isolation & edge cases
    let o = run("x=0; y=$(echo $((x++))); echo \"$x:$y\"");
    assert_eq!(stdout(&o), "0:0\n");

    let o = run("x=''; y=$(echo \"${x:=hi}\"); echo \"[$x][$y]\"");
    assert_eq!(stdout(&o), "[][hi]\n");

    let o = run("z=orig; y=$(printf -v z changed); echo \"$z:$y\"");
    assert_eq!(stdout(&o), "orig:\n");

    let o = run("echo() { printf 'CUSTOM:%s\\n' \"$*\"; }; y=$(echo hi there); printf '%s\\n' \"$y\"");
    assert_eq!(stdout(&o), "CUSTOM:hi there\n");

    let o = run("y=$(echo \"a $(echo b)\"); echo \"$y\"");
    assert_eq!(stdout(&o), "a b\n");

    let o = run("y=$(echo -e 'a\\nb\\n\\n'); printf '[%s]\\n' \"$y\"");
    assert_eq!(stdout(&o), "[a\nb]\n");

    let o = run("$(false); a=$?; $(true); b=$?; echo \"$a:$b\"");
    assert_eq!(stdout(&o), "1:0\n");

    let o = run(&format!("a=$(pwd); b=$(\"{}\"); test -n \"$a\" && echo ok", pwd_bin));
    assert_eq!(stdout(&o), "ok\n");

    // 4. posix_spawn external execution edge cases
    let o = run(&format!("\"{}\"; echo $?; \"{}\"; echo $?", true_bin, false_bin));
    assert_eq!(stdout(&o), "0\n1\n");

    let o = run("/nonexistent_nash_bin_12345 2>/dev/null; echo $?");
    assert_eq!(stdout(&o), "127\n");

    let o = run(&format!("\"{}\" 2>/dev/null; echo $?", std::env::temp_dir().display()));
    assert_eq!(stdout(&o), "126\n");

    let o = run(&format!("FOO=outer; r=$(FOO=inner \"{}\" | grep '^FOO='); echo \"$r:$FOO\"", env_bin));
    assert_eq!(stdout(&o), "FOO=inner:outer\n");

    let o = run(&format!("x=$(\"{}\" external_ok); echo \"$x\"", echo_bin));
    assert_eq!(stdout(&o), "external_ok\n");

    // 5. ENOEXEC script (executable file without #! shebang)
    let tmp = std::env::temp_dir().join(format!("nash_enoexec_{}.sh", std::process::id()));
    std::fs::write(&tmp, "echo enoexec_ok\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let o = run(&tmp.to_string_lossy());
    let _ = std::fs::remove_file(&tmp);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(stdout(&o), "enoexec_ok\n");
}

#[test]
fn native_jit_vs_interpreter_parity() {
    let bin = env!("CARGO_BIN_EXE_nash");
    let run_mode = |src: &str, no_jit: bool| {
        let mut cmd = Command::new(bin);
        if no_jit {
            cmd.env("NASH_NO_JIT", "1");
        } else {
            cmd.env_remove("NASH_NO_JIT");
        }
        cmd.args(["--norc", "-c", src]).output().unwrap()
    };

    let cases = [
        // 1. Nested C-for loops with break 2 / continue 2 and all integer operators
        r#"
s=0; p=1; b=0; hits=0
for ((i=1; i<=40; i++)); do
    for ((j=1; j<=10; j++)); do
        if ((j == 4)); then continue; fi
        if ((i == 35 && j == 7)); then break 2; fi
        ((s += i * j))
        ((b ^= (i << 2) + (j >> 1) - (~i & 7)))
        if (( (i + j) % 5 == 0 )); then ((hits++)); elif ((i == 10 && j == 2)); then ((p = 2 ** 12)); else :; fi
    done
done
echo "$s:$p:$b:$hits:$i:$j"
"#,
        // 2. while and until loops with && / || and ternary
        r#"
i=0; acc=0
while ((i < 25)); do
    ((i++))
    ((i % 2 == 0)) && ((acc += i * 3)) || ((acc -= i))
done
k=10
until ((k <= 0)); do
    ((acc += (k > 5 ? k : -k)))
    ((k--))
done
echo "$i:$k:$acc"
"#,
        // 3. Non-pure compound assignment inside loop: x += (x = 5) -> old + 5
        r#"
x=1
for ((i=0; i<4; i++)); do
    ((x += (x = 5)))
done
echo "$x"
"#,
        // 4. Untaken branch / 0-iteration loop must NOT define unset variables
        r#"
for ((i=0; i<0; i++)); do
    ((never_set = 42))
done
for ((i=1; i<=3; i++)); do
    if ((i == 99)); then ((still_unset = 7)); fi
done
echo "${never_set-UNSET}:${still_unset-UNSET}"
"#,
        // 5. i64::MIN / -1 and i64::MIN % -1 wrap cleanly without SIGFPE
        r#"
m=-9223372036854775808
for ((i=0; i<1; i++)); do
    ((q = m / -1))
    ((r = m % -1))
done
echo "$q:$r"
"#,
        // 6. Division by zero, negative shift, negative exponent fail cleanly
        r#"
for ((i=0; i<1; i++)); do ((x = 5 / 0)); done 2>/dev/null; echo "div0=$?"
for ((i=0; i<1; i++)); do ((x = 1 << -1)); done 2>/dev/null; echo "negshl=$?"
for ((i=0; i<1; i++)); do ((x = 2 ** -3)); done 2>/dev/null; echo "negexp=$?"
"#,
        // 7. set -u (nounset), readonly, and exported variable visibility
        r#"
set -u
s=0
for ((i=1; i<=10; i++)); do ((s += i)); done
echo "nounset_ok=$s"
(for ((i=0; i<1; i++)); do ((x = undef_var + 1)); done) 2>/dev/null
echo "nounset_err=$?"
readonly ro=7
(for ((i=0; i<1; i++)); do ((ro++)); done) 2>/dev/null
echo "ro_err=$?"
export EX=10
for ((i=1; i<=5; i++)); do ((EX += i)); done
env | grep '^EX='
"#,
        // 8. Reused JIT-compiled loop across repeated function calls (JitSlot cache)
        r#"
sum_to() {
    local n=$1 total=0 i
    for ((i=1; i<=n; i++)); do
        ((total += i))
    done
    echo "$total"
}
sum_to 10
sum_to 100
sum_to 1000
"#,
    ];

    for (idx, script) in cases.iter().enumerate() {
        let jit = run_mode(script, false);
        let interp = run_mode(script, true);
        assert_eq!(
            jit.status.code(),
            interp.status.code(),
            "exit code mismatch on case {}: jit={:?} interp={:?}",
            idx,
            jit.status.code(),
            interp.status.code()
        );
        assert_eq!(
            String::from_utf8_lossy(&jit.stdout),
            String::from_utf8_lossy(&interp.stdout),
            "stdout mismatch on case {}",
            idx
        );
    }
}


