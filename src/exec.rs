//! Command execution: pipelines, redirections, job control, functions.

use crate::ast::*;
use crate::expand::shell_quote;
use crate::parser::Parser;
use crate::shell::*;
use crate::sys::{self, WaitStatus};
use std::ffi::CString;
use std::rc::Rc;
use std::time::Instant;

pub const ERR_TRAP: i32 = -1;
const DECL: &[&str] = &["declare", "typeset", "local", "export", "readonly"];

fn rusage_times() -> (f64, f64) {
    let mut user = 0.0;
    let mut sys_ = 0.0;
    for who in [libc::RUSAGE_SELF, libc::RUSAGE_CHILDREN] {
        unsafe {
            let mut ru: libc::rusage = std::mem::zeroed();
            libc::getrusage(who, &mut ru);
            user += ru.ru_utime.tv_sec as f64 + ru.ru_utime.tv_usec as f64 / 1e6;
            sys_ += ru.ru_stime.tv_sec as f64 + ru.ru_stime.tv_usec as f64 / 1e6;
        }
    }
    (user, sys_)
}

fn fmt_time(t: f64) -> String {
    format!("{}m{:.3}s", (t / 60.0) as u64, t % 60.0)
}

pub fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let m = b.len();
    let mut prev2: Vec<usize> = vec![0; m + 1];
    let mut prev: Vec<usize> = (0..=m).collect();
    let mut cur: Vec<usize> = vec![0; m + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=m {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                cur[j] = cur[j].min(prev2[j - 2] + 1);
            }
        }
        std::mem::swap(&mut prev2, &mut prev);
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[m]
}

impl Shell {
    // ---------- entry points ----------

    /// Parse and run shell source text, one complete command at a time.
    pub fn run_source(&mut self, src: &str, name: &str) -> R {
        let mut p = Parser::new(src);
        self.run_parser(&mut p, name)
    }

    /// Parse and run owned shell source text without copying the source buffer.
    pub fn run_source_owned(&mut self, src: String, name: &str) -> R {
        let mut p = Parser::from_string(src);
        self.run_parser(&mut p, name)
    }

    fn run_parser(&mut self, p: &mut Parser, name: &str) -> R {
        let mut status = self.last_status;
        loop {
            p.aliases = self.aliases.clone();
            match p.parse_program_command() {
                Ok(None) => break,
                Ok(Some(cmd)) => {
                    status = match self.run(&cmd) {
                        // an expansion error aborts only the current command
                        Err(Flow::Abort(s)) if self.try_depth == 0 => {
                            self.last_status = s;
                            return Ok(s);
                        }
                        other => other?,
                    }
                }
                Err(e) => {
                    if self.interactive && name == "nash" {
                        sherr!("{}", e.msg);
                    } else {
                        sherr!("{}: line {}: {}", name, e.line, e.msg);
                    }
                    self.last_status = 2;
                    return Ok(2);
                }
            }
        }
        Ok(status)
    }

    pub fn run(&mut self, cmd: &Cmd) -> R {
        let r = self.run_inner(cmd);
        if let Ok(s) = &r {
            self.last_status = *s;
        }
        r
    }

    #[inline]
    pub fn check_signals(&mut self) -> Result<(), Flow> {
        use std::sync::atomic::Ordering;
        if !sys::ANY_PENDING.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.check_signals_slow()
    }

    #[cold]
    fn check_signals_slow(&mut self) -> Result<(), Flow> {
        use std::sync::atomic::Ordering;
        sys::ANY_PENDING.store(false, Ordering::SeqCst);
        for sig in 1..65 {
            if !sys::take_pending(sig) {
                continue;
            }
            match self.traps.get(&sig).cloned() {
                Some(cmd) => {
                    if !cmd.is_empty() {
                        self.run_trap(&cmd)?;
                    }
                }
                None => {
                    if sig == libc::SIGINT && self.interactive && !self.is_child {
                        sys::ANY_PENDING.store(true, Ordering::SeqCst);
                        return Err(Flow::Interrupt);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn run_trap(&mut self, cmd: &str) -> Result<(), Flow> {
        if self.in_trap {
            return Ok(());
        }
        self.in_trap = true;
        let saved = self.last_status;
        let r = self.run_source(cmd, "trap");
        self.in_trap = false;
        self.last_status = saved;
        match r {
            Err(Flow::Exit(s)) => Err(Flow::Exit(s)),
            _ => Ok(()),
        }
    }

    /// Apply errexit / `try` semantics to a finished command.
    #[inline]
    fn after(&mut self, status: i32) -> R {
        if status == 0 || self.cond_depth > 0 {
            return Ok(status);
        }
        if !self.traps.is_empty() {
            if let Some(t) = self.traps.get(&ERR_TRAP).cloned() {
                self.run_trap(&t)?;
            }
        }
        if self.try_depth > 0 {
            return Err(Flow::Throw(status));
        }
        if self.opts.errexit {
            return Err(Flow::Exit(status));
        }
        Ok(status)
    }

    fn loop_iter(&mut self, body: &Cmd, status: &mut i32) -> Result<bool, Flow> {
        self.loop_depth += 1;
        let r = self.run(body);
        self.loop_depth -= 1;
        match r {
            Ok(s) => {
                *status = s;
                Ok(false)
            }
            Err(Flow::Break(n)) => {
                if n > 1 {
                    Err(Flow::Break(n - 1))
                } else {
                    *status = 0;
                    Ok(true)
                }
            }
            Err(Flow::Continue(n)) => {
                if n > 1 {
                    Err(Flow::Continue(n - 1))
                } else {
                    *status = 0;
                    Ok(false)
                }
            }
            Err(e) => Err(e),
        }
    }

    fn drain_procsubst(&mut self, mark: usize) {
        if self.procsubst_fds.len() > mark {
            for fd in self.procsubst_fds.split_off(mark) {
                sys::close(fd);
            }
            self.reap();
        }
    }

    fn run_cond(&mut self, c: &Cmd) -> R {
        self.cond_depth += 1;
        let r = self.run(c);
        self.cond_depth -= 1;
        r
    }

    fn run_inner(&mut self, cmd: &Cmd) -> R {
        match cmd {
            Cmd::Simple(sc) => {
                let s = self.exec_simple(sc)?;
                self.after(s)
            }
            Cmd::List(items) => {
                let mut st = 0;
                for it in items {
                    self.check_signals()?;
                    if self.job_control && !self.is_child && !it.bg {
                        if let Some(t) = &it.text {
                            self.cur_text = t.clone();
                        }
                    }
                    if it.bg {
                        let text = it.text.clone().unwrap_or_default();
                        st = self.run_bg(&it.cmd, &text)?;
                        self.last_status = st;
                    } else {
                        match self.run(&it.cmd) {
                            Ok(s) => st = s,
                            Err(Flow::Abort(s)) => {
                                self.last_status = s;
                                return Err(Flow::Abort(s));
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
                Ok(st)
            }
            Cmd::AndOr(l, and, r) => {
                let ls = self.run_cond(l)?;
                self.last_status = ls;
                if (ls == 0) == *and {
                    self.run(r)
                } else {
                    Ok(ls)
                }
            }
            Cmd::Pipeline { cmds, negate, timed } => {
                let t0 = Instant::now();
                let (u0, s0) = if *timed { rusage_times() } else { (0.0, 0.0) };
                if *negate {
                    self.cond_depth += 1;
                }
                let (r, already_after) = if cmds.is_empty() {
                    (Ok(0), false)
                } else if cmds.len() == 1 {
                    (self.run(&cmds[0]), true)
                } else {
                    match self.run_pipeline(cmds) {
                        Ok((s, done)) => (Ok(s), done),
                        Err(e) => (Err(e), false),
                    }
                };
                if *negate {
                    self.cond_depth -= 1;
                }
                if *timed {
                    let (u1, s1) = rusage_times();
                    err!("\nreal\t{}\nuser\t{}\nsys\t{}\n", fmt_time(t0.elapsed().as_secs_f64()), fmt_time(u1 - u0), fmt_time(s1 - s0));
                }
                let s = r?;
                if *negate {
                    Ok((s == 0) as i32)
                } else if cmds.len() > 1 && !already_after {
                    self.after(s)
                } else {
                    self.last_status = s;
                    Ok(s)
                }
            }
            Cmd::Group(body) => self.run(body),
            Cmd::Subshell(body) => {
                let s = self.run_subshell(body)?;
                self.after(s)
            }
            Cmd::If { conds, else_ } => {
                for (c, body) in conds {
                    if self.run_cond(c)? == 0 {
                        return self.run(body);
                    }
                }
                match else_ {
                    Some(e) => self.run(e),
                    None => Ok(0),
                }
            }
            Cmd::While { cond, body, until, jit } => {
                if let Some(compiled) = jit.get_or_compile(|| crate::jit::CompiledLoop::compile_while(cond, body, *until)) {
                    if let Some(res) = crate::jit::try_run_compiled(self, compiled) {
                        return res;
                    }
                }
                let mut status = 0;
                loop {
                    self.check_signals()?;
                    self.loop_depth += 1;
                    let c = self.run_cond(cond);
                    self.loop_depth -= 1;
                    let c = match c {
                        Ok(c) => c,
                        Err(Flow::Break(n)) => {
                            if n > 1 {
                                return Err(Flow::Break(n - 1));
                            }
                            status = 0;
                            break;
                        }
                        Err(Flow::Continue(n)) => {
                            if n > 1 {
                                return Err(Flow::Continue(n - 1));
                            }
                            status = 0;
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    if (c == 0) == *until {
                        break;
                    }
                    if self.loop_iter(body, &mut status)? {
                        break;
                    }
                }
                Ok(status)
            }
            Cmd::For { var, words, body } => {
                let mark = self.procsubst_fds.len();
                let res = (|| -> R {
                    let items = match words {
                        Some(ws) => self.expand_words(ws)?,
                        None => self.pos_params.clone(),
                    };
                    let mut status = 0;
                    for it in items {
                        self.check_signals()?;
                        if let Err(e) = self.set_str(var, it) {
                            return self.fail(e);
                        }
                        if self.loop_iter(body, &mut status)? {
                            break;
                        }
                    }
                    Ok(status)
                })();
                self.drain_procsubst(mark);
                res
            }
            Cmd::CFor { init, cond, step, body, jit } => {
                if let Some(compiled) = jit.get_or_compile(|| crate::jit::CompiledLoop::compile_cfor(init, cond, step, body)) {
                    if let Some(res) = crate::jit::try_run_compiled(self, compiled) {
                        return res;
                    }
                }
                if !init.is_empty() {
                    self.eval_arith(init)?;
                }
                let mut status = 0;
                loop {
                    self.check_signals()?;
                    if !cond.is_empty() && !self.eval_arith(cond)?.truthy() {
                        break;
                    }
                    if self.loop_iter(body, &mut status)? {
                        break;
                    }
                    if !step.is_empty() {
                        self.eval_arith(step)?;
                    }
                }
                Ok(status)
            }
            Cmd::Case { word, arms } => {
                let mark = self.procsubst_fds.len();
                let res = (|| -> R {
                    let s = self.expand_word_str(word)?;
                    let mut status = 0;
                    let mut fall = false;
                    for (pats, body, term) in arms {
                        let mut hit = fall;
                        if !hit {
                            for p in pats {
                                let pat = self.expand_pattern(p)?;
                                if crate::glob::matches(&pat, &s) {
                                    hit = true;
                                    break;
                                }
                            }
                        }
                        if hit {
                            status = self.run(body)?;
                            match term {
                                CaseTerm::Break => break,
                                CaseTerm::Fall => fall = true,
                                CaseTerm::Cont => fall = false,
                            }
                        }
                    }
                    Ok(status)
                })();
                self.drain_procsubst(mark);
                res
            }
            Cmd::FuncDef(f) => {
                self.define_func(f.name.clone(), f.clone());
                Ok(0)
            }
            Cmd::Cond(e) => {
                let mark = self.procsubst_fds.len();
                let res = self.eval_cond(e);
                self.drain_procsubst(mark);
                let b = res?;
                self.after(!b as i32)
            }
            Cmd::Arith(ca) => {
                let n = self.eval_arith(ca)?;
                self.after(!n.truthy() as i32)
            }
            Cmd::Try { body, catch } => {
                let saved_cond = std::mem::replace(&mut self.cond_depth, 0);
                self.try_depth += 1;
                let r = self.run(body);
                self.try_depth -= 1;
                self.cond_depth = saved_cond;
                match r {
                    Err(Flow::Throw(s)) | Err(Flow::Abort(s)) => {
                        self.last_status = s;
                        let _ = self.set_str("ERROR", s.to_string());
                        match catch {
                            Some(c) => self.run(c),
                            None => Ok(s),
                        }
                    }
                    other => other,
                }
            }
            Cmd::Redirected(inner, redirs) => {
                let mark = self.procsubst_fds.len();
                let ok = self.apply_redirs_scoped(redirs);
                let r = match ok {
                    Ok(true) => self.run(inner),
                    Ok(false) => {
                        self.pop_redirs();
                        self.drain_procsubst(mark);
                        return self.after(1);
                    }
                    Err(e) => Err(e),
                };
                self.pop_redirs();
                self.drain_procsubst(mark);
                r
            }
        }
    }

    // ---------- processes ----------

    pub fn fork(&mut self) -> Result<i32, Flow> {
        self.async_rt.quiesce();
        let pid = sys::fork();
        if pid < 0 {
            return self.fail(format!("fork: {}", sys::last_error()));
        }
        Ok(pid)
    }

    /// Prepare a freshly forked child process.
    pub fn child_setup(&mut self, jc: bool, pgid: i32, fg: bool) {
        self.async_rt.reset_after_fork();
        self.saved_redirs_stack.clear();
        let was_interactive = self.interactive;
        self.is_child = true;
        if jc {
            let pid = sys::getpid();
            let pg = if pgid == 0 { pid } else { pgid };
            let _ = sys::setpgid(0, pg);
            if fg {
                let _ = sys::tcsetpgrp(self.tty, pg);
            }
        }
        if was_interactive {
            for s in [libc::SIGINT, libc::SIGQUIT, libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU, libc::SIGTERM, libc::SIGWINCH] {
                sys::default_signal(s);
            }
        }
        for (sig, cmd) in &self.traps {
            if *sig > 0 && !cmd.is_empty() {
                sys::default_signal(*sig);
            }
        }
        self.traps.retain(|_, c| c.is_empty());
        self.interactive = false;
        self.job_control = false;
        self.jobs.clear();
        for d in &mut self.defers {
            d.clear();
        }
    }

    pub fn run_child(&mut self, cmd: &Cmd) -> i32 {
        if let Cmd::Simple(_) = cmd {
            self.exec_direct = true;
        }
        match self.run(cmd) {
            Ok(s) => s,
            Err(Flow::Exit(s)) | Err(Flow::Return(s)) | Err(Flow::Abort(s)) | Err(Flow::Throw(s)) => s,
            Err(Flow::Interrupt) => 130,
            Err(_) => self.last_status,
        }
    }

    pub fn exit_child(&mut self, mut status: i32) -> ! {
        if let Some(t) = self.traps.remove(&0) {
            self.last_status = status;
            if let Err(Flow::Exit(s)) = self.run_trap(&t) {
                status = s;
            }
        }
        sys::_exit(status)
    }

    pub fn add_job(&mut self, pgid: i32, procs: Vec<Proc>, text: &str) -> usize {
        let id = self.jobs.iter().map(|j| j.id).max().unwrap_or(0) + 1;
        self.jobs.push(Job { id, pgid, procs, text: text.to_string(), notified: false });
        id
    }

    /// Wait for a foreground job. Returns the exit status of each process.
    pub fn wait_job(&mut self, pgid: i32, pids: Vec<i32>, text: &str) -> Result<Vec<i32>, Flow> {
        let jc = self.job_control && pgid != 0;
        let mut sts = vec![0; pids.len()];
        let mut stopped_at = None;
        let mut sigint = false;
        'outer: for (i, &pid) in pids.iter().enumerate() {
            loop {
                let st = match sys::waitpid_status(pid, if jc { sys::WUNTRACED } else { 0 }) {
                    Some(s) => s,
                    None => {
                        if sys::errno() == sys::EINTR {
                            if let Err(f) = self.check_signals() {
                                return Err(f);
                            }
                            continue;
                        }
                        sts[i] = 127;
                        break;
                    }
                };
                match sys::decode_status(st) {
                    WaitStatus::Exited(c) => sts[i] = c,
                    WaitStatus::Signaled(s) => {
                        sts[i] = 128 + s;
                        if s == libc::SIGINT {
                            sigint = true;
                        } else if i == pids.len() - 1 {
                            let d = sys::sig_description(s);
                            if !d.is_empty() && !self.is_child {
                                err!("{}\n", d);
                            }
                        }
                    }
                    WaitStatus::Stopped => {
                        stopped_at = Some(i);
                        break 'outer;
                    }
                    WaitStatus::Continued => continue,
                }
                break;
            }
        }
        if jc {
            let abnormal = stopped_at.is_some() || sts.iter().any(|s| *s > 128);
            self.take_terminal(abnormal);
        }
        if let Some(idx) = stopped_at {
            let procs = pids.iter().enumerate().map(|(i, &pid)| Proc { pid, status: if i < idx { Some(sts[i]) } else { None }, stopped: i >= idx }).collect();
            let id = self.add_job(pgid, procs, text);
            if let Some(j) = self.jobs.last_mut() {
                j.notified = true;
            }
            err!("\n[{}]+  Stopped                 {}\n", id, text);
            let n = sts.len();
            sts[n - 1] = 128 + libc::SIGTSTP;
            return Ok(sts);
        }
        if sigint && self.interactive {
            err!("\n");
            self.last_status = 130;
            return Err(Flow::Interrupt);
        }
        Ok(sts)
    }

    /// Give the terminal back to the shell and restore its modes.
    pub fn take_terminal(&mut self, restore_modes: bool) {
        unsafe {
            libc::tcsetpgrp(self.tty, self.shell_pgid);
            if restore_modes {
                if let Some(t) = &self.term_modes {
                    libc::tcsetattr(self.tty, libc::TCSADRAIN, t);
                }
            }
        }
    }

    pub fn reap(&mut self) {
        loop {
            let (pid, st) = match sys::waitpid_any(sys::WNOHANG | sys::WUNTRACED | sys::WCONTINUED) {
                Some(x) => x,
                None => break,
            };
            for j in &mut self.jobs {
                for p in &mut j.procs {
                    if p.pid == pid {
                        match sys::decode_status(st) {
                            WaitStatus::Exited(c) => {
                                p.status = Some(c);
                                p.stopped = false;
                            }
                            WaitStatus::Signaled(s) => {
                                p.status = Some(128 + s);
                                p.stopped = false;
                            }
                            WaitStatus::Stopped => {
                                p.stopped = true;
                                j.notified = false;
                            }
                            WaitStatus::Continued => p.stopped = false,
                        }
                    }
                }
            }
        }
    }

    pub fn notify_jobs(&mut self) {
        self.reap();
        if !self.interactive {
            if self.jobs.len() > 256 {
                self.jobs.retain(|j| !j.done());
            }
            return;
        }
        let last = self.jobs.last().map(|j| j.id).unwrap_or(0);
        for j in &mut self.jobs {
            let mark = if j.id == last { '+' } else { ' ' };
            if j.done() {
                let st = j.status();
                let state = if st == 0 {
                    "Done".to_string()
                } else if st > 128 {
                    let d = sys::sig_description(st - 128);
                    if d.is_empty() {
                        format!("Exit {}", st)
                    } else {
                        d.to_string()
                    }
                } else {
                    format!("Exit {}", st)
                };
                err!("[{}]{}  {:<22}  {}\n", j.id, mark, state, j.text);
            } else if j.stopped() && !j.notified {
                err!("[{}]{}  {:<22}  {}\n", j.id, mark, "Stopped", j.text);
                j.notified = true;
            }
        }
        self.jobs.retain(|j| !j.done());
    }

    fn run_subshell(&mut self, body: &Cmd) -> R {
        let jc = self.job_control;
        let text = self.cur_text.clone();
        let pid = self.fork()?;
        if pid == 0 {
            self.child_setup(jc, 0, true);
            let s = self.run_child(body);
            self.exit_child(s);
        }
        if jc {
            let _ = sys::setpgid(pid, pid);
        }
        let sts = self.wait_job(if jc { pid } else { 0 }, vec![pid], &text)?;
        Ok(sts[0])
    }

    fn run_bg(&mut self, cmd: &Cmd, text: &str) -> R {
        let jc = self.job_control;
        let pid = self.fork()?;
        if pid == 0 {
            self.child_setup(jc, 0, false);
            if !jc {
                sys::ignore_signal(libc::SIGINT);
                sys::ignore_signal(libc::SIGQUIT);
                let fd = sys::open("/dev/null", libc::O_RDONLY, 0);
                if fd >= 0 && fd != 0 {
                    sys::dup2(fd, 0);
                    sys::close(fd);
                }
            }
            let s = self.run_child(cmd);
            self.exit_child(s);
        }
        if jc {
            let _ = sys::setpgid(pid, pid);
        }
        self.last_bg = pid;
        let id = self.add_job(if jc { pid } else { 0 }, vec![Proc { pid, status: None, stopped: false }], text);
        if self.interactive {
            err!("[{}] {}\n", id, pid);
        }
        Ok(0)
    }

    /// Can the last element of a pipeline run in the current shell (zsh style)?
    fn can_lastpipe(&self, cmd: &Cmd) -> bool {
        match cmd {
            Cmd::Simple(sc) => match sc.words.first().and_then(word_literal_str) {
                Some(name) => self.funcs.contains_key(name) || crate::builtins::is_builtin(name),
                None => false,
            },
            Cmd::Subshell(_) | Cmd::Pipeline { .. } => false,
            Cmd::Redirected(inner, _) => self.can_lastpipe(inner),
            _ => true,
        }
    }

    fn run_pipeline(&mut self, cmds: &[Cmd]) -> Result<(i32, bool), Flow> {
        let n = cmds.len();
        let lastpipe = !self.is_child && self.can_lastpipe(&cmds[n - 1]);
        let jc = self.job_control && !lastpipe;
        let text = self.cur_text.clone();
        let saved_stdin = if lastpipe { sys::save_fd(0) } else { -1 };
        let mut pgid = 0;
        let mut pids = Vec::new();
        let mut prev_r = -1;
        for (i, c) in cmds.iter().enumerate() {
            let last = i == n - 1;
            if last && lastpipe {
                break;
            }
            let (r, w) = if !last {
                match sys::pipe() {
                    Some(p) => p,
                    None => {
                        if prev_r >= 0 {
                            sys::close(prev_r);
                        }
                        if saved_stdin >= 0 {
                            sys::close(saved_stdin);
                        }
                        return self.fail(format!("pipe: {}", sys::last_error()));
                    }
                }
            } else {
                (-1, -1)
            };
            let pid = match self.fork() {
                Ok(p) => p,
                Err(e) => {
                    if prev_r >= 0 {
                        sys::close(prev_r);
                    }
                    if r >= 0 {
                        sys::close(r);
                    }
                    if w >= 0 {
                        sys::close(w);
                    }
                    if saved_stdin >= 0 {
                        sys::close(saved_stdin);
                    }
                    return Err(e);
                }
            };
            if pid == 0 {
                let was_interactive = self.interactive;
                self.child_setup(jc, pgid, true);
                if saved_stdin >= 0 {
                    sys::close(saved_stdin);
                }
                if lastpipe && was_interactive {
                    sys::ignore_signal(libc::SIGTSTP);
                }
                if prev_r >= 0 && prev_r != 0 {
                    sys::dup2(prev_r, 0);
                    sys::close(prev_r);
                }
                if w >= 0 {
                    if r != 1 {
                        sys::close(r);
                    }
                    if w != 1 {
                        sys::dup2(w, 1);
                        sys::close(w);
                    }
                    if r == 1 {
                        // `r` was overwritten by dup2(w, 1) above; nothing else to close.
                    }
                }
                let s = self.run_child(c);
                self.exit_child(s);
            }
            if jc {
                if pgid == 0 {
                    pgid = pid;
                }
                unsafe {
                    libc::setpgid(pid, pgid);
                }
            }
            if prev_r >= 0 {
                sys::close(prev_r);
            }
            if w >= 0 {
                sys::close(w);
            }
            prev_r = r;
            pids.push(pid);
        }
        let mut sts;
        let mut flow = None;
        if lastpipe {
            if prev_r >= 0 && prev_r != 0 {
                sys::dup2(prev_r, 0);
                sys::close(prev_r);
            }
            let r = self.run(&cmds[n - 1]);
            if saved_stdin >= 0 {
                sys::dup2(saved_stdin, 0);
                sys::close(saved_stdin);
            } else {
                sys::close(0);
            }
            sts = self.wait_job(0, pids, &text)?;
            match r {
                Ok(s) => sts.push(s),
                Err(e) => {
                    sts.push(self.last_status);
                    flow = Some(e);
                }
            }
        } else {
            sts = self.wait_job(pgid, pids, &text)?;
        }
        let _ = self.set("PIPESTATUS", Val::Arr(sts.iter().map(|s| s.to_string()).collect()));
        if let Some(e) = flow {
            return Err(e);
        }
        let last_st = *sts.last().unwrap();
        let mut status = last_st;
        if self.opts.pipefail {
            if let Some(s) = sts.iter().rev().find(|s| **s != 0) {
                status = *s;
            }
        }
        let already_after = lastpipe && !(status != 0 && last_st == 0);
        Ok((status, already_after))
    }

    pub fn cmd_subst(&mut self, cmd: &Cmd) -> Result<String, Flow> {
        let simple = unwrap_simple_cmd(cmd);
        // $(< file)
        if let Some(sc) = simple {
            if sc.words.is_empty()
                && sc.assigns.is_empty()
                && sc.redirs.len() == 1
                && matches!(sc.redirs[0].kind, RedirKind::In)
                && matches!(sc.redirs[0].fd, None | Some(0))
            {
                let path = self.expand_word_str(&sc.redirs[0].target)?;
                return match std::fs::read(&path) {
                    Ok(b) => {
                        self.last_subst = Some(0);
                        self.last_status = 0;
                        Ok(String::from_utf8_lossy(&b).trim_end_matches('\n').replace('\0', ""))
                    }
                    Err(e) => {
                        sherr!("{}: {}", path, sys::strerror(e.raw_os_error().unwrap_or(0)));
                        self.last_subst = Some(1);
                        self.last_status = 1;
                        Ok(String::new())
                    }
                };
            }
            // Fast path: pure side-effect-free builtins run directly in-process without fork/pipe.
            if let Some(res) = self.try_cmd_subst_builtin(sc) {
                return res;
            }
            // Fast path: simple external command spawned via posix_spawn (vfork/clone) instead of fork.
            if let Some(res) = self.try_cmd_subst_external(sc) {
                return res;
            }
        }
        let (r, w) = match sys::pipe() {
            Some(p) => p,
            None => return self.fail(format!("pipe: {}", sys::last_error())),
        };
        let pid = match self.fork() {
            Ok(p) => p,
            Err(e) => {
                sys::close(r);
                sys::close(w);
                return Err(e);
            }
        };
        if pid == 0 {
            self.child_setup(false, 0, false);
            if r != 1 {
                sys::close(r);
            }
            if w != 1 {
                sys::dup2(w, 1);
                sys::close(w);
            }
            let s = self.run_child(cmd);
            self.exit_child(s);
        }
        sys::close(w);
        let bytes = sys::read_all(r);
        sys::close(r);
        let st = self.wait_pid(pid);
        self.last_subst = Some(st);
        self.last_status = st;
        let mut s = String::from_utf8_lossy(&bytes).into_owned();
        if s.contains('\0') {
            s = s.replace('\0', "");
        }
        let n = s.trim_end_matches('\n').len();
        s.truncate(n);
        Ok(s)
    }

    fn try_cmd_subst_builtin(&mut self, sc: &SimpleCmd) -> Option<Result<String, Flow>> {
        if !sc.assigns.is_empty() || !sc.redirs.is_empty() {
            return None;
        }
        let name = sc.words.first().and_then(word_literal_str)?;
        if !matches!(name, "echo" | "printf" | ":" | "true" | "false" | "pwd") {
            return None;
        }
        if self.funcs.contains_key(name) {
            return None;
        }
        if !sc.words[1..].iter().all(word_is_pure) {
            return None;
        }
        let saved_lineno = self.lineno;
        self.lineno = sc.line;
        if let Err(e) = self.check_signals() {
            self.lineno = saved_lineno;
            return Some(Err(e));
        }
        // Fast path for `echo <single literal>` without even allocating a Vec<String>
        if name == "echo" && sc.words.len() == 2 && !self.opts.xtrace {
            if let Some(lit) = word_literal_str(&sc.words[1]) {
                if !lit.starts_with('-') && !lit.contains(['{', '*', '?', '[']) && !lit.contains("@(") && !lit.contains("+(") && !lit.contains("!(") {
                    self.lineno = saved_lineno;
                    self.last_subst = Some(0);
                    self.last_status = 0;
                    let mut s = lit.to_string();
                    if s.contains('\0') {
                        s = s.replace('\0', "");
                    }
                    let n = s.trim_end_matches('\n').len();
                    s.truncate(n);
                    return Some(Ok(s));
                }
            }
        }
        let mut args = Vec::with_capacity(sc.words.len().saturating_sub(1));
        for w in &sc.words[1..] {
            match self.expand_word_into(w, &mut args) {
                Ok(()) => {}
                Err(Flow::Abort(s)) | Err(Flow::Exit(s)) => {
                    self.lineno = saved_lineno;
                    self.last_subst = Some(s);
                    self.last_status = s;
                    return Some(Ok(String::new()));
                }
                Err(e) => {
                    self.lineno = saved_lineno;
                    return Some(Err(e));
                }
            }
        }
        if name == "printf" && args.len() >= 2 && args[0] == "-v" {
            self.lineno = saved_lineno;
            return None;
        }
        if self.opts.xtrace {
            let mut parts = Vec::with_capacity(args.len() + 1);
            parts.push(shell_quote(name));
            for a in &args {
                parts.push(shell_quote(a));
            }
            self.xtrace(&parts.join(" "));
        }
        let (mut s, st) = match name {
            ":" | "true" => (String::new(), 0),
            "false" => (String::new(), 1),
            "pwd" => {
                let p = if args.first().map(|a| a == "-P").unwrap_or(false) {
                    std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
                } else {
                    self.cwd()
                };
                (p, 0)
            }
            "echo" => {
                let mut esc = false;
                let mut i = 0;
                while i < args.len() {
                    let a = &args[i];
                    if a.len() > 1 && a.starts_with('-') && a[1..].chars().all(|c| matches!(c, 'n' | 'e' | 'E')) {
                        for c in a[1..].chars() {
                            match c {
                                'e' => esc = true,
                                'E' => esc = false,
                                _ => {}
                            }
                        }
                        i += 1;
                    } else {
                        break;
                    }
                }
                let mut out = args[i..].join(" ");
                if esc {
                    let (t, _) = crate::builtins::unescape(&out);
                    out = t;
                }
                (out, 0)
            }
            "printf" => {
                let mut a = args.as_slice();
                if !a.is_empty() && a[0] == "--" {
                    a = &a[1..];
                }
                if a.is_empty() {
                    sherr!("printf: usage: printf [-v var] format [arguments]");
                    (String::new(), 2)
                } else {
                    let (out, ok) = crate::builtins::printf_format(&a[0], &a[1..]);
                    (out, !ok as i32)
                }
            }
            _ => unreachable!(),
        };
        self.lineno = saved_lineno;
        if s.contains('\0') {
            s = s.replace('\0', "");
        }
        let n = s.trim_end_matches('\n').len();
        s.truncate(n);
        self.last_subst = Some(st);
        self.last_status = st;
        Some(Ok(s))
    }

    fn try_cmd_subst_external(&mut self, sc: &SimpleCmd) -> Option<Result<String, Flow>> {
        if !sc.assigns.is_empty() || !sc.redirs.is_empty() || self.opts.autocd || self.opts.xtrace || self.scopes.len() != 1 {
            return None;
        }
        let name = sc.words.first().and_then(word_literal_str)?;
        if name.contains(['{', '*', '?', '[']) || name.contains("@(") || name.contains("+(") || name.contains("!(") {
            return None;
        }
        if self.funcs.contains_key(name) || crate::builtins::is_builtin(name) {
            return None;
        }
        if !sc.words.iter().all(word_is_pure) {
            return None;
        }
        let saved_lineno = self.lineno;
        self.lineno = sc.line;
        if let Err(e) = self.check_signals() {
            self.lineno = saved_lineno;
            return Some(Err(e));
        }
        let mut argv = Vec::with_capacity(sc.words.len());
        for w in &sc.words {
            match self.expand_word_into(w, &mut argv) {
                Ok(()) => {}
                Err(Flow::Abort(s)) | Err(Flow::Exit(s)) => {
                    self.lineno = saved_lineno;
                    self.last_subst = Some(s);
                    self.last_status = s;
                    return Some(Ok(String::new()));
                }
                Err(e) => {
                    self.lineno = saved_lineno;
                    return Some(Err(e));
                }
            }
        }
        self.lineno = saved_lineno;
        if argv.is_empty() {
            return None;
        }
        if self.funcs.contains_key(&argv[0]) || crate::builtins::is_builtin(&argv[0]) {
            return None;
        }
        let path = if argv[0].contains('/') {
            argv[0].clone()
        } else {
            self.find_command(&argv[0])?
        };
        let (r, w) = sys::pipe()?;
        let cpath = to_cstring(&path);
        let cargs: Vec<CString> = argv.iter().map(|a| to_cstring(a)).collect();
        let mut pargs: Vec<*const libc::c_char> = cargs.iter().map(|a| a.as_ptr()).collect();
        pargs.push(std::ptr::null());
        let mut reset_buf = [0i32; 72];
        let reset_len = self.fill_reset_sigs(&mut reset_buf);
        let envp = self.cached_envp();
        let pid = match sys::posix_spawn(&cpath, &pargs, envp, &reset_buf[..reset_len], Some((r, w))) {
            Ok(pid) => pid,
            Err(_) => {
                sys::close(r);
                sys::close(w);
                return None;
            }
        };
        sys::close(w);
        let bytes = sys::read_all(r);
        sys::close(r);
        let st = self.wait_pid(pid);
        self.last_subst = Some(st);
        self.last_status = st;
        let mut s = String::from_utf8_lossy(&bytes).into_owned();
        if s.contains('\0') {
            s = s.replace('\0', "");
        }
        let n = s.trim_end_matches('\n').len();
        s.truncate(n);
        Some(Ok(s))
    }

    pub fn wait_pid(&mut self, pid: i32) -> i32 {
        loop {
            let st = match sys::waitpid_status(pid, 0) {
                Some(s) => s,
                None => {
                    if sys::errno() == sys::EINTR {
                        if let Err(_) = self.check_signals() {
                            // propagate interrupt by returning 130
                            return 130;
                        }
                        continue;
                    }
                    return 127;
                }
            };
            return match sys::decode_status(st) {
                WaitStatus::Exited(c) => c,
                WaitStatus::Signaled(s) => 128 + s,
                _ => continue,
            };
        }
    }

    pub fn proc_subst(&mut self, input: bool, cmd: &Cmd) -> Result<String, Flow> {
        let (r, w) = match sys::pipe() {
            Some(p) => p,
            None => return self.fail(format!("pipe: {}", sys::last_error())),
        };
        let pid = match self.fork() {
            Ok(p) => p,
            Err(e) => {
                sys::close(r);
                sys::close(w);
                return Err(e);
            }
        };
        if pid == 0 {
            self.child_setup(false, 0, false);
            if input {
                if r != 1 {
                    sys::close(r);
                }
                if w != 1 {
                    sys::dup2(w, 1);
                    sys::close(w);
                }
            } else {
                if w != 0 {
                    sys::close(w);
                }
                if r != 0 {
                    sys::dup2(r, 0);
                    sys::close(r);
                }
            }
            let s = self.run_child(cmd);
            self.exit_child(s);
        }
        let keep = if input {
            sys::close(w);
            r
        } else {
            sys::close(r);
            w
        };
        self.procsubst_fds.push(keep);
        Ok(format!("/dev/fd/{}", keep))
    }

    // ---------- redirections ----------

    fn heredoc_fd(&mut self, s: &str) -> i32 {
        if s.len() <= 4096 {
            if let Some((r, w)) = sys::pipe() {
                sys::write_fd(w, s.as_bytes());
                sys::close(w);
                return r;
            }
            return -1;
        }
        let dir = self.get("TMPDIR").unwrap_or_else(|| "/tmp".into());
        for n in 0..100 {
            let rand = self.next_random();
            let path = format!("{}/nash-heredoc-{}-{:016x}-{}", dir, sys::getpid(), rand, n);
            let fd = sys::open(&path, libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600);
            if fd >= 0 {
                sys::write_fd(fd, s.as_bytes());
                let _ = std::fs::remove_file(&path);
                unsafe {
                    libc::lseek(fd, 0, libc::SEEK_SET);
                }
                return fd;
            }
        }
        -1
    }

    fn relocate_saved_fd(&mut self, target_fd: i32) {
        if target_fd < 0 {
            return;
        }
        for frame in &mut self.saved_redirs_stack {
            for &mut (_, ref mut saved_fd) in frame.iter_mut() {
                if *saved_fd == target_fd {
                    let moved = sys::save_fd(target_fd);
                    if moved >= 0 {
                        sys::close(target_fd);
                        *saved_fd = moved;
                    }
                }
            }
        }
    }

    fn save_redir_fd(&mut self, fd: i32, save_frame: bool) {
        self.relocate_saved_fd(fd);
        if save_frame {
            let s = sys::save_fd(fd);
            if let Some(frame) = self.saved_redirs_stack.last_mut() {
                frame.push((fd, s));
            } else if s >= 0 {
                sys::close(s);
            }
        }
    }

    pub fn apply_redirs_scoped(&mut self, redirs: &[Redir]) -> Result<bool, Flow> {
        self.saved_redirs_stack.push(Vec::new());
        self.apply_redirs(redirs, true)
    }

    /// Apply redirections. Ok(false) means a redirection failed (already reported).
    pub fn apply_redirs(&mut self, redirs: &[Redir], save_frame: bool) -> Result<bool, Flow> {
        for r in redirs {
            let default_fd = match r.kind {
                RedirKind::In | RedirKind::DupIn | RedirKind::HereStr | RedirKind::HereDoc(_) | RedirKind::RW => 0,
                _ => 1,
            };
            let fd = r.fd.unwrap_or(default_fd);
            let mut both = matches!(r.kind, RedirKind::OutErr | RedirKind::AppendErr);
            let newfd = match &r.kind {
                RedirKind::HereDoc(body) => {
                    let w = body.borrow().clone();
                    let s = self.expand_word_str(&w)?;
                    self.heredoc_fd(&s)
                }
                RedirKind::HereStr => {
                    let mut s = self.expand_word_str(&r.target)?;
                    s.push('\n');
                    self.heredoc_fd(&s)
                }
                RedirKind::DupIn | RedirKind::DupOut => {
                    let t = self.expand_word_str(&r.target)?;
                    if t == "-" {
                        self.save_redir_fd(fd, save_frame);
                        sys::close(fd);
                        continue;
                    }
                    let (digits, move_fd) = match t.strip_suffix('-') {
                        Some(d) => (d, true),
                        None => (t.as_str(), false),
                    };
                    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                        if let Ok(n) = digits.parse::<i32>() {
                            if sys::fcntl_getfd(n) < 0 {
                                sherr!("{}: Bad file descriptor", n);
                                return Ok(false);
                            }
                            self.save_redir_fd(fd, save_frame);
                            if move_fd && n != fd {
                                self.save_redir_fd(n, save_frame);
                            }
                            if n != fd {
                                sys::dup2(n, fd);
                            }
                            if move_fd {
                                sys::close(n);
                            }
                            continue;
                        }
                    }
                    if matches!(r.kind, RedirKind::DupOut) && r.fd.is_none() {
                        both = true;
                        sys::open(&t, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC, 0o666)
                    } else {
                        sherr!("{}: ambiguous redirect", t);
                        return Ok(false);
                    }
                }
                kind => {
                    let t = self.expand_word_str(&r.target)?;
                    if matches!(kind, RedirKind::Out) && self.opts.noclobber {
                        match sys::open_noclobber(&t) {
                            Ok(f) => f,
                            Err(msg) => {
                                sherr!("{}: {}", t, msg);
                                return Ok(false);
                            }
                        }
                    } else {
                        let flags = match kind {
                            RedirKind::In => libc::O_RDONLY,
                            RedirKind::RW => libc::O_RDWR | libc::O_CREAT,
                            RedirKind::Append | RedirKind::AppendErr => libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND,
                            _ => libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                        };
                        let f = sys::open(&t, flags, 0o666);
                        if f < 0 {
                            sherr!("{}: {}", t, sys::last_error());
                            return Ok(false);
                        }
                        f
                    }
                }
            };
            if newfd < 0 {
                sherr!("redirection failed: {}", sys::last_error());
                return Ok(false);
            }
            self.save_redir_fd(fd, save_frame);
            if newfd != fd {
                sys::dup2(newfd, fd);
                sys::close(newfd);
            }
            if both {
                self.save_redir_fd(2, save_frame);
                sys::dup2(fd, 2);
            }
        }
        Ok(true)
    }

    pub fn pop_redirs(&mut self) {
        if let Some(saved) = self.saved_redirs_stack.pop() {
            for (fd, s) in saved.into_iter().rev() {
                if s >= 0 {
                    sys::dup2(s, fd);
                    sys::close(s);
                } else {
                    sys::close(fd);
                }
            }
        }
    }

    // ---------- simple commands ----------

    fn exec_simple(&mut self, sc: &SimpleCmd) -> R {
        let direct = std::mem::take(&mut self.exec_direct);
        self.lineno = sc.line;
        self.check_signals()?;
        let mark = self.procsubst_fds.len();
        let r = self.exec_simple2(sc, direct);
        if self.procsubst_fds.len() > mark {
            for fd in self.procsubst_fds.split_off(mark) {
                sys::close(fd);
            }
            self.reap();
        }
        r
    }

    fn xtrace(&mut self, line: &str) {
        let ps4 = self.get("PS4").unwrap_or_else(|| "+ ".into());
        err!("{}{}\n", ps4, line);
    }

    fn exec_simple2(&mut self, sc: &SimpleCmd, direct: bool) -> R {
        self.last_subst = None;
        if let Some(l) = sc.words.first().and_then(word_literal_str) {
            if DECL.contains(&l) && !self.funcs.contains_key(l) {
                let ok = self.apply_redirs_scoped(&sc.redirs);
                let r = match ok {
                    Ok(true) => self.exec_decl(l, sc),
                    Ok(false) => Ok(1),
                    Err(e) => Err(e),
                };
                self.pop_redirs();
                return r;
            }
        }
        if sc.assigns.is_empty() && sc.redirs.is_empty() && !self.opts.xtrace && sc.words.len() == 1 {
            if let Some(lit) = word_literal_str(&sc.words[0]) {
                if !lit.contains(['{', '*', '?', '[']) && !lit.contains("@(") && !lit.contains("+(") && !lit.contains("!(") {
                    if !self.funcs.contains_key(lit) {
                        if crate::builtins::is_builtin(lit) && lit != "exec" {
                            let one = [lit.to_string()];
                            return self.run_builtin(lit, &one);
                        }
                        if !direct && !self.job_control && !self.opts.autocd && self.scopes.len() == 1 && !crate::builtins::is_builtin(lit) {
                            return self.spawn_external_noargs(lit);
                        }
                    }
                }
            }
        }
        let argv = self.expand_words(&sc.words)?;
        if argv.is_empty() {
            let ok = self.apply_redirs_scoped(&sc.redirs);
            self.pop_redirs();
            if !ok? {
                return Ok(1);
            }
            for a in &sc.assigns {
                self.do_assign(a, false, false)?;
                if self.opts.xtrace {
                    let v = self.get(&a.name).unwrap_or_default();
                    self.xtrace(&format!("{}={}", a.name, shell_quote(&v)));
                }
            }
            return Ok(self.last_subst.unwrap_or(0));
        }
        // Fast path for simple builtin commands without assignments/redirections.
        if sc.assigns.is_empty() && sc.redirs.is_empty() {
            if crate::builtins::is_builtin(&argv[0]) && argv[0] != "exec" && !self.funcs.contains_key(&argv[0]) {
                if self.opts.xtrace {
                    let line = argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ");
                    self.xtrace(&line);
                }
                return self.run_builtin(&argv[0], &argv);
            }
        }
        if self.opts.xtrace {
            let line = argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ");
            self.xtrace(&line);
        }
        if !sc.assigns.is_empty() && sc.assigns.iter().any(|a| a.append) && !argv.is_empty() {
            sherr!("nash: append assignment not allowed as environment prefix");
            return Ok(2);
        }
        self.dispatch(argv, &sc.assigns, &sc.redirs, direct, false)
    }

    /// Run a command given as an argument vector (used by `command`, `defer`, ...).
    pub fn run_argv(&mut self, argv: Vec<String>, skip_funcs: bool) -> R {
        if argv.is_empty() {
            return Ok(0);
        }
        self.dispatch(argv, &[], &[], false, skip_funcs)
    }

    fn with_context(&mut self, assigns: &[Assign], redirs: &[Redir], f: impl FnOnce(&mut Shell) -> R) -> R {
        match self.apply_redirs_scoped(redirs) {
            Ok(true) => {}
            Ok(false) => {
                self.pop_redirs();
                return Ok(1);
            }
            Err(e) => {
                self.pop_redirs();
                return Err(e);
            }
        }
        let pushed = !assigns.is_empty();
        if pushed {
            self.scopes.push(fx_map());
            for a in assigns {
                if let Err(e) = self.do_assign(a, true, false) {
                    self.pop_scope();
                    self.pop_redirs();
                    return Err(e);
                }
                if let Some(v) = self.scopes.last_mut().unwrap().get_mut(&a.name) {
                    v.exported = true;
                }
            }
        }
        let r = f(self);
        if pushed {
            self.pop_scope();
        }
        self.pop_redirs();
        r
    }

    pub fn exec_builtin_argv(&mut self, args: &[String], env: &[(String, String)]) -> R {
        let rest = if args.first().map(|s| s.as_str()) == Some("--") {
            &args[1..]
        } else {
            args
        };
        if rest.is_empty() {
            return Ok(0);
        }
        match self.find_command(&rest[0]) {
            Some(path) => {
                if self.interactive {
                    self.async_rt.quiesce();
                    self.history.flush();
                }
                self.do_exec(&path, rest, env)
            }
            None => {
                sherr!("exec: {}: not found", rest[0]);
                if self.interactive {
                    Ok(127)
                } else {
                    Err(Flow::Exit(127))
                }
            }
        }
    }

    fn dispatch(&mut self, argv: Vec<String>, assigns: &[Assign], redirs: &[Redir], direct: bool, skip_funcs: bool) -> R {
        let name = argv[0].clone();
        if !skip_funcs {
            if let Some(f) = self.funcs.get(&name).cloned() {
                return self.with_context(assigns, redirs, |sh| sh.call_function(&f, &argv[1..]));
            }
        }
        if crate::builtins::is_builtin(&name) {
            if name == "exec" {
                if !self.apply_redirs(redirs, false)? {
                    return Ok(1);
                }
                let env = self.assign_env(assigns)?;
                return self.exec_builtin_argv(&argv[1..], &env);
            }
            return self.with_context(assigns, redirs, |sh| sh.run_builtin(&name, &argv));
        }
        self.run_external(argv, assigns, redirs, direct)
    }

    fn assign_env(&mut self, assigns: &[Assign]) -> Result<Vec<(String, String)>, Flow> {
        let mut env = Vec::new();
        for a in assigns {
            if let AssignVal::Scalar(w) = &a.value {
                let mut v = self.expand_word_str(w)?;
                if a.append {
                    v = self.get(&a.name).unwrap_or_default() + &v;
                }
                env.push((a.name.clone(), v));
            }
        }
        Ok(env)
    }

    fn fill_reset_sigs(&self, buf: &mut [i32; 72]) -> usize {
        let mut n = 0;
        if self.interactive {
            for s in [libc::SIGINT, libc::SIGQUIT, libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU, libc::SIGTERM, libc::SIGWINCH] {
                buf[n] = s;
                n += 1;
            }
        }
        if !self.traps.is_empty() {
            for (&sig, cmd) in &self.traps {
                if sig > 0 && !cmd.is_empty() && n < buf.len() {
                    buf[n] = sig;
                    n += 1;
                }
            }
        }
        n
    }

    fn wait_single(&mut self, pid: i32) -> R {
        loop {
            let st = match sys::waitpid_status(pid, 0) {
                Some(s) => s,
                None => {
                    if sys::errno() == sys::EINTR {
                        self.check_signals()?;
                        continue;
                    }
                    return Ok(127);
                }
            };
            match sys::decode_status(st) {
                WaitStatus::Exited(c) => return Ok(c),
                WaitStatus::Signaled(s) => {
                    if s == libc::SIGINT && self.interactive {
                        err!("\n");
                        self.last_status = 130;
                        return Err(Flow::Interrupt);
                    }
                    if s != libc::SIGINT {
                        let d = sys::sig_description(s);
                        if !d.is_empty() && !self.is_child {
                            err!("{}\n", d);
                        }
                    }
                    return Ok(128 + s);
                }
                _ => continue,
            }
        }
    }

    /// Zero-allocation fast path for spawning a single-word external command (e.g. `/bin/true`)
    /// with no arguments, redirections, job control, or extra environment variables.
    fn spawn_external_noargs(&mut self, name: &str) -> R {
        let mut from_hash = false;
        let path_owned;
        let path: &str = if name.contains('/') {
            name
        } else if let Some(p) = self.hash.get(name) {
            from_hash = true;
            path_owned = p.clone();
            &path_owned
        } else {
            match self.find_command(name) {
                Some(p) => {
                    path_owned = p;
                    &path_owned
                }
                None => return self.command_not_found(&[name.to_string()]),
            }
        };
        let mut reset_buf = [0i32; 72];
        let reset_len = self.fill_reset_sigs(&mut reset_buf);
        let cpath = to_cstring(path);
        let cname = if path == name { None } else { Some(to_cstring(name)) };
        let arg0_ptr = cname.as_ref().unwrap_or(&cpath).as_ptr();
        let pargs = [arg0_ptr, std::ptr::null()];
        let spawn_res = {
            let envp = self.cached_envp();
            sys::posix_spawn(&cpath, &pargs, envp, &reset_buf[..reset_len], None)
        };
        match spawn_res {
            Ok(pid) => self.wait_single(pid),
            Err(e) => {
                if from_hash && (e == libc::ENOENT || e == libc::EACCES) {
                    self.hash.remove(name);
                    return self.run_external(vec![name.to_string()], &[], &[], false);
                }
                if e == libc::ENOEXEC {
                    let cme = to_cstring(&self.self_exe);
                    let cnash = to_cstring("nash");
                    let sargs = [cnash.as_ptr(), cpath.as_ptr(), std::ptr::null()];
                    let envp = self.cached_envp();
                    if let Ok(pid) = sys::posix_spawn(&cme, &sargs, envp, &reset_buf[..reset_len], None) {
                        return self.wait_single(pid);
                    }
                }
                if e == libc::ENOENT && name.contains('/') {
                    return self.command_not_found(&[name.to_string()]);
                }
                if sys::is_dir(path) {
                    sherr!("{}: Is a directory", name);
                    return Ok(126);
                }
                sherr!("{}: {}", name, sys::strerror(e));
                Ok(if e == libc::ENOENT { 127 } else { 126 })
            }
        }
    }

    fn run_external(&mut self, argv: Vec<String>, assigns: &[Assign], redirs: &[Redir], direct: bool) -> R {
        let env = self.assign_env(assigns)?;
        let name = &argv[0];
        // nash: `..`, `...` and directory names act as cd
        if self.opts.autocd && argv.len() == 1 && redirs.is_empty() && !direct {
            if name.len() >= 2 && name.chars().all(|c| c == '.') {
                let target = vec![".."; name.len() - 1].join("/");
                return self.run_builtin("cd", &["cd".to_string(), target]);
            }
            if (name.contains('/') || self.find_command(name).is_none()) && sys::is_dir(name) {
                return self.run_builtin("cd", &["cd".to_string(), name.clone()]);
            }
        }
        let has_custom_path = env.iter().any(|(k, _)| k == "PATH");
        let mut from_hash = false;
        let path = if has_custom_path && !name.contains('/') {
            let p = env.iter().find(|(k, _)| k == "PATH").unwrap().1.as_str();
            if p.is_empty() {
                None
            } else {
                p.split(':').map(|d| format!("{}/{}", if d.is_empty() { "." } else { d }, name)).find(|f| sys::is_executable(f))
            }
        } else if name.contains('/') && !direct && !self.job_control && redirs.is_empty() {
            Some(name.clone())
        } else {
            from_hash = !name.contains('/') && self.hash.contains_key(name);
            self.find_command(name)
        };
        let path = match path {
            Some(p) => p,
            None => {
                let ok = self.apply_redirs_scoped(redirs);
                let r = match ok {
                    Ok(true) => self.command_not_found(&argv),
                    Ok(false) => Ok(1),
                    Err(e) => Err(e),
                };
                self.pop_redirs();
                return r;
            }
        };
        if direct {
            match self.apply_redirs(redirs, false) {
                Ok(true) => {}
                _ => self.exit_child(1),
            }
            self.do_exec(&path, &argv, &env);
        }
        if !self.job_control && redirs.is_empty() {
            let cpath = to_cstring(&path);
            let cargs: Vec<CString> = argv.iter().map(|a| to_cstring(a)).collect();
            let mut pargs: Vec<*const libc::c_char> = cargs.iter().map(|a| a.as_ptr()).collect();
            pargs.push(std::ptr::null());
            let mut reset_buf = [0i32; 72];
            let reset_len = self.fill_reset_sigs(&mut reset_buf);
            let custom_cenv: Vec<CString>;
            let mut custom_penv: Vec<*const libc::c_char>;
            let use_cached = self.scopes.len() == 1 && env.is_empty();
            let spawn_res = if use_cached {
                let envp = self.cached_envp();
                sys::posix_spawn(&cpath, &pargs, envp, &reset_buf[..reset_len], None)
            } else {
                let mut m = self.environ();
                for (k, v) in &env {
                    m.insert(k.clone(), v.clone());
                }
                custom_cenv = m.iter().map(|(k, v)| make_env_cs(k, v)).collect();
                custom_penv = custom_cenv.iter().map(|a| a.as_ptr()).collect();
                custom_penv.push(std::ptr::null());
                sys::posix_spawn(&cpath, &pargs, &custom_penv, &reset_buf[..reset_len], None)
            };
            match spawn_res {
                Ok(pid) => return self.wait_single(pid),
                Err(e) => {
                    if from_hash && (e == libc::ENOENT || e == libc::EACCES) {
                        self.hash.remove(&argv[0]);
                        return self.run_external(argv, assigns, redirs, direct);
                    }
                    if e == libc::ENOEXEC {
                        let cme = to_cstring(&self.self_exe);
                        let mut sargs: Vec<CString> = Vec::with_capacity(argv.len() + 1);
                        sargs.push(to_cstring("nash"));
                        sargs.push(cpath.clone());
                        sargs.extend(argv[1..].iter().map(|a| to_cstring(a)));
                        let mut p: Vec<*const libc::c_char> = sargs.iter().map(|a| a.as_ptr()).collect();
                        p.push(std::ptr::null());
                        let enoexec_res = if use_cached {
                            let envp = self.cached_envp();
                            sys::posix_spawn(&cme, &p, envp, &reset_buf[..reset_len], None)
                        } else {
                            let mut m = self.environ();
                            for (k, v) in &env {
                                m.insert(k.clone(), v.clone());
                            }
                            let ce: Vec<CString> = m.iter().map(|(k, v)| make_env_cs(k, v)).collect();
                            let mut pe: Vec<*const libc::c_char> = ce.iter().map(|a| a.as_ptr()).collect();
                            pe.push(std::ptr::null());
                            sys::posix_spawn(&cme, &p, &pe, &reset_buf[..reset_len], None)
                        };
                        if let Ok(pid) = enoexec_res {
                            return self.wait_single(pid);
                        }
                    }
                    if e == libc::ENOENT && argv[0].contains('/') {
                        return self.command_not_found(&argv);
                    }
                    if sys::is_dir(&path) {
                        sherr!("{}: Is a directory", argv[0]);
                        return Ok(126);
                    }
                    sherr!("{}: {}", argv[0], sys::strerror(e));
                    return Ok(if e == libc::ENOENT { 127 } else { 126 });
                }
            }
        }
        let jc = self.job_control;
        let text = if jc {
            if self.cur_text.is_empty() { argv.join(" ") } else { self.cur_text.clone() }
        } else {
            String::new()
        };
        let pid = self.fork()?;
        if pid == 0 {
            self.child_setup(jc, 0, true);
            match self.apply_redirs(redirs, false) {
                Ok(true) => {}
                _ => sys::_exit(1),
            }
            self.do_exec(&path, &argv, &env);
        }
        if jc {
            let _ = sys::setpgid(pid, pid);
        }
        let sts = self.wait_job(if jc { pid } else { 0 }, vec![pid], &text)?;
        Ok(sts[0])
    }

    fn command_not_found(&mut self, argv: &[String]) -> R {
        if let Some(f) = self.funcs.get("command_not_found_handle").or_else(|| self.funcs.get("command_not_found_handler")).cloned() {
            return self.call_function(&f, argv);
        }
        let name = &argv[0];
        if name.contains('/') {
            sherr!("{}: No such file or directory", name);
            return Ok(127);
        }
        let mut best: Option<(usize, String)> = None;
        if name.chars().count() >= 2 {
            let limit = if name.chars().count() <= 4 { 1 } else { 2 };
            for c in self.command_names() {
                if (c.len() as i64 - name.len() as i64).abs() > limit as i64 {
                    continue;
                }
                let d = edit_distance(name, &c);
                if d <= limit && best.as_ref().map(|(bd, _)| d < *bd).unwrap_or(true) {
                    best = Some((d, c));
                }
            }
        }
        match best {
            Some((_, s)) => sherr!("{}: command not found (did you mean `{}'?)", name, s),
            None => sherr!("{}: command not found", name),
        }
        Ok(127)
    }

    /// Replace the current process with an external program. Never returns.
    pub fn do_exec(&mut self, path: &str, argv: &[String], extra_env: &[(String, String)]) -> ! {
        let c = |s: &str| {
            if !s.as_bytes().contains(&0) {
                CString::new(s).unwrap()
            } else {
                CString::new(s.replace('\0', "")).unwrap()
            }
        };
        let make_env = |k: &str, v: &str| -> CString {
            let mut buf = Vec::with_capacity(k.len() + 1 + v.len());
            for &b in k.as_bytes() {
                if b != 0 {
                    buf.push(b);
                }
            }
            buf.push(b'=');
            for &b in v.as_bytes() {
                if b != 0 {
                    buf.push(b);
                }
            }
            CString::new(buf).unwrap()
        };
        let cpath = c(path);
        let cargs: Vec<CString> = argv.iter().map(|a| c(a)).collect();
        let cenv: Vec<CString> = if self.scopes.len() == 1 && extra_env.is_empty() {
            self.scopes[0]
                .iter()
                .filter_map(|(k, v)| match &v.val {
                    Val::Str(val) if v.exported => Some(make_env(k, val)),
                    Val::Int(n) if v.exported => Some(make_env(k, &n.to_string())),
                    _ => None,
                })
                .collect()
        } else {
            let mut env = self.environ();
            for (k, v) in extra_env {
                env.insert(k.clone(), v.clone());
            }
            env.iter().map(|(k, v)| make_env(k, v)).collect()
        };
        let mut pargs: Vec<*const libc::c_char> = cargs.iter().map(|a| a.as_ptr()).collect();
        pargs.push(std::ptr::null());
        let mut penv: Vec<*const libc::c_char> = cenv.iter().map(|a| a.as_ptr()).collect();
        penv.push(std::ptr::null());
        unsafe {
            libc::execve(cpath.as_ptr(), pargs.as_ptr(), penv.as_ptr());
        }
        let e = sys::errno();
        if e == sys::ENOEXEC {
            // a script without a #! line: run it with nash itself
            let me = c(&self.self_exe);
            let mut sargs: Vec<CString> = vec![c("nash"), c(path)];
            sargs.extend(argv[1..].iter().map(|a| c(a)));
            let mut p: Vec<*const libc::c_char> = sargs.iter().map(|a| a.as_ptr()).collect();
            p.push(std::ptr::null());
            unsafe {
                libc::execve(me.as_ptr(), p.as_ptr(), penv.as_ptr());
            }
        }
        if sys::is_dir(path) {
            sherr!("{}: Is a directory", argv[0]);
            sys::_exit(126)
        }
        sherr!("{}: {}", argv[0], sys::strerror(e));
        sys::_exit(if e == sys::ENOENT { 127 } else { 126 })
    }

    // ---------- functions ----------

    pub fn call_function(&mut self, f: &Rc<Func>, args: &[String]) -> R {
        if self.func_depth >= 2000 {
            sherr!("{}: maximum function nesting level exceeded", f.name);
            return Err(Flow::Abort(1));
        }
        self.scopes.push(fx_map());
        if let Some(params) = &f.params {
            let usage = || {
                let mut u = f.name.clone();
                for p in params {
                    if p.rest {
                        u.push_str(&format!(" [{}...]", p.name));
                    } else if p.default.is_some() {
                        u.push_str(&format!(" [{}]", p.name));
                    } else {
                        u.push_str(&format!(" <{}>", p.name));
                    }
                }
                u
            };
            let has_rest = params.last().map(|p| p.rest).unwrap_or(false);
            let mut problem = None;
            if !has_rest && args.len() > params.len() {
                problem = Some(format!("too many arguments (expected at most {}, got {})", params.len(), args.len()));
            }
            for (i, p) in params.iter().enumerate() {
                if problem.is_some() {
                    break;
                }
                let val = if p.rest {
                    Val::Arr(args.get(i..).unwrap_or(&[]).to_vec())
                } else if let Some(a) = args.get(i) {
                    Val::Str(a.clone())
                } else if let Some(d) = &p.default {
                    match self.expand_word_str(d) {
                        Ok(s) => Val::Str(s),
                        Err(e) => {
                            self.scopes.pop();
                            return Err(e);
                        }
                    }
                } else {
                    problem = Some(format!("missing argument `{}'", p.name));
                    break;
                };
                let _ = self.set_local(&p.name, val);
            }
            if let Some(msg) = problem {
                self.scopes.pop();
                sherr!("{}: {}\nusage: {}", f.name, msg, usage());
                return Ok(2);
            }
        }
        let saved_pos = std::mem::replace(&mut self.pos_params, args.to_vec());
        let saved_loop = std::mem::take(&mut self.loop_depth);
        self.func_depth += 1;
        self.defers.push(Vec::new());
        self.func_names.push(f.name.clone());
        let r = self.run(&f.body);
        let ds = self.defers.pop().unwrap_or_default();
        let mut r = match r {
            Err(Flow::Return(s)) => Ok(s),
            other => other,
        };
        if !ds.is_empty() {
            let st = self.last_status;
            let cond = std::mem::replace(&mut self.cond_depth, 1);
            for d in ds.into_iter().rev() {
                if let Err(Flow::Exit(s)) = self.run_argv(d, false) {
                    r = Err(Flow::Exit(s));
                    break;
                }
            }
            self.cond_depth = cond;
            self.last_status = st;
        }
        self.func_names.pop();
        self.func_depth -= 1;
        self.loop_depth = saved_loop;
        self.pos_params = saved_pos;
        self.pop_scope();
        if let Ok(s) = &r {
            self.last_status = *s;
        }
        r
    }

    // ---------- declarations ----------

    pub fn decl_line(&self, name: &str, v: &Var) -> String {
        let mut flags = String::new();
        match v.val {
            Val::Arr(_) => flags.push('a'),
            Val::Map(_) => flags.push('A'),
            _ => {}
        }
        if v.readonly {
            flags.push('r');
        }
        if v.exported {
            flags.push('x');
        }
        if flags.is_empty() {
            flags.push('-');
        }
        let dq = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('$', "\\$").replace('`', "\\`"));
        match &v.val {
            Val::Unset => format!("declare -{} {}", flags, name),
            Val::Int(i) => format!("declare -{} {}=\"{}\"", flags, name, i),
            Val::Str(s) => format!("declare -{} {}={}", flags, name, dq(s)),
            Val::Arr(a) => format!("declare -{} {}=({})", flags, name, a.iter().enumerate().map(|(i, s)| format!("[{}]={}", i, dq(s))).collect::<Vec<_>>().join(" ")),
            Val::Map(m) => format!("declare -{} {}=({})", flags, name, m.iter().map(|(k, s)| format!("[{}]={}", shell_quote(k), dq(s))).collect::<Vec<_>>().join(" ")),
        }
    }

    pub fn all_vars(&self) -> Vec<(String, Var)> {
        let mut map: std::collections::BTreeMap<String, Var> = std::collections::BTreeMap::new();
        for s in &self.scopes {
            for (k, v) in s {
                map.insert(k.clone(), v.clone());
            }
        }
        map.into_iter().collect()
    }

    /// Names of all visible variables, sorted and without cloning their values.
    /// Used by completion, where only the names matter.
    pub fn var_names(&self) -> Vec<String> {
        let mut set = std::collections::BTreeSet::new();
        for s in &self.scopes {
            for (k, v) in s {
                if !matches!(v.val, Val::Unset) {
                    set.insert(k.clone());
                }
            }
        }
        set.into_iter().collect()
    }

    pub fn exec_decl_argv(&mut self, cmd: &str, args: &[String]) -> R {
        let mut flags = String::new();
        let mut stop_opts = false;
        let mut items: Vec<DeclItem<'_>> = Vec::new();
        for s in args {
            if !stop_opts && items.is_empty() && s.len() > 1 && (s.starts_with('-') || s.starts_with('+')) {
                if s == "--" {
                    stop_opts = true;
                } else if s.starts_with('-') {
                    flags.push_str(&s[1..]);
                }
            } else if let Some(eq) = s.find('=') {
                let (n, v) = (&s[..eq], &s[eq + 1..]);
                match n.strip_suffix('+') {
                    Some(n) => items.push(DeclItem::NV(n.to_string(), v.to_string(), true)),
                    None => items.push(DeclItem::NV(n.to_string(), v.to_string(), false)),
                }
            } else {
                items.push(DeclItem::Name(s.clone()));
            }
        }
        self.exec_decl_items(cmd, &flags, items)
    }

    fn exec_decl(&mut self, cmd: &str, sc: &SimpleCmd) -> R {
        let mut flags = String::new();
        let mut stop_opts = false;
        let mut items: Vec<DeclItem<'_>> = Vec::new();
        for w in &sc.words[1..] {
            if let [WordPart::Assign(a)] = &w[..] {
                items.push(DeclItem::A(a));
                continue;
            }
            for s in self.expand_words(std::slice::from_ref(w))? {
                if !stop_opts && items.is_empty() && s.len() > 1 && (s.starts_with('-') || s.starts_with('+')) {
                    if s == "--" {
                        stop_opts = true;
                    } else if s.starts_with('-') {
                        flags.push_str(&s[1..]);
                    }
                } else if let Some(eq) = s.find('=') {
                    let (n, v) = (&s[..eq], &s[eq + 1..]);
                    match n.strip_suffix('+') {
                        Some(n) => items.push(DeclItem::NV(n.to_string(), v.to_string(), true)),
                        None => items.push(DeclItem::NV(n.to_string(), v.to_string(), false)),
                    }
                } else {
                    items.push(DeclItem::Name(s));
                }
            }
        }
        // Prefix assignments on declaration builtins are scoped to the command invocation
        // rather than leaking permanently into the global environment.
        let _prefix_env = self.assign_env(&sc.assigns)?;
        self.exec_decl_items(cmd, &flags, items)
    }

    fn exec_decl_items(&mut self, cmd: &str, flags: &str, items: Vec<DeclItem<'_>>) -> R {
        if cmd == "local" && self.func_depth == 0 {
            sherr!("local: can only be used in a function");
            return Ok(1);
        }
        let is_local = cmd == "local" || ((cmd == "declare" || cmd == "typeset") && self.func_depth > 0 && !flags.contains('g'));
        let export = cmd == "export" || flags.contains('x');
        let ro = cmd == "readonly" || flags.contains('r');
        let map = flags.contains('A');
        let arr = flags.contains('a');
        if flags.contains('f') || flags.contains('F') {
            let mut names: Vec<String> = items
                .iter()
                .filter_map(|i| match i {
                    DeclItem::Name(n) => Some(n.clone()),
                    _ => None,
                })
                .collect();
            let all = names.is_empty();
            if all {
                names = self.funcs.keys().cloned().collect();
                names.sort();
            }
            let mut status = 0;
            for n in names {
                match self.funcs.get(&n) {
                    Some(f) => {
                        if flags.contains('F') {
                            out!("{}\n", if all { format!("declare -f {}", n) } else { n.clone() });
                        } else {
                            out!("{}\n", f.text);
                        }
                    }
                    None => status = 1,
                }
            }
            return Ok(status);
        }
        if flags.contains('p') || items.is_empty() {
            let names: Vec<String> = items
                .iter()
                .filter_map(|i| match i {
                    DeclItem::Name(n) => Some(n.clone()),
                    _ => None,
                })
                .collect();
            let mut status = 0;
            if names.is_empty() {
                if cmd == "local" {
                    return Ok(0);
                }
                for (n, v) in self.all_vars() {
                    if matches!(v.val, Val::Unset) && !v.exported {
                        continue;
                    }
                    if (cmd == "export" && !v.exported) || (cmd == "readonly" && !v.readonly) {
                        continue;
                    }
                    if flags.contains('x') && !v.exported || flags.contains('r') && !v.readonly || map && !matches!(v.val, Val::Map(_)) || arr && !matches!(v.val, Val::Arr(_)) {
                        continue;
                    }
                    if cmd == "export" {
                        match &v.val {
                            Val::Str(s) => out!("export {}={}\n", n, shell_quote(s)),
                            Val::Int(i) => out!("export {}='{}'\n", n, i),
                            _ => out!("export {}\n", n),
                        };
                    } else {
                        out!("{}\n", self.decl_line(&n, &v));
                    }
                }
            } else {
                for n in names {
                    match self.var(&n) {
                        Some(v) => {
                            out!("{}\n", self.decl_line(&n, v));
                        }
                        None => {
                            sherr!("{}: {}: not found", cmd, n);
                            status = 1;
                        }
                    }
                }
            }
            return Ok(status);
        }
        let unexport = cmd == "export" && flags.contains('n');
        let mut status = 0;
        for item in items {
            let name = match item {
                DeclItem::A(a) => {
                    if cmd == "export" && a.append && matches!(a.value, crate::ast::AssignVal::Array(_)) {
                        sherr!("{}: append to array not allowed with export", cmd);
                        status = 1;
                        continue;
                    }
                    self.do_assign(a, is_local, map)?;
                    a.name.clone()
                }
                DeclItem::NV(n, v, append) => {
                    if !crate::parser::is_name(&n) {
                        sherr!("{}: `{}': not a valid identifier", cmd, n);
                        status = 1;
                        continue;
                    }
                    let v = if append { self.get(&n).unwrap_or_default() + &v } else { v };
                    let r = if is_local { self.set_local(&n, Val::Str(v)) } else { self.set_str(&n, v) };
                    if let Err(e) = r {
                        sherr!("{}: {}", cmd, e);
                        status = 1;
                        continue;
                    }
                    n
                }
                DeclItem::Name(n) => {
                    if !crate::parser::is_name(&n) {
                        sherr!("{}: `{}': not a valid identifier", cmd, n);
                        status = 1;
                        continue;
                    }
                    let empty = if map {
                        Some(Val::Map(Vec::new()))
                    } else if arr {
                        Some(Val::Arr(Vec::new()))
                    } else {
                        None
                    };
                    if is_local {
                        if !self.scopes.last().unwrap().contains_key(&n) {
                            let _ = self.set_local(&n, empty.unwrap_or(Val::Unset));
                        }
                    } else if let Some(e) = empty {
                        let ok = matches!((self.var(&n).map(|v| &v.val), &e), (Some(Val::Map(_)), Val::Map(_)) | (Some(Val::Arr(_)), Val::Arr(_)));
                        if !ok {
                            let _ = self.set(&n, e);
                        }
                    }
                    n
                }
            };
            if unexport {
                if let Some(v) = self.var_mut(&name) {
                    v.exported = false;
                }
                self.env_dirty = true;
            } else if export {
                self.export_var(&name);
            }
            if ro {
                if self.var_mut(&name).is_none() {
                    self.scopes[0].insert(name.clone(), Var { val: Val::Unset, exported: false, readonly: true });
                }
                if let Some(v) = self.var_mut(&name) {
                    v.readonly = true;
                }
            }
        }
        Ok(status)
    }
}

enum DeclItem<'a> {
    A(&'a Assign),
    NV(String, String, bool),
    Name(String),
}

#[inline]
fn to_cstring(s: &str) -> CString {
    if !s.as_bytes().contains(&0) {
        CString::new(s).unwrap()
    } else {
        CString::new(s.replace('\0', "")).unwrap()
    }
}

fn make_env_cs(k: &str, v: &str) -> CString {
    let mut buf = Vec::with_capacity(k.len() + 1 + v.len());
    for &b in k.as_bytes() {
        if b != 0 {
            buf.push(b);
        }
    }
    buf.push(b'=');
    for &b in v.as_bytes() {
        if b != 0 {
            buf.push(b);
        }
    }
    CString::new(buf).unwrap()
}

fn unwrap_simple_cmd(mut cmd: &Cmd) -> Option<&SimpleCmd> {
    loop {
        match cmd {
            Cmd::Simple(sc) => return Some(sc),
            Cmd::List(items) if items.len() == 1 && !items[0].bg => cmd = &items[0].cmd,
            Cmd::Pipeline { cmds, negate: false, timed: false } if cmds.len() == 1 => cmd = &cmds[0],
            Cmd::Group(inner) => cmd = inner,
            _ => return None,
        }
    }
}

fn word_is_pure(w: &Word) -> bool {
    w.iter().all(word_part_is_pure)
}

fn word_part_is_pure(p: &WordPart) -> bool {
    match p {
        WordPart::Lit(_) | WordPart::Quoted(_) | WordPart::Tilde(_) => true,
        WordPart::DQuote(inner) => inner.iter().all(word_part_is_pure),
        WordPart::Arith(ca) => ca.is_pure(),
        // Nested command substitutions may have external side effects; do not run them
        // in the speculative fast path where bailout would re-execute them in a subshell.
        WordPart::CmdSubst(_) => false,
        WordPart::Param(pe) => {
            if pe.name == "RANDOM" {
                return false;
            }
            if let Some(idx) = &pe.index {
                if idx.contains('=') || idx.contains("++") || idx.contains("--") {
                    return false;
                }
            }
            match &pe.op {
                ParamOp::Plain | ParamOp::Length | ParamOp::Keys | ParamOp::Case { .. } | ParamOp::Transform(_) => true,
                ParamOp::Assign(_, _) => false,
                ParamOp::Default(_, w) | ParamOp::Alt(_, w) | ParamOp::Error(_, w) | ParamOp::TrimPrefix(_, w) | ParamOp::TrimSuffix(_, w) => word_is_pure(w),
                ParamOp::Replace { pat, rep, .. } => word_is_pure(pat) && word_is_pure(rep),
                ParamOp::Substr(off, len) => {
                    let ok = |s: &str| !s.contains('=') && !s.contains("++") && !s.contains("--");
                    ok(off) && len.as_deref().map(ok).unwrap_or(true)
                }
            }
        }
        WordPart::ProcSubst(_, _) | WordPart::Assign(_) => false,
    }
}
