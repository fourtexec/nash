# AGENTS.md — nash & nashed

Guidance for AI coding agents working in the `nash` repository.

## Project Overview

`nash` is a modern POSIX `sh`-compatible shell written in Rust, combining `sh`, `bash`, and `zsh` semantics with native extensions (`fn` named/default/rest parameters, `try`/`catch`, `defer`, `set -o strict`, `z`/`zi` frecency jumping, `.nap` plugin loading, syntax-highlighted line editing, and an integer arithmetic JIT).

This repository is a Cargo workspace with two crates:
- **`nash`** (`Cargo.toml`, `src/`): the shell binary, runtime, line editor, JIT, and `.nap` plugin loader.
- **`nashed`** (`nashed/Cargo.toml`, `nashed/src/`): the package, release, and `.nap` plugin manager for `nash`.

## Build, Lint & Test Commands

```bash
# Build both crates (debug / release)
cargo build --workspace
cargo build --release --workspace

# Run all unit and integration tests
cargo test --workspace

# Run specific integration test suites
cargo test --test scripts
cargo test --test plugins
cargo test -p nashed

# Static checks (run before finishing changes)
cargo clippy --workspace --all-targets
cargo fmt --check
```

### Build Notes
- `build.rs` decodes `assets/nash-logo-text.jpg` using pure `std` (zero external build dependencies) into `$OUT_DIR/logo_asset.rs`.
- CI (`.github/workflows/release.yml`) sets `NASH_RELEASE` at compile time so `nash --version` / `nashed --version` report the release tag (`v1.0.1`, `dev49`, etc.) instead of `CARGO_PKG_VERSION`.
- Supported release targets in CI: `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, `x86_64-apple-darwin`, `aarch64-apple-darwin`, and `aarch64-linux-android`.

## Repository Layout

### `nash` (`src/`)
- `main.rs`: CLI flag parsing (`-c`, `-i`, `-l`, `-s`, `--norc`, `--no-plugins`, `--logo`), `finish()` lifecycle (defers, `EXIT` trap, `last_dir`, job `SIGHUP`/`SIGCONT`, `async_rt.quiesce()`), interactive `!!`/`!$` expansion.
- `parser.rs`, `ast.rs`: UTF-8 byte-indexed recursive-descent parser and AST (`MAX_PARSE_DEPTH = 96`, `MAX_ALIAS_EXPANSIONS = 256`). Commands are parsed incrementally so aliases take effect on the following command.
- `expand.rs`, `glob.rs`, `arith.rs`, `cond.rs`: word/parameter/brace expansion, linear-time `*`/`?` globbing + DP extglob + `**`, arithmetic parser/evaluator, `test`/`[[ ]]` conditionals and POSIX regex.
- `jit.rs`: zero-dependency x86-64 `mmap` JIT compiler (`PROT_READ | PROT_EXEC`, W^X) plus a flat-register bytecode VM fallback for non-x86_64 targets (`aarch64`, etc.). Uses `JitSlot` (`Rc<OnceCell<_>>`) on AST nodes and polls `AtomicBool` signals every `65_536` iterations.
- `exec.rs`, `shell.rs`: `Shell` state (`FxHashMap`), pipelines (last stage runs in-shell when builtin/function/compound), redirections, job control, `try`/`catch`, `defer`, `fn`.
- `builtins.rs`: shell builtins (`BUILTINS`).
- `editor.rs`, `highlight.rs`, `history.rs`, `prompt.rs`, `colors.rs`, `logo.rs`: raw-mode multi-line editor, menu completion, syntax highlighting, context-aware history (`0o600`), compiled `PS1`/`RPROMPT`, default `LS_COLORS`.
- `async_rt.rs`: non-blocking wakeup-pipe worker runtime for async `$PATH` indexing, git branch lookup, and history persistence.
- `plugin.rs`, `zip.rs`: zero-dependency ZIP/Deflate reader and runtime `.nap` loader (`$NASH_PLUGINS_DIR`, skips `*.nap.disabled`).
- `sys.rs`: OS/syscall wrappers preferring `rustix` on Linux and falling back to `libc` on macOS/other Unix targets.

### `nashed` (`nashed/src/`)
- `main.rs`, `manager.rs`, `release.rs`, `packages.rs`, `plugin.rs`, `sys.rs`, `zip.rs`: CLI for installing/updating/uninstalling `nash`, updating `nashed` itself, and managing `.nap` plugins.

### Tests & Examples
- `tests/scripts.rs` + `tests/scripts/*.sh` / `*.out`: golden script tests and security/optimization regression tests.
- `tests/plugins.rs`: end-to-end `.nap` plugin loading and security tests.
- `nashed/tests/cli.rs`, `nashed/tests/plugins.rs`: `nashed` CLI, release verification, and plugin packaging tests.
- `examples/nashrc`, `examples/plugins/bookmarks/`: reference config and `.nap` plugin.

## Engineering & Security Conventions

1. **Zero-bloat dependencies**: `nash` depends only on `libc` and `rustix`; `nashed` depends only on `libc`; `build.rs` uses pure `std`. Do not add external crates (e.g., `tokio`, `serde`, `clap`, `reqwest`, `zip`) unless explicitly requested.
2. **Scoped `unsafe` & bounds checks**: Keep `unsafe` confined to `sys.rs`, `jit.rs`, `async_rt.rs`, `cond.rs`, and `exec.rs`. Always guard `fd >= 0`, `pgid > 0` before `kill(-pgid, ...)`, null pointers from `getpwnam`/`getpwuid`, regex capture offsets, and W^X transitions in `jit.rs`.
3. **POSIX fork safety**: Never leave background worker threads active across `fork()`. Call `async_rt.quiesce()` before forking or exiting.
4. **No shell injection or fail-open verification**:
   - Never pass interpolated paths or URLs to `sh -c`; spawn external binaries directly with `--` option termination where supported.
   - `nashed` must enforce `https://` URLs (`validate_https_url`), reject control characters/newlines in paths/URLs, and always verify `SHA256SUMS` (never fail open).
   - Validate `.nap` ZIP entries against path traversal (`..`, absolute paths, symlinks).
   - Use exclusive `0o600` temp files (`O_CREAT | O_EXCL` with `/dev/urandom` suffixes) and atomic renames for history/state files, and race-free `noclobber` (`set -C`).
5. **DoS & arithmetic edge-case guards**: Preserve recursion/expansion/allocation caps (`MAX_PARSE_DEPTH`, `MAX_ALIAS_EXPANSIONS`, brace Cartesian caps, `printf` width/precision clamps, linear-time globbing) and `i64::MIN` overflow handling.
6. **Cross-platform compatibility**: Keep Linux (`x86_64`/`aarch64`), macOS, and Android/Termux (`aarch64-linux-android`) builds working. Any change to `src/jit.rs` must keep the non-x86_64 bytecode VM fallback working; any change to `src/sys.rs` must keep non-Linux `libc` fallbacks compiling.
7. **Keep docs & tests in sync**:
   - When adding shell syntax or builtins, add `.sh`/`.out` cases in `tests/scripts/` (or tests in `tests/scripts.rs`).
   - Update `README.md` or `nashed/README.md` when changing CLI flags, environment variables, builtins, or `.nap` behavior.
