//! Zero-dependency evented asynchronous worker runtime for `nash`.
//!
//! Uses a non-blocking OS wakeup pipe (`O_NONBLOCK | O_CLOEXEC`) so background
//! tasks (async `$PATH` indexing, async Git prompt resolution, and async
//! history persistence) can wake `poll()` inside the interactive line editor
//! with zero busy-waiting, while `quiesce()` guarantees strict POSIX fork-safety
//! by joining any in-flight threads before `fork()` or process exit.

use std::io::Write;
use std::os::fd::RawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

/// Completed asynchronous Git repository + branch resolution.
#[derive(Clone, Debug)]
pub struct AsyncGitResult {
    pub cwd: String,
    pub git_dir_env: Option<String>,
    pub git_dir: Option<String>,
    pub head_path: Option<String>,
    pub branch: Option<String>,
    pub stamp: Option<(SystemTime, u64, u64)>,
}

struct SharedState {
    wake_tx: RawFd,
    active_workers: AtomicUsize,
    path_gen: AtomicU64,
    git_gen: AtomicU64,
    path_result: Mutex<Option<(u64, String, Vec<String>)>>,
    git_result: Mutex<Option<(u64, AsyncGitResult)>>,
    history_queue: Mutex<Vec<(String, String)>>,
    history_running: AtomicBool,
}

impl SharedState {
    #[inline]
    fn notify(&self) {
        if self.wake_tx >= 0 {
            let b = [1u8];
            unsafe {
                let _ = libc::write(self.wake_tx, b.as_ptr() as *const libc::c_void, 1);
            }
        }
    }
}

struct WorkerGuard(Arc<SharedState>);
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.active_workers.fetch_sub(1, Ordering::Release);
        self.0.notify();
    }
}

struct HistoryRunningGuard(Arc<SharedState>);
impl Drop for HistoryRunningGuard {
    fn drop(&mut self) {
        self.0.history_running.store(false, Ordering::Release);
    }
}

/// Create a non-blocking, close-on-exec pipe pair `(read_fd, write_fd)`.
fn nonblocking_pipe() -> (RawFd, RawFd) {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return (-1, -1);
    }
    for &fd in &fds {
        unsafe {
            let fl = libc::fcntl(fd, libc::F_GETFD);
            if fl >= 0 {
                libc::fcntl(fd, libc::F_SETFD, fl | libc::FD_CLOEXEC);
            }
            let st = libc::fcntl(fd, libc::F_GETFL);
            if st >= 0 {
                libc::fcntl(fd, libc::F_SETFL, st | libc::O_NONBLOCK);
            }
        }
    }
    (fds[0], fds[1])
}

pub struct AsyncRuntime {
    wake_rx: RawFd,
    shared: Option<Arc<SharedState>>,
    workers: Vec<JoinHandle<()>>,
    pending_path: Option<String>,
    pending_git: Option<(String, Option<String>)>,
}

impl AsyncRuntime {
    /// Lazily initialized runtime: zero syscalls and zero threads for scripts / `-c`.
    pub fn new() -> Self {
        Self {
            wake_rx: -1,
            shared: None,
            workers: Vec::new(),
            pending_path: None,
            pending_git: None,
        }
    }

    /// Close inherited wakeup pipe FDs and clear runtime state in a forked child process.
    pub fn reset_after_fork(&mut self) {
        // Parent threads do not exist in the child; drop handles without joining.
        self.workers.clear();
        if let Some(s) = self.shared.take() {
            if s.wake_tx >= 0 {
                unsafe {
                    libc::close(s.wake_tx);
                }
            }
        }
        if self.wake_rx >= 0 {
            unsafe {
                libc::close(self.wake_rx);
            }
            self.wake_rx = -1;
        }
        self.pending_path = None;
        self.pending_git = None;
    }

    fn ensure_init(&mut self) -> Arc<SharedState> {
        if let Some(ref s) = self.shared {
            return Arc::clone(s);
        }
        let (rx, tx) = nonblocking_pipe();
        self.wake_rx = rx;
        let s = Arc::new(SharedState {
            wake_tx: tx,
            active_workers: AtomicUsize::new(0),
            path_gen: AtomicU64::new(0),
            git_gen: AtomicU64::new(0),
            path_result: Mutex::new(None),
            git_result: Mutex::new(None),
            history_queue: Mutex::new(Vec::new()),
            history_running: AtomicBool::new(false),
        });
        self.shared = Some(Arc::clone(&s));
        s
    }

    /// Wake pipe read descriptor for `poll()` multiplexing, or `-1` if uninitialized.
    #[inline]
    pub fn wake_fd(&self) -> RawFd {
        self.wake_rx
    }

    /// Drain any pending notification bytes from the wake pipe without blocking.
    pub fn drain_wake(&self) {
        if self.wake_rx < 0 {
            return;
        }
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.wake_rx, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n > 0 {
                continue;
            }
            if n < 0 && crate::sys::errno() == libc::EINTR {
                continue;
            }
            break;
        }
    }

    /// Reap handles of any background workers that have already exited.
    fn reap_finished(&mut self) {
        let mut i = 0;
        while i < self.workers.len() {
            if self.workers[i].is_finished() {
                let h = self.workers.swap_remove(i);
                let _ = h.join();
            } else {
                i += 1;
            }
        }
    }

    /// Spawn a tracked background worker thread.
    fn spawn_worker<F>(&mut self, shared: Arc<SharedState>, f: F)
    where
        F: FnOnce(Arc<SharedState>) + Send + 'static,
    {
        self.reap_finished();
        shared.active_workers.fetch_add(1, Ordering::AcqRel);
        let task = Arc::new(Mutex::new(Some(f)));
        let task2 = Arc::clone(&task);
        let s2 = Arc::clone(&shared);
        match thread::Builder::new().name("nash-async".into()).spawn(move || {
            let _guard = WorkerGuard(Arc::clone(&s2));
            if let Some(func) = task2.lock().ok().and_then(|mut g| g.take()) {
                func(s2);
            }
        }) {
            Ok(h) => self.workers.push(h),
            Err(_) => {
                // Thread spawn failed (e.g. RLIMIT_NPROC): run synchronously as safe fallback.
                let _guard = WorkerGuard(Arc::clone(&shared));
                if let Some(func) = task.lock().ok().and_then(|mut g| g.take()) {
                    func(shared);
                }
            }
        }
    }

    /// Asynchronously pre-warm `$PATH` command list on background worker threads.
    pub fn request_path_scan(&mut self, path: String) {
        if self.pending_path.as_deref() == Some(path.as_str()) {
            return;
        }
        self.pending_path = Some(path.clone());
        let shared = self.ensure_init();
        let gen = shared.path_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.spawn_worker(shared, move |st| {
            let cmds = crate::shell::scan_path_commands(&path);
            if st.path_gen.load(Ordering::Acquire) == gen {
                if let Ok(mut guard) = st.path_result.lock() {
                    if st.path_gen.load(Ordering::Acquire) == gen {
                        *guard = Some((gen, path, cmds));
                    }
                }
            }
        });
    }

    /// Non-blockingly harvest a completed `$PATH` scan if ready.
    pub fn take_path_result(&mut self) -> Option<(String, Vec<String>)> {
        let (res, cur_gen) = {
            let s = self.shared.as_ref()?;
            let res = s.path_result.lock().ok().and_then(|mut g| g.take())?;
            (res, s.path_gen.load(Ordering::Acquire))
        };
        if res.0 == cur_gen {
            self.pending_path = None;
        }
        self.reap_finished();
        if res.0 == cur_gen {
            Some((res.1, res.2))
        } else {
            None
        }
    }

    /// Asynchronously resolve Git repository and branch for `(cwd, git_dir_env)`.
    pub fn request_git_lookup(&mut self, cwd: String, git_dir_env: Option<String>) {
        if self.pending_git.as_ref() == Some(&(cwd.clone(), git_dir_env.clone())) {
            return;
        }
        self.pending_git = Some((cwd.clone(), git_dir_env.clone()));
        let shared = self.ensure_init();
        let gen = shared.git_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.spawn_worker(shared, move |st| {
            let res = crate::prompt::resolve_git_snapshot(&cwd, git_dir_env.as_deref());
            if st.git_gen.load(Ordering::Acquire) == gen {
                if let Ok(mut guard) = st.git_result.lock() {
                    if st.git_gen.load(Ordering::Acquire) == gen {
                        *guard = Some((gen, res));
                    }
                }
            }
        });
    }

    /// Wait up to `budget` for a pending Git result to arrive before rendering,
    /// returning it immediately if ready (so fast local repos incur zero redraw flicker).
    pub fn wait_git_briefly(&mut self, budget: Duration) -> Option<AsyncGitResult> {
        if let Some(res) = self.take_git_result() {
            return Some(res);
        }
        if self.pending_git.is_none() || self.wake_rx < 0 {
            return None;
        }
        let deadline = Instant::now() + budget.min(Duration::from_millis(50));
        let mut out = None;
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let rem_ms = (deadline - now).as_millis().clamp(1, 50) as i32;
            let mut pfd = libc::pollfd {
                fd: self.wake_rx,
                events: libc::POLLIN,
                revents: 0,
            };
            let r = crate::sys::poll(std::slice::from_mut(&mut pfd), rem_ms);
            if r < 0 {
                if crate::sys::errno() == libc::EINTR {
                    continue;
                }
                break;
            }
            if r == 0 {
                break;
            }
            self.drain_wake();
            if let Some(res) = self.take_git_result() {
                out = Some(res);
                break;
            }
        }
        // Preserve wakeup notification if another async result (e.g. PATH scan) is ready.
        if let Some(ref s) = self.shared {
            let has_path = s.path_result.lock().ok().map(|g| g.is_some()).unwrap_or(false);
            if has_path {
                s.notify();
            }
        }
        out
    }

    /// Non-blockingly harvest a completed Git prompt resolution if ready.
    pub fn take_git_result(&mut self) -> Option<AsyncGitResult> {
        let (res, cur_gen) = {
            let s = self.shared.as_ref()?;
            let res = s.git_result.lock().ok().and_then(|mut g| g.take())?;
            (res, s.git_gen.load(Ordering::Acquire))
        };
        if res.0 == cur_gen {
            self.pending_git = None;
        }
        self.reap_finished();
        if res.0 == cur_gen {
            Some(res.1)
        } else {
            None
        }
    }

    /// Enqueue a history line for asynchronous background append to disk.
    pub fn enqueue_history_append(&mut self, path: String, line: String) {
        let shared = self.ensure_init();
        if let Ok(mut q) = shared.history_queue.lock() {
            q.push((path, line));
        }
        if shared
            .history_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.spawn_worker(shared, move |st| {
                let _running_guard = HistoryRunningGuard(Arc::clone(&st));
                loop {
                    let batch: Vec<(String, String)> = {
                        let Ok(mut q) = st.history_queue.lock() else {
                            break;
                        };
                        if q.is_empty() {
                            st.history_running.store(false, Ordering::Release);
                            break;
                        }
                        std::mem::take(&mut *q)
                    };
                    for (p, text) in batch {
                        if let Ok(mut f) = std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .mode(0o600)
                            .open(&p)
                        {
                            let _ = f.write_all(text.as_bytes());
                        }
                    }
                }
            });
        }
    }

    /// Join all in-flight background worker threads before `fork()` or process exit.
    /// Fast path is a single atomic load when no workers are active.
    #[inline]
    pub fn quiesce(&mut self) {
        if self.workers.is_empty() {
            return;
        }
        self.quiesce_slow();
    }

    #[cold]
    fn quiesce_slow(&mut self) {
        for h in self.workers.drain(..) {
            let _ = h.join();
        }
        self.drain_wake();
    }

    /// Whether any background worker is currently active.
    #[allow(dead_code)]
    pub fn has_active_workers(&self) -> bool {
        self.shared
            .as_ref()
            .map(|s| s.active_workers.load(Ordering::Acquire) > 0)
            .unwrap_or(false)
    }
}

impl Drop for AsyncRuntime {
    fn drop(&mut self) {
        self.quiesce();
        if let Some(ref s) = self.shared {
            if s.wake_tx >= 0 {
                unsafe {
                    libc::close(s.wake_tx);
                }
            }
        }
        if self.wake_rx >= 0 {
            unsafe {
                libc::close(self.wake_rx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn async_path_scan_and_history_append_quiesce_cleanly() {
        let mut rt = AsyncRuntime::new();
        let scan_path = std::env::var("PATH")
            .ok()
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "/bin:/usr/bin".to_string());
        rt.request_path_scan(scan_path.clone());

        let tmp = std::env::temp_dir().join(format!("nash_async_hist_{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        rt.enqueue_history_append(tmp.to_string_lossy().into_owned(), "1\t0\t0\t/\techo hi\n".into());
        rt.enqueue_history_append(tmp.to_string_lossy().into_owned(), "2\t0\t0\t/\techo bye\n".into());

        rt.quiesce();
        assert!(!rt.has_active_workers());

        let (p, cmds) = rt.take_path_result().expect("path result ready");
        assert_eq!(p, scan_path);
        assert!(!cmds.is_empty());

        let saved = std::fs::read_to_string(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert!(saved.contains("echo hi"));
        assert!(saved.contains("echo bye"));
    }

    #[test]
    fn async_git_lookup_wakes_poll_pipe() {
        let mut rt = AsyncRuntime::new();
        let cwd = std::env::current_dir().unwrap().to_string_lossy().into_owned();
        rt.request_git_lookup(cwd.clone(), None);
        let res = rt.wait_git_briefly(Duration::from_millis(50));
        rt.quiesce();
        let final_res = res.or_else(|| rt.take_git_result()).expect("git result delivered");
        assert_eq!(final_res.cwd, cwd);
    }
}
