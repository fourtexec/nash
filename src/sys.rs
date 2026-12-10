//! Thin wrappers around OS syscalls, using [`rustix`] where possible so the
//! vast majority of the code is `unsafe`-free.  Non-Linux targets (macOS)
//! fall back to `libc`.

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use rustix::fd::{BorrowedFd, IntoRawFd};
use rustix::fs::Access;



// Constants and signal constants re-exported at sys module level (libc is
// cross-platform, so no cfg gate needed).
#[allow(unused_imports)]
pub use libc::{
    EINTR, EAGAIN, EWOULDBLOCK, EISDIR, ENOSPC, EDQUOT, EIO, ENODEV,
    R_OK, W_OK, X_OK, F_OK,
    POLLIN, POLLOUT, POLLERR, POLLHUP, POLLNVAL,
    RLIMIT_AS, RLIMIT_CORE, RLIMIT_DATA, RLIMIT_FSIZE, RLIMIT_MEMLOCK,
    RLIMIT_NOFILE, RLIMIT_NPROC, RLIMIT_RSS, RLIMIT_STACK, RLIMIT_CPU,
    RLIM_INFINITY,
    WUNTRACED, WNOHANG,
    STDIN_FILENO, STDOUT_FILENO, STDERR_FILENO,
    BRKINT, ICRNL, INPCK, ISTRIP, IXON, CS8,
    sigaction, sigemptyset, sigaddset, sigdelset, sigismember,
    SIG_DFL, SIG_IGN, SIG_ERR,
    SIGHUP, SIGINT, SIGQUIT, SIGILL, SIGTRAP, SIGABRT, SIGBUS, SIGFPE,
    SIGKILL, SIGUSR1, SIGSEGV, SIGUSR2, SIGPIPE, SIGALRM, SIGTERM, SIGCHLD,
    SIGCONT, SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU, SIGURG, SIGXCPU, SIGXFSZ,
    SIGVTALRM, SIGPROF, SIGWINCH, SIGIO, SIGSYS,
    ECHO, ICANON, ISIG, IEXTEN, VMIN, VTIME,
    TCSANOW, TCSADRAIN, TCSAFLUSH,
    rlimit, rlim_t,
    WCONTINUED, ENOENT, ENOEXEC,
    F_GETFD,
    getpwnam, getpwuid, gethostname,
    rusage, RUSAGE_SELF, RUSAGE_CHILDREN,
    c_char, c_int, c_uint, c_void,
};



/// Errno value.
pub fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

pub fn strerror(e: i32) -> String {
    let s = std::io::Error::from_raw_os_error(e).to_string();
    match s.find(" (os error") {
        Some(i) => s[..i].to_string(),
        None => s,
    }
}

pub fn last_error() -> String {
    strerror(errno())
}

/// Write `b` to `fd`, retrying on `EINTR`.
pub fn write_fd(fd: i32, mut b: &[u8]) -> bool {
    if fd < 0 {
        return false;
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    let result = (|| -> std::io::Result<()> {
        while !b.is_empty() {
            match file.write(b) {
                Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
                Ok(n) => b = &b[n..],
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    })();
    // Prevent the File from closing the fd on drop (caller owns the fd).
    std::mem::forget(file);
    result.is_ok()
}

#[macro_export]
macro_rules! out {
    ($($a:tt)*) => { $crate::sys::write_fd(1, format!($($a)*).as_bytes()) };
}

#[macro_export]
macro_rules! err {
    ($($a:tt)*) => {{ $crate::sys::write_fd(2, format!($($a)*).as_bytes()); }};
}

/// Print an error message prefixed with the shell name.
#[macro_export]
macro_rules! sherr {
    ($($a:tt)*) => {{ $crate::sys::write_fd(2, format!("nash: {}\n", format!($($a)*)).as_bytes()); }};
}

/// Create a pipe. Returns `(read_fd, write_fd)`.
pub fn pipe() -> Option<(i32, i32)> {
    match rustix::pipe::pipe() {
        Ok((r, w)) => Some((r.into_raw_fd(), w.into_raw_fd())),
        Err(_) => None,
    }
}

/// Close `fd`.
pub fn close(fd: i32) {
    if fd < 0 {
        return;
    }
    let _file = unsafe { File::from_raw_fd(fd) };
    // File::drop closes the fd — that's what we want.
}

/// Duplicate `fd` to `b`.
pub fn dup2(a: i32, b: i32) -> i32 {
    if a < 0 || b < 0 {
        return -1;
    }
    unsafe { libc::dup2(a, b) }
}

/// Duplicate `fd` to a descriptor >= `min_fd` with close-on-exec set.
pub fn save_fd(fd: i32) -> i32 {
    if fd < 0 {
        return -1;
    }
    unsafe {
        libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 10)
    }
}

/// Open `path` with `flags` and `mode`. Returns the fd or `-1` (and sets `errno`).
pub fn open(path: &str, flags: i32, mode: u32) -> i32 {
    let c = match CString::new(path) {
        Ok(c) => c,
        Err(_) => return -1,
    };
    unsafe { libc::open(c.as_ptr(), flags, mode as libc::c_uint) }
}

/// Return `true` if `fd` refers to a terminal.
pub fn isatty(fd: i32) -> bool {
    if fd < 0 {
        return false;
    }
    unsafe {
        rustix::termios::isatty(BorrowedFd::borrow_raw(fd))
    }
}

/// Read all bytes from `fd` until EOF or error.
pub fn read_all(fd: i32) -> Vec<u8> {
    if fd < 0 {
        return Vec::new();
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    std::mem::forget(file);
    out
}

/// Read one byte from `fd`. `None` on EOF; `Err(errno)` on error (EINTR reported as Err).
pub fn read_byte(fd: i32) -> Result<Option<u8>, i32> {
    if fd < 0 {
        return Err(libc::EBADF);
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    let mut b = [0u8; 1];
    match file.read(&mut b) {
        Ok(0) => {
            std::mem::forget(file);
            Ok(None)
        }
        Ok(_) => {
            std::mem::forget(file);
            Ok(Some(b[0]))
        }
        Err(e) => {
            std::mem::forget(file);
            let errno = e.raw_os_error().unwrap_or(0);
            Err(errno)
        }
    }
}

/// Decode a `waitpid` status.
pub enum WaitStatus {
    Exited(i32),
    Signaled(i32),
    Stopped,
    Continued,
}

pub fn decode_status(st: i32) -> WaitStatus {
    if libc::WIFEXITED(st) {
        WaitStatus::Exited(libc::WEXITSTATUS(st))
    } else if libc::WIFSIGNALED(st) {
        WaitStatus::Signaled(libc::WTERMSIG(st))
    } else if libc::WIFSTOPPED(st) {
        WaitStatus::Stopped
    } else {
        WaitStatus::Continued
    }
}

/// Terminal size in `(columns, rows)`.
pub fn term_size() -> (usize, usize) {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        for fd in [2, 1, 0] {
            if libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 {
                return (ws.ws_col as usize, ws.ws_row.max(1) as usize);
            }
        }
    }
    let cols = std::env::var("COLUMNS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(80);
    let rows = std::env::var("LINES")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(24);
    (cols, rows)
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Generate a non-zero 64-bit random value from `/dev/urandom`, falling back
/// to high-resolution time and process ID if `/dev/urandom` is unavailable.
pub fn random_u64() -> u64 {
    let mut buf = [0u8; 8];
    if let Ok(mut f) = File::open("/dev/urandom") {
        if f.read_exact(&mut buf).is_ok() {
            let v = u64::from_ne_bytes(buf);
            if v != 0 {
                return v;
            }
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    let pid = getpid() as u64;
    let stack = (&buf as *const u8) as usize as u64;
    let v = nanos.wrapping_mul(0x9E3779B97F4A7C15) ^ pid.rotate_left(17) ^ stack.rotate_left(31);
    if v == 0 { 0x517CC1B727220A95 } else { v }
}

/// Exclusively create a new temporary file with an unpredictable name and
/// explicit permissions (`O_CREAT | O_EXCL`), preventing symlink attacks.
pub fn create_temp_file(dir: &str, prefix: &str, mode: u32) -> std::io::Result<(String, File)> {
    let is_root = !dir.is_empty() && dir.bytes().all(|b| b == b'/');
    let dir = if is_root {
        "/"
    } else {
        let trimmed = dir.trim_end_matches('/');
        if trimmed.is_empty() { "." } else { trimmed }
    };
    let pid = getpid();
    for _ in 0..64 {
        let rand = random_u64();
        let path = if dir == "/" {
            format!("/{}{}-{:016x}", prefix, pid, rand)
        } else {
            format!("{}/{}{}-{:016x}", dir, prefix, pid, rand)
        };
        match OpenOptions::new().write(true).create_new(true).mode(mode).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "failed to create unique temporary file"))
}

/// Atomically write `data` to `path` via an exclusive `0o600` temporary file
/// in the same directory.
pub fn write_atomic_private(path: &str, data: &[u8]) -> std::io::Result<()> {
    let p = Path::new(path);
    let dir = p.parent().and_then(|d| d.to_str()).filter(|s| !s.is_empty()).unwrap_or(".");
    let base = p.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let prefix = format!(".{}.tmp-", base);
    let (tmp_path, mut file) = create_temp_file(dir, &prefix, 0o600)?;
    let res = file.write_all(data).and_then(|_| file.flush());
    drop(file);
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

pub fn strftime(fmt: &str, t: i64) -> String {
    if fmt.is_empty() {
        return String::new();
    }
    unsafe {
        #[allow(deprecated)]
        let tt = t as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&tt, &mut tm).is_null() {
            return String::new();
        }
        let cfmt = match CString::new(fmt) {
            Ok(c) => c,
            Err(_) => return String::new(),
        };
        let mut cap = (fmt.len() * 2).max(256);
        while cap <= 65536 {
            let mut buf = vec![0u8; cap];
            let n = libc::strftime(
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                cfmt.as_ptr(),
                &tm,
            );
            if n > 0 {
                return String::from_utf8_lossy(&buf[..n]).into_owned();
            }
            cap *= 2;
        }
        String::new()
    }
}

pub fn home_of(user: &str) -> Option<String> {
    let c = match CString::new(user) {
        Ok(c) => c,
        Err(_) => return None,
    };
    unsafe {
        let pw = libc::getpwnam(c.as_ptr());
        if pw.is_null() || (*pw).pw_dir.is_null() {
            return None;
        }
        Some(std::ffi::CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned())
    }
}

pub fn current_user() -> (String, Option<String>) {
    unsafe {
        let pw = libc::getpwuid(libc::geteuid());
        if pw.is_null() {
            return (
                std::env::var("USER").unwrap_or_else(|_| "user".into()),
                None,
            );
        }
        let name = if (*pw).pw_name.is_null() {
            std::env::var("USER").unwrap_or_else(|_| "user".into())
        } else {
            std::ffi::CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned()
        };
        let dir = if (*pw).pw_dir.is_null() {
            None
        } else {
            Some(std::ffi::CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned())
        };
        (name, dir)
    }
}

pub fn hostname() -> String {
    let mut buf = vec![0u8; 256];
    unsafe {
        if libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) != 0 {
            return "localhost".into();
        }
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

pub fn is_executable(path: &str) -> bool {
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() => {}
        _ => return false,
    }
    rustix::fs::access(path, Access::EXEC_OK).is_ok()
}

pub fn access(path: &str, mode: i32) -> bool {
    let mut am = Access::empty();
    if mode & libc::R_OK != 0 {
        am |= Access::READ_OK;
    }
    if mode & libc::W_OK != 0 {
        am |= Access::WRITE_OK;
    }
    if mode & libc::X_OK != 0 {
        am |= Access::EXEC_OK;
    }
    // F_OK: just check if the file exists
    if mode & libc::F_OK != 0 {
        if std::fs::metadata(path).is_err() {
            return false;
        }
    }
    rustix::fs::access(path, am).is_ok()
}

pub fn is_dir(path: &str) -> bool {
    std::fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
}

// ---------- signals ----------

pub const SIGNALS: &[(&str, i32)] = &[
    ("HUP", libc::SIGHUP as i32),
    ("INT", libc::SIGINT as i32),
    ("QUIT", libc::SIGQUIT as i32),
    ("ILL", libc::SIGILL as i32),
    ("TRAP", libc::SIGTRAP as i32),
    ("ABRT", libc::SIGABRT as i32),
    ("BUS", libc::SIGBUS as i32),
    ("FPE", libc::SIGFPE as i32),
    ("KILL", libc::SIGKILL as i32),
    ("USR1", libc::SIGUSR1 as i32),
    ("SEGV", libc::SIGSEGV as i32),
    ("USR2", libc::SIGUSR2 as i32),
    ("PIPE", libc::SIGPIPE as i32),
    ("ALRM", libc::SIGALRM as i32),
    ("TERM", libc::SIGTERM as i32),
    ("CHLD", libc::SIGCHLD as i32),
    ("CONT", libc::SIGCONT as i32),
    ("STOP", libc::SIGSTOP as i32),
    ("TSTP", libc::SIGTSTP as i32),
    ("TTIN", libc::SIGTTIN as i32),
    ("TTOU", libc::SIGTTOU as i32),
    ("URG", libc::SIGURG as i32),
    ("XCPU", libc::SIGXCPU as i32),
    ("XFSZ", libc::SIGXFSZ as i32),
    ("VTALRM", libc::SIGVTALRM as i32),
    ("PROF", libc::SIGPROF as i32),
    ("WINCH", libc::SIGWINCH as i32),
    ("IO", libc::SIGIO as i32),
    ("SYS", libc::SIGSYS as i32),
];

pub fn sig_name(n: i32) -> String {
    for (name, num) in SIGNALS {
        if *num == n {
            return name.to_string();
        }
    }
    n.to_string()
}

pub fn sig_number(s: &str) -> Option<i32> {
    if let Ok(n) = s.parse::<i32>() {
        return if (0..65).contains(&n) { Some(n) } else { None };
    }
    let up = s.to_ascii_uppercase();
    let up = up.strip_prefix("SIG").unwrap_or(&up);
    if up == "EXIT" {
        return Some(0);
    }
    SIGNALS.iter().find(|(n, _)| *n == up).map(|(_, n)| *n)
}

pub fn sig_description(sig: i32) -> &'static str {
    match sig {
        libc::SIGHUP => "Hangup",
        libc::SIGQUIT => "Quit",
        libc::SIGILL => "Illegal instruction",
        libc::SIGABRT => "Aborted",
        libc::SIGBUS => "Bus error",
        libc::SIGFPE => "Floating point exception",
        libc::SIGKILL => "Killed",
        libc::SIGSEGV => "Segmentation fault",
        libc::SIGTERM => "Terminated",
        libc::SIGALRM => "Alarm clock",
        libc::SIGUSR1 => "User defined signal 1",
        libc::SIGUSR2 => "User defined signal 2",
        _ => "",
    }
}

#[allow(clippy::declare_interior_mutable_const)]
const FALSE: AtomicBool = AtomicBool::new(false);
pub static PENDING: [AtomicBool; 65] = [FALSE; 65];
pub static ANY_PENDING: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(sig: libc::c_int) {
    if (0..65).contains(&sig) {
        PENDING[sig as usize].store(true, Ordering::SeqCst);
        ANY_PENDING.store(true, Ordering::SeqCst);
    }
}

/// Install the flag-setting handler for `sig` (without `SA_RESTART` so blocking
/// reads are interrupted).
pub fn catch_signal(sig: i32) {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        libc::sigaction(sig, &sa, std::ptr::null_mut());
    }
}

pub fn ignore_signal(sig: i32) {
    unsafe {
        libc::signal(sig, libc::SIG_IGN);
    }
}

pub fn default_signal(sig: i32) {
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
    }
}

pub fn take_pending(sig: i32) -> bool {
    if !(0..65).contains(&sig) {
        return false;
    }
    PENDING[sig as usize].swap(false, Ordering::SeqCst)
}

/// Race-free `noclobber` (`set -C`) open: creates exclusively with `O_EXCL` if
/// absent; if it exists, opens without `O_TRUNC` and checks `fstat` to reject
/// regular files without truncating them.
pub fn open_noclobber(path: &str) -> Result<i32, String> {
    let fd = open(path, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o666);
    if fd >= 0 {
        return Ok(fd);
    }
    let e = errno();
    if e != libc::EEXIST {
        return Err(strerror(e));
    }
    let fd = open(path, libc::O_WRONLY, 0);
    if fd < 0 {
        let e2 = errno();
        if std::fs::metadata(path).map(|m| m.is_file()).unwrap_or(false) {
            return Err("cannot overwrite existing file".to_string());
        }
        return Err(strerror(e2));
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::fstat(fd, &mut st) };
    if r == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFREG {
        close(fd);
        return Err("cannot overwrite existing file".to_string());
    }
    Ok(fd)
}

/// Set the file mode creation mask.
pub fn umask(mask: libc::mode_t) -> libc::mode_t {
    unsafe { libc::umask(mask) }
}

/// Send a signal to a process or process group.
pub fn kill(pid: i32, sig: i32) -> i32 {
    unsafe { libc::kill(pid, sig) }
}

/// Set the foreground process group of the terminal.
pub fn tcsetpgrp(fd: i32, pgid: i32) -> i32 {
    unsafe { libc::tcsetpgrp(fd, pgid) }
}

/// Wait for a child process and return its exit status, or None on error/WNOHANG.
pub fn waitpid_status(pid: i32, opts: i32) -> Option<i32> {
    let mut st: libc::c_int = 0;
    let r = unsafe { libc::waitpid(pid, &mut st, opts) };
    if r <= 0 { None } else { Some(st) }
}

/// Wait for any child process and return (pid, status), or None on error/no child.
pub fn waitpid_any(opts: i32) -> Option<(i32, i32)> {
    let mut st: libc::c_int = 0;
    let r = unsafe { libc::waitpid(-1, &mut st, opts) };
    if r <= 0 { None } else { Some((r, st)) }
}

/// Return the process ID of the calling process.
pub fn getpid() -> i32 {
    unsafe { libc::getpid() }
}

/// Return the effective user ID.
pub fn geteuid() -> libc::uid_t {
    unsafe { libc::geteuid() }
}

/// Return the effective group ID.
pub fn getegid() -> libc::gid_t {
    unsafe { libc::getegid() }
}

/// Return the real user ID.
pub fn getppid() -> libc::pid_t {
    unsafe { libc::getppid() }
}

/// Create a new process.
pub fn fork() -> i32 {
    unsafe { libc::fork() }
}

/// Set the process group ID of a process.
pub fn setpgid(pid: i32, pgid: i32) -> i32 {
    unsafe { libc::setpgid(pid, pgid) }
}

/// Get resource limits.
pub fn getrlimit(resource: libc::c_int) -> Option<libc::rlimit> {
    let mut rl: libc::rlimit = unsafe { std::mem::zeroed() };
    match unsafe { libc::getrlimit(resource as _, &mut rl) } {
        0 => Some(rl),
        _ => None,
    }
}

/// Set resource limits.
pub fn setrlimit(resource: libc::c_int, rl: &libc::rlimit) -> i32 {
    unsafe { libc::setrlimit(resource as _, rl) }
}

/// Get terminal attributes.
pub fn tcgetattr(fd: i32) -> Option<libc::termios> {
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    match unsafe { libc::tcgetattr(fd, &mut t) } {
        0 => Some(t),
        _ => None,
    }
}

/// Set terminal attributes.
pub fn tcsetattr(fd: i32, actions: i32, t: &libc::termios) -> i32 {
    unsafe { libc::tcsetattr(fd, actions, t) }
}

/// Terminate the process immediately.
pub fn _exit(status: i32) -> ! {
    unsafe { libc::_exit(status) }
}

/// Poll file descriptors (wrapper around libc::poll).
pub fn poll(fds: &mut [libc::pollfd], timeout: i32) -> i32 {
    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) }
}

/// Fcntl operation F_GETFD.
pub fn fcntl_getfd(fd: i32) -> i32 {
    unsafe { libc::fcntl(fd, libc::F_GETFD) }
}

/// Spawn a child process directly via `posix_spawn` (uses vfork/clone on Linux,
/// avoiding full page-table copy and COW faults of `fork` + `execve`).
///
/// Direct `clone(CLONE_VM | CLONE_VFORK | SIGCHLD)` + `execve` fast path on
/// Linux and Android. Uses a separate 16-byte-aligned stack buffer (avoiding
/// both `vfork` stack-sharing hazards and glibc `posix_spawn`'s `mmap`/`munmap`
/// + 3x `rt_sigprocmask` syscalls, and working on Android API 21 where Bionic
/// lacks `posix_spawn`).
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "x86",
        target_arch = "arm",
        target_arch = "riscv64",
    )
))]
mod fast_spawn {
    use std::sync::atomic::{AtomicI32, Ordering};

    #[inline(always)]
    unsafe fn errno_val() -> i32 {
        #[cfg(target_os = "android")]
        {
            *libc::__errno()
        }
        #[cfg(target_os = "linux")]
        {
            *libc::__errno_location()
        }
    }

    #[repr(C, align(16))]
    struct CloneStack([u8; 16384]);

    struct CloneExecArgs {
        path: *const libc::c_char,
        argv: *const *const libc::c_char,
        envp: *const *const libc::c_char,
        reset_sigs_ptr: *const i32,
        reset_sigs_len: usize,
        pipe_r: i32,
        pipe_w: i32,
        old_sigmask: libc::sigset_t,
        exec_errno: AtomicI32,
    }

    extern "C" fn clone_exec_child(arg: *mut libc::c_void) -> libc::c_int {
        unsafe {
            let a = &*(arg as *const CloneExecArgs);
            if a.pipe_r >= 0 {
                libc::close(a.pipe_r);
            }
            if a.pipe_w >= 0 && a.pipe_w != 1 {
                if libc::dup2(a.pipe_w, 1) < 0 {
                    a.exec_errno.store(errno_val(), Ordering::Release);
                    libc::_exit(127);
                }
                libc::close(a.pipe_w);
            }
            if a.reset_sigs_len > 0 {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = libc::SIG_DFL;
                libc::sigemptyset(&mut sa.sa_mask);
                for i in 0..a.reset_sigs_len {
                    let s = *a.reset_sigs_ptr.add(i);
                    libc::sigaction(s, &sa, std::ptr::null_mut());
                }
            }
            libc::pthread_sigmask(libc::SIG_SETMASK, &a.old_sigmask, std::ptr::null_mut());
            libc::execve(a.path, a.argv, a.envp);
            let e = errno_val();
            a.exec_errno.store(e, Ordering::Release);
            libc::_exit(127);
        }
    }

    #[inline(never)]
    pub unsafe fn clone_vfork_exec(
        path: *const libc::c_char,
        argv: *const *const libc::c_char,
        envp: *const *const libc::c_char,
        reset_sigs: &[i32],
        stdout_pipe: Option<(i32, i32)>,
    ) -> Result<i32, i32> {
        let mut stack = std::mem::MaybeUninit::<CloneStack>::uninit();
        let stack_top = (stack.as_mut_ptr() as *mut u8)
            .add(std::mem::size_of::<CloneStack>()) as *mut libc::c_void;
        let (pipe_r, pipe_w) = stdout_pipe.unwrap_or((-1, -1));
        let mut all_sigs: libc::sigset_t = std::mem::zeroed();
        let mut old_sigmask: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut all_sigs);
        let masked = libc::pthread_sigmask(libc::SIG_BLOCK, &all_sigs, &mut old_sigmask) == 0;
        let mut args = CloneExecArgs {
            path,
            argv,
            envp,
            reset_sigs_ptr: reset_sigs.as_ptr(),
            reset_sigs_len: reset_sigs.len(),
            pipe_r,
            pipe_w,
            old_sigmask,
            exec_errno: AtomicI32::new(0),
        };
        let pid = libc::clone(
            clone_exec_child,
            stack_top,
            libc::CLONE_VM | libc::CLONE_VFORK | libc::SIGCHLD,
            &mut args as *mut CloneExecArgs as *mut libc::c_void,
        );
        let clone_err = if pid < 0 { errno_val() } else { 0 };
        if masked {
            libc::pthread_sigmask(libc::SIG_SETMASK, &old_sigmask, std::ptr::null_mut());
        }
        if pid < 0 {
            return Err(clone_err);
        }
        let e = args.exec_errno.load(Ordering::Acquire);
        if e != 0 {
            let mut st: libc::c_int = 0;
            while libc::waitpid(pid, &mut st, 0) < 0 {
                if errno_val() != libc::EINTR {
                    break;
                }
            }
            return Err(e);
        }
        Ok(pid)
    }
}

/// If `stdout_pipe` is `Some((r, w))`, closes `r`, dups `w` onto fd 1, and closes `w`
/// in the child. If `reset_sigs` is non-empty, resets those signals to `SIG_DFL`.
/// Returns `Ok(pid)` on success or `Err(errno)` on failure.
pub fn posix_spawn(
    path: &CString,
    argv: &[*const libc::c_char],
    envp: &[*const libc::c_char],
    reset_sigs: &[i32],
    stdout_pipe: Option<(i32, i32)>,
) -> Result<i32, i32> {
    #[cfg(all(
        target_os = "android",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "x86",
            target_arch = "arm",
            target_arch = "riscv64",
        )
    ))]
    {
        return unsafe {
            fast_spawn::clone_vfork_exec(
                path.as_ptr(),
                argv.as_ptr(),
                envp.as_ptr(),
                reset_sigs,
                stdout_pipe,
            )
        };
    }

    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "x86",
            target_arch = "arm",
            target_arch = "riscv64",
        )
    ))]
    if stdout_pipe.is_none() && reset_sigs.is_empty() {
        return unsafe {
            fast_spawn::clone_vfork_exec(
                path.as_ptr(),
                argv.as_ptr(),
                envp.as_ptr(),
                &[],
                None,
            )
        };
    }

    #[cfg(not(target_os = "android"))]
    {
        let mut pid: libc::pid_t = 0;

        let mut actions: std::mem::MaybeUninit<libc::posix_spawn_file_actions_t> =
            std::mem::MaybeUninit::uninit();
        let actions_ptr = if let Some((r, w)) = stdout_pipe {
            unsafe {
                let rc = libc::posix_spawn_file_actions_init(actions.as_mut_ptr());
                if rc != 0 {
                    return Err(rc);
                }
                let ap = actions.as_mut_ptr();
                let mut rc = libc::posix_spawn_file_actions_addclose(ap, r);
                if rc == 0 && w != 1 {
                    rc = libc::posix_spawn_file_actions_adddup2(ap, w, 1);
                    if rc == 0 {
                        rc = libc::posix_spawn_file_actions_addclose(ap, w);
                    }
                }
                if rc != 0 {
                    libc::posix_spawn_file_actions_destroy(ap);
                    return Err(rc);
                }
                ap as *const libc::posix_spawn_file_actions_t
            }
        } else {
            std::ptr::null()
        };

        let mut attr: std::mem::MaybeUninit<libc::posix_spawnattr_t> =
            std::mem::MaybeUninit::uninit();
        let attr_ptr = if !reset_sigs.is_empty() {
            unsafe {
                let rc = libc::posix_spawnattr_init(attr.as_mut_ptr());
                if rc != 0 {
                    if !actions_ptr.is_null() {
                        libc::posix_spawn_file_actions_destroy(actions.as_mut_ptr());
                    }
                    return Err(rc);
                }
                let ap = attr.as_mut_ptr();
                let mut sigset: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut sigset);
                for &s in reset_sigs {
                    libc::sigaddset(&mut sigset, s);
                }
                let mut rc = libc::posix_spawnattr_setflags(ap, libc::POSIX_SPAWN_SETSIGDEF as libc::c_short);
                if rc == 0 {
                    rc = libc::posix_spawnattr_setsigdefault(ap, &sigset);
                }
                if rc != 0 {
                    libc::posix_spawnattr_destroy(ap);
                    if !actions_ptr.is_null() {
                        libc::posix_spawn_file_actions_destroy(actions.as_mut_ptr());
                    }
                    return Err(rc);
                }
                ap as *const libc::posix_spawnattr_t
            }
        } else {
            std::ptr::null()
        };

        let rc = unsafe {
            libc::posix_spawn(
                &mut pid,
                path.as_ptr(),
                actions_ptr,
                attr_ptr,
                argv.as_ptr() as *const *mut libc::c_char,
                envp.as_ptr() as *const *mut libc::c_char,
            )
        };

        unsafe {
            if !attr_ptr.is_null() {
                libc::posix_spawnattr_destroy(attr.as_mut_ptr());
            }
            if !actions_ptr.is_null() {
                libc::posix_spawn_file_actions_destroy(actions.as_mut_ptr());
            }
        }

        if rc == 0 {
            Ok(pid)
        } else {
            Err(rc)
        }
    }

    #[cfg(all(
        target_os = "android",
        not(any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "x86",
            target_arch = "arm",
            target_arch = "riscv64",
        ))
    ))]
    {
        // Generic fork fallback for uncommon Android architectures.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(errno());
        }
        if pid == 0 {
            unsafe {
                if let Some((r, w)) = stdout_pipe {
                    libc::close(r);
                    if w != 1 {
                        libc::dup2(w, 1);
                        libc::close(w);
                    }
                }
                if !reset_sigs.is_empty() {
                    let mut sa: libc::sigaction = std::mem::zeroed();
                    sa.sa_sigaction = libc::SIG_DFL;
                    libc::sigemptyset(&mut sa.sa_mask);
                    for &s in reset_sigs {
                        libc::sigaction(s, &sa, std::ptr::null_mut());
                    }
                }
                libc::execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());
                libc::_exit(127);
            }
        }
        Ok(pid)
    }
}

