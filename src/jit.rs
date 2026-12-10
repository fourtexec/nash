//! Native x86-64 machine-code JIT compiler (and flat-register bytecode VM
//! fallback for non-x86_64 targets) for pure-integer shell arithmetic loops.
//!
//! Zero external dependencies: allocates private anonymous pages via `mmap`,
//! emits native x86-64 instructions, transitions pages to `PROT_READ | PROT_EXEC`
//! (W^X), and releases them via `munmap` on drop.

use crate::arith::{ArithExpr, BinOp, CompiledArith, Num, UnOp};
use crate::ast::{word_literal_str, Cmd, SimpleCmd};
use crate::shell::{Flow, Shell, Val};
use crate::sys;
use std::cell::OnceCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;

/// Maximum distinct integer variables allowed in a single JIT-compiled loop.
const MAX_JIT_VARS: usize = 64;
/// Iterations between atomic signal-pending polls inside native JIT loops.
const SIG_CHECK_INTERVAL: u32 = 65_536;

/// JIT return status codes.
pub const JIT_OK_ZERO: i32 = 0;
pub const JIT_OK_ONE: i32 = 1;
pub const JIT_ERR_DIV0: i32 = 2;
pub const JIT_ERR_NEG_SHIFT: i32 = 3;
pub const JIT_ERR_NEG_EXP: i32 = 4;
pub const JIT_ERR_INTERRUPT: i32 = 5;

/// Lazily populated per-AST-node JIT compilation cache.
/// Cloning shares the same `Rc` so compiled machine code is reused across
/// function calls and freed automatically when the AST node is dropped.
#[derive(Clone, Default)]
pub struct JitSlot(Rc<OnceCell<Option<CompiledLoop>>>);

impl JitSlot {
    pub fn new() -> Self {
        Self(Rc::new(OnceCell::new()))
    }

    pub fn get_or_compile<F>(&self, f: F) -> Option<&CompiledLoop>
    where
        F: FnOnce() -> Option<CompiledLoop>,
    {
        self.0.get_or_init(f).as_ref()
    }
}

impl std::fmt::Debug for JitSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JitSlot")
    }
}

/// Variable metadata for a compiled loop.
#[derive(Clone, Debug)]
struct VarInfo {
    name: String,
    written: bool,
    read_before_write: bool,
}

/// Special shell variables that have dynamic hooks or must stay string-typed.
fn is_special_var(name: &str) -> bool {
    matches!(
        name,
        "RANDOM"
            | "SECONDS"
            | "EPOCHSECONDS"
            | "EPOCHREALTIME"
            | "LINENO"
            | "FUNCNAME"
            | "USER"
            | "IFS"
            | "PATH"
            | "PS1"
            | "RPROMPT"
            | "RPS1"
            | "PWD"
            | "HOME"
            | "LC_ALL"
            | "LC_CTYPE"
            | "LANG"
    )
}

// ---------- High-level Integer IR ----------

#[derive(Clone, Debug)]
enum IrExpr {
    Lit(i64),
    Var(usize),
    Unary(UnOp, Box<IrExpr>),
    Binary(BinOp, Box<IrExpr>, Box<IrExpr>),
    Ternary(Box<IrExpr>, Box<IrExpr>, Box<IrExpr>),
    Comma(Vec<IrExpr>),
    Assign {
        slot: usize,
        op: Option<BinOp>,
        rhs: Box<IrExpr>,
        rhs_pure: bool,
    },
    IncDec {
        slot: usize,
        inc: bool,
        pre: bool,
    },
}

#[derive(Clone, Debug)]
enum IrStmt {
    /// Evaluate expression; update `last_status = if val != 0 { 0 } else { 1 }`.
    Arith(IrExpr),
    /// Set `last_status` directly (`true` / `:` -> 0, `false` -> 1).
    SetStatus(i32),
    /// Sequence of statements.
    Seq(Vec<IrStmt>),
    /// Short-circuit `&&` (`and == true`) or `||` (`and == false`).
    AndOr(Box<IrStmt>, bool, Box<IrStmt>),
    /// Conditional branch: each arm is `(cond_stmt, body_stmt)`.
    If {
        arms: Vec<(IrStmt, IrStmt)>,
        else_: Option<Box<IrStmt>>,
    },
    /// C-style `for ((init; cond; step))` loop.
    CFor {
        init: Option<IrExpr>,
        cond: Option<IrExpr>,
        step: Option<IrExpr>,
        body: Box<IrStmt>,
    },
    /// `while` / `until` loop with statement condition.
    While {
        cond: Box<IrStmt>,
        body: Box<IrStmt>,
        until: bool,
    },
    /// `break N` (level >= 1).
    Break(usize),
    /// `continue N` (level >= 1).
    Continue(usize),
}

const BUILTIN_COLON: u8 = 1 << 0;
const BUILTIN_TRUE: u8 = 1 << 1;
const BUILTIN_FALSE: u8 = 1 << 2;
const BUILTIN_BREAK: u8 = 1 << 3;
const BUILTIN_CONTINUE: u8 = 1 << 4;

struct Lowerer {
    vars: Vec<VarInfo>,
    var_map: HashMap<String, usize>,
    definitely_written: Vec<bool>,
    loop_depth: usize,
    in_while_cond: bool,
    builtins_mask: u8,
}

impl Lowerer {
    fn new() -> Self {
        Self {
            vars: Vec::new(),
            var_map: HashMap::new(),
            definitely_written: Vec::new(),
            loop_depth: 0,
            in_while_cond: false,
            builtins_mask: 0,
        }
    }

    fn intern_var(&mut self, name: &str, is_read: bool, is_write: bool) -> Option<usize> {
        if is_special_var(name) {
            return None;
        }
        let idx = if let Some(&i) = self.var_map.get(name) {
            i
        } else {
            if self.vars.len() >= MAX_JIT_VARS {
                return None;
            }
            let i = self.vars.len();
            self.vars.push(VarInfo {
                name: name.to_string(),
                written: false,
                read_before_write: false,
            });
            self.definitely_written.push(false);
            self.var_map.insert(name.to_string(), i);
            i
        };
        if is_read && !self.definitely_written[idx] {
            self.vars[idx].read_before_write = true;
        }
        if is_write {
            self.vars[idx].written = true;
        }
        Some(idx)
    }

    fn mark_def_written(&mut self, idx: usize) {
        self.definitely_written[idx] = true;
    }

    fn lower_arith(&mut self, ca: &CompiledArith) -> Option<IrExpr> {
        if ca.empty {
            return Some(IrExpr::Lit(0));
        }
        let expr = ca.compiled.as_ref()?;
        self.lower_expr(expr)
    }

    fn lower_expr(&mut self, expr: &ArithExpr) -> Option<IrExpr> {
        match expr {
            ArithExpr::Lit(Num::I(n)) => Some(IrExpr::Lit(*n)),
            ArithExpr::Lit(Num::F(_)) => None,
            ArithExpr::Var(name) => {
                let slot = self.intern_var(name, true, false)?;
                Some(IrExpr::Var(slot))
            }
            ArithExpr::ArrElem(_, _) | ArithExpr::Call(_, _) => None,
            ArithExpr::Unary(op, inner) => {
                let e = self.lower_expr(inner)?;
                if let IrExpr::Lit(v) = e {
                    let folded = match op {
                        UnOp::Neg => v.wrapping_neg(),
                        UnOp::Pos => v,
                        UnOp::BitNot => !v,
                        UnOp::LogNot => (v == 0) as i64,
                    };
                    return Some(IrExpr::Lit(folded));
                }
                Some(IrExpr::Unary(*op, Box::new(e)))
            }
            ArithExpr::Binary(op, l, r) => {
                let le = self.lower_expr(l)?;
                // Short-circuit RHS might not execute, so don't let its writes
                // suppress read_before_write outside.
                let saved = if matches!(op, BinOp::LogAnd | BinOp::LogOr) {
                    Some(self.definitely_written.clone())
                } else {
                    None
                };
                let re = self.lower_expr(r)?;
                if let Some(prev) = saved {
                    self.definitely_written.truncate(prev.len());
                    self.definitely_written.copy_from_slice(&prev);
                    self.definitely_written.resize(self.vars.len(), false);
                }
                if let (IrExpr::Lit(a), IrExpr::Lit(b)) = (&le, &re) {
                    if let Some(folded) = fold_binop(*op, *a, *b) {
                        return Some(IrExpr::Lit(folded));
                    }
                }
                Some(IrExpr::Binary(*op, Box::new(le), Box::new(re)))
            }
            ArithExpr::Ternary(c, a, b) => {
                let ce = self.lower_expr(c)?;
                let saved = self.definitely_written.clone();
                let ae = self.lower_expr(a)?;
                self.definitely_written.truncate(saved.len());
                self.definitely_written.copy_from_slice(&saved);
                self.definitely_written.resize(self.vars.len(), false);
                let be = self.lower_expr(b)?;
                self.definitely_written.truncate(saved.len());
                self.definitely_written.copy_from_slice(&saved);
                self.definitely_written.resize(self.vars.len(), false);
                Some(IrExpr::Ternary(Box::new(ce), Box::new(ae), Box::new(be)))
            }
            ArithExpr::Comma(es) => {
                let mut out = Vec::with_capacity(es.len());
                for e in es {
                    out.push(self.lower_expr(e)?);
                }
                Some(IrExpr::Comma(out))
            }
            ArithExpr::IncDec { name, idx, inc, pre } => {
                if idx.is_some() {
                    return None;
                }
                let slot = self.intern_var(name, true, true)?;
                self.mark_def_written(slot);
                Some(IrExpr::IncDec { slot, inc: *inc, pre: *pre })
            }
            ArithExpr::Assign { name, idx, op, rhs, rhs_pure } => {
                if idx.is_some() {
                    return None;
                }
                if op.is_some() {
                    // Compound assign reads the variable first.
                    let slot = self.intern_var(name, true, true)?;
                    let re = self.lower_expr(rhs)?;
                    self.mark_def_written(slot);
                    Some(IrExpr::Assign {
                        slot,
                        op: *op,
                        rhs: Box::new(re),
                        rhs_pure: *rhs_pure,
                    })
                } else {
                    // Plain assignment evaluates RHS before writing LHS.
                    let re = self.lower_expr(rhs)?;
                    let slot = self.intern_var(name, false, true)?;
                    self.mark_def_written(slot);
                    Some(IrExpr::Assign {
                        slot,
                        op: None,
                        rhs: Box::new(re),
                        rhs_pure: *rhs_pure,
                    })
                }
            }
        }
    }

    fn lower_simple(&mut self, sc: &SimpleCmd) -> Option<IrStmt> {
        if !sc.assigns.is_empty() || !sc.redirs.is_empty() {
            return None;
        }
        let first = sc.words.first().and_then(word_literal_str)?;
        match first {
            ":" if sc.words.len() == 1 => {
                self.builtins_mask |= BUILTIN_COLON;
                Some(IrStmt::SetStatus(0))
            }
            "true" if sc.words.len() == 1 => {
                self.builtins_mask |= BUILTIN_TRUE;
                Some(IrStmt::SetStatus(0))
            }
            "false" if sc.words.len() == 1 => {
                self.builtins_mask |= BUILTIN_FALSE;
                Some(IrStmt::SetStatus(1))
            }
            "break" | "continue" => {
                if self.in_while_cond {
                    return None;
                }
                if sc.words.len() > 2 {
                    return None;
                }
                let n = if let Some(w) = sc.words.get(1) {
                    let s = word_literal_str(w)?;
                    let parsed = s.parse::<usize>().ok()?;
                    if parsed == 0 {
                        return None;
                    }
                    parsed
                } else {
                    1
                };
                if n > self.loop_depth {
                    // Breaks out of an outer non-JIT loop: fall back to interpreter.
                    return None;
                }
                if first == "break" {
                    self.builtins_mask |= BUILTIN_BREAK;
                    Some(IrStmt::Break(n))
                } else {
                    self.builtins_mask |= BUILTIN_CONTINUE;
                    Some(IrStmt::Continue(n))
                }
            }
            _ => None,
        }
    }

    fn lower_cmd(&mut self, cmd: &Cmd) -> Option<IrStmt> {
        match cmd {
            Cmd::Arith(ca) => Some(IrStmt::Arith(self.lower_arith(ca)?)),
            Cmd::Simple(sc) => self.lower_simple(sc),
            Cmd::Group(inner) => self.lower_cmd(inner),
            Cmd::Pipeline { cmds, negate: false, timed: false } if cmds.len() == 1 => {
                self.lower_cmd(&cmds[0])
            }
            Cmd::List(items) => {
                let mut stmts = Vec::with_capacity(items.len());
                for it in items {
                    if it.bg {
                        return None;
                    }
                    stmts.push(self.lower_cmd(&it.cmd)?);
                }
                Some(IrStmt::Seq(stmts))
            }
            Cmd::AndOr(l, and, r) => {
                let ls = self.lower_cmd(l)?;
                let saved = self.definitely_written.clone();
                let rs = self.lower_cmd(r)?;
                self.definitely_written.truncate(saved.len());
                self.definitely_written.copy_from_slice(&saved);
                self.definitely_written.resize(self.vars.len(), false);
                Some(IrStmt::AndOr(Box::new(ls), *and, Box::new(rs)))
            }
            Cmd::If { conds, else_ } => {
                let saved = self.definitely_written.clone();
                let mut arms = Vec::with_capacity(conds.len());
                for (c, b) in conds {
                    let cs = self.lower_cmd(c)?;
                    let bs = self.lower_cmd(b)?;
                    self.definitely_written.truncate(saved.len());
                    self.definitely_written.copy_from_slice(&saved);
                    self.definitely_written.resize(self.vars.len(), false);
                    arms.push((cs, bs));
                }
                let el = match else_ {
                    Some(e) => {
                        let es = self.lower_cmd(e)?;
                        self.definitely_written.truncate(saved.len());
                        self.definitely_written.copy_from_slice(&saved);
                        self.definitely_written.resize(self.vars.len(), false);
                        Some(Box::new(es))
                    }
                    None => None,
                };
                Some(IrStmt::If { arms, else_: el })
            }
            Cmd::CFor { init, cond, step, body, .. } => {
                let init_ir = if init.is_empty() { None } else { Some(self.lower_arith(init)?) };
                let cond_ir = if cond.is_empty() { None } else { Some(self.lower_arith(cond)?) };
                let saved = self.definitely_written.clone();
                self.loop_depth += 1;
                let body_ir = self.lower_cmd(body);
                // Restore pre-body snapshot before lowering step because `continue` can skip body writes.
                self.definitely_written.truncate(saved.len());
                self.definitely_written.copy_from_slice(&saved);
                self.definitely_written.resize(self.vars.len(), false);
                let step_ir = if step.is_empty() { Some(None) } else { self.lower_arith(step).map(Some) };
                self.loop_depth -= 1;
                self.definitely_written.truncate(saved.len());
                self.definitely_written.copy_from_slice(&saved);
                self.definitely_written.resize(self.vars.len(), false);
                Some(IrStmt::CFor {
                    init: init_ir,
                    cond: cond_ir,
                    step: step_ir?,
                    body: Box::new(body_ir?),
                })
            }
            Cmd::While { cond, body, until, .. } => {
                let saved = self.definitely_written.clone();
                self.loop_depth += 1;
                let prev_in_cond = self.in_while_cond;
                self.in_while_cond = true;
                let cond_ir = self.lower_cmd(cond);
                self.in_while_cond = prev_in_cond;
                let body_ir = self.lower_cmd(body);
                self.loop_depth -= 1;
                self.definitely_written.truncate(saved.len());
                self.definitely_written.copy_from_slice(&saved);
                self.definitely_written.resize(self.vars.len(), false);
                Some(IrStmt::While {
                    cond: Box::new(cond_ir?),
                    body: Box::new(body_ir?),
                    until: *until,
                })
            }
            _ => None,
        }
    }
}

fn fold_binop(op: BinOp, x: i64, y: i64) -> Option<i64> {
    Some(match op {
        BinOp::Add => x.wrapping_add(y),
        BinOp::Sub => x.wrapping_sub(y),
        BinOp::Mul => x.wrapping_mul(y),
        BinOp::Div => {
            if y == 0 {
                return None;
            }
            x.wrapping_div(y)
        }
        BinOp::Rem => {
            if y == 0 {
                return None;
            }
            x.wrapping_rem(y)
        }
        BinOp::Pow => {
            if y < 0 {
                return None;
            }
            let mut base = x;
            let mut exp = y as u64;
            let mut acc = 1i64;
            while exp > 0 {
                if exp & 1 != 0 {
                    acc = acc.wrapping_mul(base);
                }
                exp >>= 1;
                if exp > 0 {
                    base = base.wrapping_mul(base);
                }
            }
            acc
        }
        BinOp::Shl => {
            if y < 0 {
                return None;
            }
            if y >= 64 { 0 } else { x.wrapping_shl(y as u32) }
        }
        BinOp::Shr => {
            if y < 0 {
                return None;
            }
            if y >= 64 {
                if x < 0 { -1 } else { 0 }
            } else {
                x.wrapping_shr(y as u32)
            }
        }
        BinOp::BitAnd => x & y,
        BinOp::BitXor => x ^ y,
        BinOp::BitOr => x | y,
        BinOp::Eq => (x == y) as i64,
        BinOp::Ne => (x != y) as i64,
        BinOp::Lt => (x < y) as i64,
        BinOp::Le => (x <= y) as i64,
        BinOp::Gt => (x > y) as i64,
        BinOp::Ge => (x >= y) as i64,
        BinOp::LogAnd => (x != 0 && y != 0) as i64,
        BinOp::LogOr => (x != 0 || y != 0) as i64,
    })
}

// ---------- Native x86-64 Machine Code Backend ----------

#[cfg(all(unix, target_arch = "x86_64"))]
mod x86_64_jit {
    use super::*;

    pub struct NativeCode {
        ptr: *mut u8,
        map_len: usize,
        code_len: usize,
    }

    impl NativeCode {
        fn from_bytes(code: &[u8]) -> Option<Self> {
            if code.is_empty() {
                return None;
            }
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            let page_size = if page > 0 { page as usize } else { 4096 };
            let map_len = (code.len() + page_size - 1) & !(page_size - 1);
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    map_len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if ptr == libc::MAP_FAILED || ptr.is_null() {
                return None;
            }
            unsafe {
                std::ptr::copy_nonoverlapping(code.as_ptr(), ptr as *mut u8, code.len());
                if libc::mprotect(ptr, map_len, libc::PROT_READ | libc::PROT_EXEC) != 0 {
                    libc::munmap(ptr, map_len);
                    return None;
                }
            }
            Some(Self {
                ptr: ptr as *mut u8,
                map_len,
                code_len: code.len(),
            })
        }

        #[inline]
        pub fn exec(&self, slots: &mut [i64], pending: *const AtomicBool, dirty_out: &mut u64) -> i32 {
            type JitFn = unsafe extern "C" fn(*mut i64, *const AtomicBool, *mut u64) -> i32;
            let f: JitFn = unsafe { std::mem::transmute(self.ptr) };
            unsafe { f(slots.as_mut_ptr(), pending, dirty_out as *mut u64) }
        }

        #[allow(dead_code)]
        pub fn byte_len(&self) -> usize {
            self.code_len
        }
    }

    impl Drop for NativeCode {
        fn drop(&mut self) {
            unsafe {
                libc::munmap(self.ptr as *mut libc::c_void, self.map_len);
            }
        }
    }

    struct LoopLabels {
        break_patches: Vec<usize>,
        cont_patches: Vec<usize>,
    }

    struct Emitter {
        code: Vec<u8>,
        div0_patches: Vec<usize>,
        neg_shift_patches: Vec<usize>,
        neg_exp_patches: Vec<usize>,
        interrupt_patches: Vec<usize>,
        loops: Vec<LoopLabels>,
    }

    impl Emitter {
        fn new() -> Self {
            Self {
                code: Vec::with_capacity(256),
                div0_patches: Vec::new(),
                neg_shift_patches: Vec::new(),
                neg_exp_patches: Vec::new(),
                interrupt_patches: Vec::new(),
                loops: Vec::new(),
            }
        }

        #[inline]
        fn emit(&mut self, b: u8) {
            self.code.push(b);
        }

        #[inline]
        fn emit_slice(&mut self, s: &[u8]) {
            self.code.extend_from_slice(s);
        }

        #[inline]
        fn emit_i32(&mut self, v: i32) {
            self.code.extend_from_slice(&v.to_le_bytes());
        }

        #[inline]
        fn emit_i64(&mut self, v: i64) {
            self.code.extend_from_slice(&v.to_le_bytes());
        }

        #[inline]
        fn pos(&self) -> usize {
            self.code.len()
        }

        fn patch_rel32(&mut self, patch_at: usize, target: usize) {
            let rel = (target as isize) - ((patch_at + 4) as isize);
            let bytes = (rel as i32).to_le_bytes();
            self.code[patch_at..patch_at + 4].copy_from_slice(&bytes);
        }

        fn emit_jmp_placeholder(&mut self) -> usize {
            self.emit(0xE9);
            let at = self.pos();
            self.emit_i32(0);
            at
        }

        fn emit_jmp_to(&mut self, target: usize) {
            self.emit(0xE9);
            let at = self.pos();
            self.emit_i32(0);
            self.patch_rel32(at, target);
        }

        /// Emit `jcc rel32` where `cc` is the second opcode byte (`0x84`=jz, `0x85`=jnz, `0x88`=js, `0x8C`=jl, `0x8D`=jge, `0x8E`=jle, `0x8F`=jg).
        fn emit_jcc_placeholder(&mut self, cc: u8) -> usize {
            self.emit(0x0F);
            self.emit(cc);
            let at = self.pos();
            self.emit_i32(0);
            at
        }

        /// Emit ModRM + SIB + disp for `[r12 + slot*8]` with given `reg_field` (0..7).
        fn emit_r12_slot_mem(&mut self, reg_field: u8, slot: usize) {
            let disp = (slot * 8) as i32;
            let rf = (reg_field & 7) << 3;
            if disp == 0 {
                self.emit(rf | 0x04); // mod=00, rm=4 (SIB)
                self.emit(0x24); // SIB: scale=1, index=none, base=r12
            } else if (-128..=127).contains(&disp) {
                self.emit(0x40 | rf | 0x04); // mod=01, rm=4
                self.emit(0x24);
                self.emit(disp as i8 as u8);
            } else {
                self.emit(0x80 | rf | 0x04); // mod=10, rm=4
                self.emit(0x24);
                self.emit_i32(disp);
            }
        }

        fn emit_load_slot(&mut self, slot: usize) {
            // mov rax, [r12 + slot*8]
            self.emit(0x49);
            self.emit(0x8B);
            self.emit_r12_slot_mem(0, slot);
        }

        #[inline]
        fn emit_mark_dirty(&mut self, slot: usize) {
            // bts r15, imm8 (sets bit `slot` in 64-bit dirty bitmask register r15)
            self.emit_slice(&[0x49, 0x0F, 0xBA, 0xEF, slot as u8]);
        }

        fn emit_store_slot(&mut self, slot: usize) {
            // mov [r12 + slot*8], rax
            self.emit(0x49);
            self.emit(0x89);
            self.emit_r12_slot_mem(0, slot);
            self.emit_mark_dirty(slot);
        }

        fn emit_add_slot_imm(&mut self, slot: usize, imm: i32) {
            // add qword ptr [r12 + slot*8], imm
            self.emit(0x49);
            if (-128..=127).contains(&imm) {
                self.emit(0x83);
                self.emit_r12_slot_mem(0, slot);
                self.emit(imm as i8 as u8);
            } else {
                self.emit(0x81);
                self.emit_r12_slot_mem(0, slot);
                self.emit_i32(imm);
            }
            self.emit_mark_dirty(slot);
        }

        fn emit_add_slot_rax(&mut self, slot: usize) {
            // add [r12 + slot*8], rax
            self.emit(0x49);
            self.emit(0x01);
            self.emit_r12_slot_mem(0, slot);
            self.emit_mark_dirty(slot);
        }

        fn emit_sub_slot_rax(&mut self, slot: usize) {
            // sub [r12 + slot*8], rax
            self.emit(0x49);
            self.emit(0x29);
            self.emit_r12_slot_mem(0, slot);
            self.emit_mark_dirty(slot);
        }

        fn emit_mov_rax_imm(&mut self, v: i64) {
            if v == 0 {
                // xor eax, eax
                self.emit_slice(&[0x31, 0xC0]);
            } else if v >= i32::MIN as i64 && v <= i32::MAX as i64 {
                // mov rax, imm32 (sign-extended)
                self.emit_slice(&[0x48, 0xC7, 0xC0]);
                self.emit_i32(v as i32);
            } else {
                // movabs rax, imm64
                self.emit_slice(&[0x48, 0xB8]);
                self.emit_i64(v);
            }
        }

        /// Periodic interrupt poll: decrements `ebx`; every `SIG_CHECK_INTERVAL`
        /// iterations checks `byte ptr [r13 + 0]` (`sys::ANY_PENDING`).
        fn emit_sig_check(&mut self) {
            // dec ebx
            self.emit_slice(&[0xFF, 0xCB]);
            // jnz +16 (skip mov ebx + cmp + jnz rel32 = 5 + 5 + 6 = 16 bytes)
            self.emit_slice(&[0x75, 16]);
            // mov ebx, SIG_CHECK_INTERVAL
            self.emit(0xBB);
            self.emit_i32(SIG_CHECK_INTERVAL as i32);
            // cmp byte ptr [r13 + 0], 0
            self.emit_slice(&[0x41, 0x80, 0x7D, 0x00, 0x00]);
            // jnz err_interrupt
            let p = self.emit_jcc_placeholder(0x85);
            self.interrupt_patches.push(p);
        }

        /// Emit a conditional jump to `target_false` when `expr` evaluates to 0.
        /// Includes fast comparison peepholes (`var < imm`, `var <= var`, etc.)
        /// to avoid materializing boolean `0`/`1` in hot loop conditions!
        fn emit_jump_if_false(&mut self, expr: &IrExpr) -> usize {
            if let IrExpr::Binary(op, l, r) = expr {
                let false_jcc = match op {
                    BinOp::Eq => Some(0x85), // jne
                    BinOp::Ne => Some(0x84), // je
                    BinOp::Lt => Some(0x8D), // jge
                    BinOp::Le => Some(0x8F), // jg
                    BinOp::Gt => Some(0x8E), // jle
                    BinOp::Ge => Some(0x8C), // jl
                    _ => None,
                };
                if let Some(jcc) = false_jcc {
                    // Peephole: `Var(s) <op> Lit(i32)`
                    if let (IrExpr::Var(s), IrExpr::Lit(v)) = (l.as_ref(), r.as_ref()) {
                        if *v >= i32::MIN as i64 && *v <= i32::MAX as i64 {
                            // cmp qword ptr [r12 + s*8], imm32
                            self.emit(0x49);
                            let vi = *v as i32;
                            if (-128..=127).contains(&vi) {
                                self.emit(0x83);
                                self.emit_r12_slot_mem(7, *s);
                                self.emit(vi as i8 as u8);
                            } else {
                                self.emit(0x81);
                                self.emit_r12_slot_mem(7, *s);
                                self.emit_i32(vi);
                            }
                            return self.emit_jcc_placeholder(jcc);
                        }
                    }
                    // Peephole: `Var(s) <op> Var(t)`
                    if let (IrExpr::Var(s), IrExpr::Var(t)) = (l.as_ref(), r.as_ref()) {
                        // mov rax, [r12 + t*8]; cmp [r12 + s*8], rax
                        self.emit_load_slot(*t);
                        self.emit(0x49);
                        self.emit(0x39);
                        self.emit_r12_slot_mem(0, *s);
                        return self.emit_jcc_placeholder(jcc);
                    }
                }
            }
            self.emit_expr(expr);
            // test rax, rax; jz false_target
            self.emit_slice(&[0x48, 0x85, 0xC0]);
            self.emit_jcc_placeholder(0x84)
        }

        /// Emit expression for side effects only (result discarded, e.g., `step` in `for`).
        fn emit_expr_discard(&mut self, expr: &IrExpr) {
            match expr {
                IrExpr::IncDec { slot, inc, .. } => {
                    self.emit_add_slot_imm(*slot, if *inc { 1 } else { -1 });
                    return;
                }
                IrExpr::Assign { slot, op: Some(BinOp::Add), rhs, rhs_pure: true } => {
                    if let IrExpr::Lit(v) = rhs.as_ref() {
                        if *v >= i32::MIN as i64 && *v <= i32::MAX as i64 {
                            self.emit_add_slot_imm(*slot, *v as i32);
                            return;
                        }
                    }
                    self.emit_expr(rhs);
                    self.emit_add_slot_rax(*slot);
                    return;
                }
                IrExpr::Assign { slot, op: Some(BinOp::Sub), rhs, rhs_pure: true } => {
                    if let IrExpr::Lit(v) = rhs.as_ref() {
                        if let Some(neg) = v.checked_neg() {
                            if neg >= i32::MIN as i64 && neg <= i32::MAX as i64 {
                                self.emit_add_slot_imm(*slot, neg as i32);
                                return;
                            }
                        }
                    }
                    self.emit_expr(rhs);
                    self.emit_sub_slot_rax(*slot);
                    return;
                }
                IrExpr::Comma(es) => {
                    for e in es {
                        self.emit_expr_discard(e);
                    }
                    return;
                }
                _ => {}
            }
            self.emit_expr(expr);
        }

        fn emit_binop_rax_rcx(&mut self, op: BinOp) {
            match op {
                BinOp::Add => self.emit_slice(&[0x48, 0x01, 0xC8]), // add rax, rcx
                BinOp::Sub => self.emit_slice(&[0x48, 0x29, 0xC8]), // sub rax, rcx
                BinOp::Mul => self.emit_slice(&[0x48, 0x0F, 0xAF, 0xC1]), // imul rax, rcx
                BinOp::BitAnd => self.emit_slice(&[0x48, 0x21, 0xC8]), // and rax, rcx
                BinOp::BitOr => self.emit_slice(&[0x48, 0x09, 0xC8]), // or rax, rcx
                BinOp::BitXor => self.emit_slice(&[0x48, 0x31, 0xC8]), // xor rax, rcx
                BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                    // cmp rax, rcx
                    self.emit_slice(&[0x48, 0x39, 0xC8]);
                    let setcc = match op {
                        BinOp::Eq => 0x94,
                        BinOp::Ne => 0x95,
                        BinOp::Lt => 0x9C,
                        BinOp::Le => 0x9E,
                        BinOp::Gt => 0x9F,
                        BinOp::Ge => 0x9D,
                        _ => unreachable!(),
                    };
                    // setcc al; movzx rax, al
                    self.emit_slice(&[0x0F, setcc, 0xC0, 0x48, 0x0F, 0xB6, 0xC0]);
                }
                BinOp::Div | BinOp::Rem => {
                    // test rcx, rcx; jz err_div0
                    self.emit_slice(&[0x48, 0x85, 0xC9]);
                    let p_div0 = self.emit_jcc_placeholder(0x84);
                    self.div0_patches.push(p_div0);

                    // Guard i64::MIN / -1 (avoid hardware #DE SIGFPE)
                    // cmp rcx, -1; jne do_div
                    self.emit_slice(&[0x48, 0x83, 0xF9, 0xFF]);
                    let j_not_m1 = self.emit_jcc_placeholder(0x85);
                    // movabs rdx, i64::MIN
                    self.emit_slice(&[0x48, 0xBA]);
                    self.emit_i64(i64::MIN);
                    // cmp rax, rdx; jne do_div
                    self.emit_slice(&[0x48, 0x39, 0xD0]);
                    let j_not_min = self.emit_jcc_placeholder(0x85);
                    if op == BinOp::Rem {
                        // xor eax, eax
                        self.emit_slice(&[0x31, 0xC0]);
                    }
                    let j_done = self.emit_jmp_placeholder();

                    let do_div = self.pos();
                    self.patch_rel32(j_not_m1, do_div);
                    self.patch_rel32(j_not_min, do_div);
                    // cqo; idiv rcx
                    self.emit_slice(&[0x48, 0x99, 0x48, 0xF7, 0xF9]);
                    if op == BinOp::Rem {
                        // mov rax, rdx
                        self.emit_slice(&[0x48, 0x89, 0xD0]);
                    }
                    let done = self.pos();
                    self.patch_rel32(j_done, done);
                }
                BinOp::Shl | BinOp::Shr => {
                    // test rcx, rcx; js err_neg_shift
                    self.emit_slice(&[0x48, 0x85, 0xC9]);
                    let p_neg = self.emit_jcc_placeholder(0x88);
                    self.neg_shift_patches.push(p_neg);
                    // cmp rcx, 64; jb normal
                    self.emit_slice(&[0x48, 0x83, 0xF9, 64]);
                    let j_norm = self.emit_jcc_placeholder(0x82);
                    if op == BinOp::Shl {
                        // xor eax, eax
                        self.emit_slice(&[0x31, 0xC0]);
                    } else {
                        // sar rax, 63
                        self.emit_slice(&[0x48, 0xC1, 0xF8, 63]);
                    }
                    let j_done = self.emit_jmp_placeholder();
                    let norm = self.pos();
                    self.patch_rel32(j_norm, norm);
                    if op == BinOp::Shl {
                        // shl rax, cl
                        self.emit_slice(&[0x48, 0xD3, 0xE0]);
                    } else {
                        // sar rax, cl
                        self.emit_slice(&[0x48, 0xD3, 0xF8]);
                    }
                    let done = self.pos();
                    self.patch_rel32(j_done, done);
                }
                BinOp::Pow => {
                    // test rcx, rcx; js err_neg_exp
                    self.emit_slice(&[0x48, 0x85, 0xC9]);
                    let p_neg = self.emit_jcc_placeholder(0x88);
                    self.neg_exp_patches.push(p_neg);
                    // mov edx, 1
                    self.emit_slice(&[0xBA, 0x01, 0x00, 0x00, 0x00]);
                    let loop_top = self.pos();
                    // test rcx, rcx; jz loop_end
                    self.emit_slice(&[0x48, 0x85, 0xC9]);
                    let j_end = self.emit_jcc_placeholder(0x84);
                    // test cl, 1; jz skip_mul
                    self.emit_slice(&[0xF6, 0xC1, 0x01]);
                    let j_skip = self.emit_jcc_placeholder(0x84);
                    // imul rdx, rax
                    self.emit_slice(&[0x48, 0x0F, 0xAF, 0xD0]);
                    let skip_mul = self.pos();
                    self.patch_rel32(j_skip, skip_mul);
                    // shr rcx, 1
                    self.emit_slice(&[0x48, 0xD1, 0xE9]);
                    // imul rax, rax
                    self.emit_slice(&[0x48, 0x0F, 0xAF, 0xC0]);
                    self.emit_jmp_to(loop_top);
                    let loop_end = self.pos();
                    self.patch_rel32(j_end, loop_end);
                    // mov rax, rdx
                    self.emit_slice(&[0x48, 0x89, 0xD0]);
                }
                BinOp::LogAnd | BinOp::LogOr => unreachable!(),
            }
        }

        fn emit_expr(&mut self, expr: &IrExpr) {
            match expr {
                IrExpr::Lit(v) => self.emit_mov_rax_imm(*v),
                IrExpr::Var(slot) => self.emit_load_slot(*slot),
                IrExpr::Unary(op, inner) => {
                    self.emit_expr(inner);
                    match op {
                        UnOp::Pos => {}
                        UnOp::Neg => self.emit_slice(&[0x48, 0xF7, 0xD8]), // neg rax
                        UnOp::BitNot => self.emit_slice(&[0x48, 0xF7, 0xD0]), // not rax
                        UnOp::LogNot => {
                            // test rax, rax; setz al; movzx rax, al
                            self.emit_slice(&[0x48, 0x85, 0xC0, 0x0F, 0x94, 0xC0, 0x48, 0x0F, 0xB6, 0xC0]);
                        }
                    }
                }
                IrExpr::Binary(BinOp::LogAnd, l, r) => {
                    self.emit_expr(l);
                    // test rax, rax; jz done (rax already 0)
                    self.emit_slice(&[0x48, 0x85, 0xC0]);
                    let j_false = self.emit_jcc_placeholder(0x84);
                    self.emit_expr(r);
                    // test rax, rax; setnz al; movzx rax, al
                    self.emit_slice(&[0x48, 0x85, 0xC0, 0x0F, 0x95, 0xC0, 0x48, 0x0F, 0xB6, 0xC0]);
                    let done = self.pos();
                    self.patch_rel32(j_false, done);
                }
                IrExpr::Binary(BinOp::LogOr, l, r) => {
                    self.emit_expr(l);
                    // test rax, rax; jz eval_r
                    self.emit_slice(&[0x48, 0x85, 0xC0]);
                    let j_rhs = self.emit_jcc_placeholder(0x84);
                    // mov eax, 1; jmp done
                    self.emit_slice(&[0xB8, 0x01, 0x00, 0x00, 0x00]);
                    let j_done = self.emit_jmp_placeholder();
                    let eval_r = self.pos();
                    self.patch_rel32(j_rhs, eval_r);
                    self.emit_expr(r);
                    // test rax, rax; setnz al; movzx rax, al
                    self.emit_slice(&[0x48, 0x85, 0xC0, 0x0F, 0x95, 0xC0, 0x48, 0x0F, 0xB6, 0xC0]);
                    let done = self.pos();
                    self.patch_rel32(j_done, done);
                }
                IrExpr::Binary(op, l, r) => {
                    // Peephole: `expr + imm32` / `expr - imm32` without touching stack
                    if let IrExpr::Lit(v) = r.as_ref() {
                        if *v >= i32::MIN as i64 && *v <= i32::MAX as i64 {
                            let vi = *v as i32;
                            match op {
                                BinOp::Add => {
                                    self.emit_expr(l);
                                    if (-128..=127).contains(&vi) {
                                        self.emit_slice(&[0x48, 0x83, 0xC0, vi as i8 as u8]);
                                    } else {
                                        self.emit_slice(&[0x48, 0x05]);
                                        self.emit_i32(vi);
                                    }
                                    return;
                                }
                                BinOp::Sub => {
                                    self.emit_expr(l);
                                    if (-128..=127).contains(&vi) {
                                        self.emit_slice(&[0x48, 0x83, 0xE8, vi as i8 as u8]);
                                    } else {
                                        self.emit_slice(&[0x48, 0x2D]);
                                        self.emit_i32(vi);
                                    }
                                    return;
                                }
                                BinOp::BitAnd => {
                                    self.emit_expr(l);
                                    if (-128..=127).contains(&vi) {
                                        self.emit_slice(&[0x48, 0x83, 0xE0, vi as i8 as u8]);
                                    } else {
                                        self.emit_slice(&[0x48, 0x25]);
                                        self.emit_i32(vi);
                                    }
                                    return;
                                }
                                _ => {}
                            }
                        }
                    }
                    // General path: evaluate LHS, push rax, evaluate RHS -> rcx, pop rax
                    self.emit_expr(l);
                    self.emit(0x50); // push rax
                    self.emit_expr(r);
                    self.emit_slice(&[0x48, 0x89, 0xC1]); // mov rcx, rax
                    self.emit(0x58); // pop rax
                    self.emit_binop_rax_rcx(*op);
                }
                IrExpr::Ternary(c, a, b) => {
                    let j_false = self.emit_jump_if_false(c);
                    self.emit_expr(a);
                    let j_done = self.emit_jmp_placeholder();
                    let else_pos = self.pos();
                    self.patch_rel32(j_false, else_pos);
                    self.emit_expr(b);
                    let done = self.pos();
                    self.patch_rel32(j_done, done);
                }
                IrExpr::Comma(es) => {
                    if es.is_empty() {
                        self.emit_mov_rax_imm(0);
                    } else {
                        for e in &es[..es.len() - 1] {
                            self.emit_expr_discard(e);
                        }
                        self.emit_expr(&es[es.len() - 1]);
                    }
                }
                IrExpr::IncDec { slot, inc, pre } => {
                    self.emit_load_slot(*slot);
                    if *pre {
                        if *inc {
                            self.emit_slice(&[0x48, 0x83, 0xC0, 1]); // add rax, 1
                        } else {
                            self.emit_slice(&[0x48, 0x83, 0xE8, 1]); // sub rax, 1
                        }
                        self.emit_store_slot(*slot);
                    } else {
                        // mov rcx, rax; add/sub rcx, 1; mov [slot], rcx (rax keeps old value)
                        self.emit_slice(&[0x48, 0x89, 0xC1]);
                        if *inc {
                            self.emit_slice(&[0x48, 0x83, 0xC1, 1]);
                        } else {
                            self.emit_slice(&[0x48, 0x83, 0xE9, 1]);
                        }
                        // mov [r12 + slot*8], rcx
                        self.emit(0x49);
                        self.emit(0x89);
                        self.emit_r12_slot_mem(1, *slot);
                        self.emit_mark_dirty(*slot);
                    }
                }
                IrExpr::Assign { slot, op, rhs, rhs_pure } => match op {
                    None => {
                        self.emit_expr(rhs);
                        self.emit_store_slot(*slot);
                    }
                    Some(bop) => {
                        if *rhs_pure {
                            self.emit_expr(rhs);
                            self.emit_slice(&[0x48, 0x89, 0xC1]); // mov rcx, rax
                            self.emit_load_slot(*slot);
                            self.emit_binop_rax_rcx(*bop);
                            self.emit_store_slot(*slot);
                        } else {
                            // Evaluate LHS first (e.g. `x += (x = 5)` -> 1 + 5 = 6)
                            self.emit_load_slot(*slot);
                            self.emit(0x50); // push rax
                            self.emit_expr(rhs);
                            self.emit_slice(&[0x48, 0x89, 0xC1]); // mov rcx, rax
                            self.emit(0x58); // pop rax
                            self.emit_binop_rax_rcx(*bop);
                            self.emit_store_slot(*slot);
                        }
                    }
                },
            }
        }

        fn emit_stmt(&mut self, stmt: &IrStmt) {
            match stmt {
                IrStmt::Arith(e) => {
                    self.emit_expr(e);
                    // r14d = (rax == 0) ? 1 : 0
                    self.emit_slice(&[
                        0x48, 0x85, 0xC0, // test rax, rax
                        0x41, 0x0F, 0x94, 0xC6, // setz r14b
                        0x45, 0x0F, 0xB6, 0xF6, // movzx r14d, r14b
                    ]);
                }
                IrStmt::SetStatus(st) => {
                    if *st == 0 {
                        // xor r14d, r14d
                        self.emit_slice(&[0x45, 0x31, 0xF6]);
                    } else {
                        // mov r14d, 1
                        self.emit_slice(&[0x41, 0xBE, 0x01, 0x00, 0x00, 0x00]);
                    }
                }
                IrStmt::Seq(stmts) => {
                    if stmts.is_empty() {
                        // xor r14d, r14d
                        self.emit_slice(&[0x45, 0x31, 0xF6]);
                        return;
                    }
                    for s in stmts {
                        self.emit_stmt(s);
                    }
                }
                IrStmt::AndOr(l, and, r) => {
                    self.emit_stmt(l);
                    // test r14d, r14d
                    self.emit_slice(&[0x45, 0x85, 0xF6]);
                    // If `&&`: skip r when r14d != 0 (jnz). If `||`: skip r when r14d == 0 (jz).
                    let j_skip = self.emit_jcc_placeholder(if *and { 0x85 } else { 0x84 });
                    self.emit_stmt(r);
                    let done = self.pos();
                    self.patch_rel32(j_skip, done);
                }
                IrStmt::If { arms, else_ } => {
                    let mut end_patches = Vec::new();
                    for (cond, body) in arms {
                        let j_next = if let IrStmt::Arith(ce) = cond {
                            self.emit_jump_if_false(ce)
                        } else {
                            self.emit_stmt(cond);
                            // test r14d, r14d; jnz next
                            self.emit_slice(&[0x45, 0x85, 0xF6]);
                            self.emit_jcc_placeholder(0x85)
                        };
                        self.emit_stmt(body);
                        end_patches.push(self.emit_jmp_placeholder());
                        let next = self.pos();
                        self.patch_rel32(j_next, next);
                    }
                    if let Some(el) = else_ {
                        self.emit_stmt(el);
                    } else {
                        // No branch matched: shell `if` returns 0
                        self.emit_slice(&[0x45, 0x31, 0xF6]);
                    }
                    let end = self.pos();
                    for p in end_patches {
                        self.patch_rel32(p, end);
                    }
                }
                IrStmt::CFor { init, cond, step, body } => {
                    if let Some(init_e) = init {
                        self.emit_expr_discard(init_e);
                    }
                    // Loop exit status defaults to 0 if body executes 0 times
                    self.emit_slice(&[0x45, 0x31, 0xF6]);
                    self.loops.push(LoopLabels {
                        break_patches: Vec::new(),
                        cont_patches: Vec::new(),
                    });

                    let loop_head = self.pos();
                    self.emit_sig_check();
                    let j_exit = cond.as_ref().map(|c| self.emit_jump_if_false(c));

                    self.emit_stmt(body);

                    let cont_target = self.pos();
                    if let Some(step_e) = step {
                        self.emit_expr_discard(step_e);
                    }
                    self.emit_jmp_to(loop_head);

                    let loop_end = self.pos();
                    if let Some(je) = j_exit {
                        self.patch_rel32(je, loop_end);
                    }
                    let labels = self.loops.pop().unwrap();
                    for p in labels.cont_patches {
                        self.patch_rel32(p, cont_target);
                    }
                    for p in labels.break_patches {
                        self.patch_rel32(p, loop_end);
                    }
                }
                IrStmt::While { cond, body, until } => {
                    // Loop exit status defaults to 0 if body executes 0 times
                    self.emit_slice(&[0x45, 0x31, 0xF6]);
                    self.loops.push(LoopLabels {
                        break_patches: Vec::new(),
                        cont_patches: Vec::new(),
                    });

                    let loop_head = self.pos();
                    self.emit_sig_check();

                    // Save previous body status (`r14d`) across condition evaluation
                    // because if the condition exits the loop, the loop's status is
                    // the last body status (not the failing condition status!).
                    let j_exit = if let IrStmt::Arith(ce) = cond.as_ref() {
                        if !*until {
                            self.emit_jump_if_false(ce)
                        } else {
                            self.emit_expr(ce);
                            self.emit_slice(&[0x48, 0x85, 0xC0]);
                            self.emit_jcc_placeholder(0x85) // jnz exit (until succeeds)
                        }
                    } else {
                        // push r14
                        self.emit_slice(&[0x41, 0x56]);
                        self.emit_stmt(cond);
                        // mov eax, r14d; pop r14; test eax, eax
                        self.emit_slice(&[0x44, 0x89, 0xF0, 0x41, 0x5E, 0x85, 0xC0]);
                        // while: exit if status != 0 (jnz). until: exit if status == 0 (jz).
                        self.emit_jcc_placeholder(if *until { 0x84 } else { 0x85 })
                    };

                    self.emit_stmt(body);
                    self.emit_jmp_to(loop_head);

                    let loop_end = self.pos();
                    self.patch_rel32(j_exit, loop_end);
                    let labels = self.loops.pop().unwrap();
                    for p in labels.cont_patches {
                        self.patch_rel32(p, loop_head);
                    }
                    for p in labels.break_patches {
                        self.patch_rel32(p, loop_end);
                    }
                }
                IrStmt::Break(n) => {
                    // xor r14d, r14d (POSIX: break exits with status 0)
                    self.emit_slice(&[0x45, 0x31, 0xF6]);
                    let target_idx = self.loops.len() - *n;
                    let p = self.emit_jmp_placeholder();
                    self.loops[target_idx].break_patches.push(p);
                }
                IrStmt::Continue(n) => {
                    // xor r14d, r14d (POSIX: continue exits with status 0)
                    self.emit_slice(&[0x45, 0x31, 0xF6]);
                    let target_idx = self.loops.len() - *n;
                    let p = self.emit_jmp_placeholder();
                    self.loops[target_idx].cont_patches.push(p);
                }
            }
        }

        fn finish(mut self, root: &IrStmt) -> Option<NativeCode> {
            // Prologue: save callee-saved registers, stash dirty_out (`rdx`), and anchor `rbp = rsp`
            self.emit_slice(&[
                0x55, // push rbp
                0x53, // push rbx
                0x41, 0x54, // push r12
                0x41, 0x55, // push r13
                0x41, 0x56, // push r14
                0x41, 0x57, // push r15
                0x52, // push rdx (dirty_out)
                0x48, 0x89, 0xE5, // mov rbp, rsp
                0x49, 0x89, 0xFC, // mov r12, rdi (slots)
                0x49, 0x89, 0xF5, // mov r13, rsi (pending)
                0x45, 0x31, 0xF6, // xor r14d, r14d (last_status = 0)
                0x45, 0x31, 0xFF, // xor r15d, r15d (dirty_mask = 0)
            ]);
            self.emit(0xBB);
            self.emit_i32(SIG_CHECK_INTERVAL as i32);

            self.emit_stmt(root);

            // Normal epilogue: eax = r14d
            self.emit_slice(&[0x44, 0x89, 0xF0]); // mov eax, r14d
            let epilogue_ret = self.pos();
            self.emit_slice(&[
                0x48, 0x89, 0xEC, // mov rsp, rbp
                0x5A, // pop rdx (dirty_out)
                0x4C, 0x89, 0x3A, // mov [rdx], r15
                0x41, 0x5F, // pop r15
                0x41, 0x5E, // pop r14
                0x41, 0x5D, // pop r13
                0x41, 0x5C, // pop r12
                0x5B, // pop rbx
                0x5D, // pop rbp
                0xC3, // ret
            ]);

            // Error epilogues
            if !self.div0_patches.is_empty() {
                let target = self.pos();
                for p in std::mem::take(&mut self.div0_patches) {
                    self.patch_rel32(p, target);
                }
                self.emit(0xB8);
                self.emit_i32(JIT_ERR_DIV0);
                self.emit_jmp_to(epilogue_ret);
            }
            if !self.neg_shift_patches.is_empty() {
                let target = self.pos();
                for p in std::mem::take(&mut self.neg_shift_patches) {
                    self.patch_rel32(p, target);
                }
                self.emit(0xB8);
                self.emit_i32(JIT_ERR_NEG_SHIFT);
                self.emit_jmp_to(epilogue_ret);
            }
            if !self.neg_exp_patches.is_empty() {
                let target = self.pos();
                for p in std::mem::take(&mut self.neg_exp_patches) {
                    self.patch_rel32(p, target);
                }
                self.emit(0xB8);
                self.emit_i32(JIT_ERR_NEG_EXP);
                self.emit_jmp_to(epilogue_ret);
            }
            if !self.interrupt_patches.is_empty() {
                let target = self.pos();
                for p in std::mem::take(&mut self.interrupt_patches) {
                    self.patch_rel32(p, target);
                }
                self.emit(0xB8);
                self.emit_i32(JIT_ERR_INTERRUPT);
                self.emit_jmp_to(epilogue_ret);
            }

            NativeCode::from_bytes(&self.code)
        }
    }

    pub fn compile_native(root: &IrStmt) -> Option<NativeCode> {
        Emitter::new().finish(root)
    }
}

// ---------- Flat-Register Bytecode VM (portable fallback & parity target) ----------

#[allow(dead_code)]
mod bytecode_vm {
    use super::*;
    use std::sync::atomic::Ordering;

    #[derive(Clone, Debug)]
    pub struct BytecodeProgram {
        root: IrStmt,
    }

    enum ExecCtrl {
        Next,
        Break(usize),
        Continue(usize),
        Err(i32),
    }

    impl BytecodeProgram {
        pub fn compile(root: IrStmt) -> Self {
            Self { root }
        }

        pub fn exec(&self, slots: &mut [i64], pending: &AtomicBool, dirty_out: &mut u64) -> i32 {
            let mut status = 0i32;
            let mut ticks = SIG_CHECK_INTERVAL;
            *dirty_out = 0;
            match Self::run_stmt(&self.root, slots, pending, dirty_out, &mut status, &mut ticks) {
                ExecCtrl::Next => status,
                ExecCtrl::Err(code) => code,
                ExecCtrl::Break(_) | ExecCtrl::Continue(_) => status,
            }
        }

        fn eval_expr(expr: &IrExpr, slots: &mut [i64], dirty: &mut u64) -> Result<i64, i32> {
            match expr {
                IrExpr::Lit(v) => Ok(*v),
                IrExpr::Var(s) => Ok(slots[*s]),
                IrExpr::Unary(op, inner) => {
                    let v = Self::eval_expr(inner, slots, dirty)?;
                    Ok(match op {
                        UnOp::Pos => v,
                        UnOp::Neg => v.wrapping_neg(),
                        UnOp::BitNot => !v,
                        UnOp::LogNot => (v == 0) as i64,
                    })
                }
                IrExpr::Binary(BinOp::LogAnd, l, r) => {
                    if Self::eval_expr(l, slots, dirty)? == 0 {
                        Ok(0)
                    } else {
                        Ok((Self::eval_expr(r, slots, dirty)? != 0) as i64)
                    }
                }
                IrExpr::Binary(BinOp::LogOr, l, r) => {
                    if Self::eval_expr(l, slots, dirty)? != 0 {
                        Ok(1)
                    } else {
                        Ok((Self::eval_expr(r, slots, dirty)? != 0) as i64)
                    }
                }
                IrExpr::Binary(op, l, r) => {
                    let a = Self::eval_expr(l, slots, dirty)?;
                    let b = Self::eval_expr(r, slots, dirty)?;
                    Self::apply_binop(*op, a, b)
                }
                IrExpr::Ternary(c, a, b) => {
                    if Self::eval_expr(c, slots, dirty)? != 0 {
                        Self::eval_expr(a, slots, dirty)
                    } else {
                        Self::eval_expr(b, slots, dirty)
                    }
                }
                IrExpr::Comma(es) => {
                    let mut v = 0;
                    for e in es {
                        v = Self::eval_expr(e, slots, dirty)?;
                    }
                    Ok(v)
                }
                IrExpr::IncDec { slot, inc, pre } => {
                    let old = slots[*slot];
                    let new = if *inc { old.wrapping_add(1) } else { old.wrapping_sub(1) };
                    slots[*slot] = new;
                    *dirty |= 1u64 << *slot;
                    Ok(if *pre { new } else { old })
                }
                IrExpr::Assign { slot, op, rhs, rhs_pure } => match op {
                    None => {
                        let rv = Self::eval_expr(rhs, slots, dirty)?;
                        slots[*slot] = rv;
                        *dirty |= 1u64 << *slot;
                        Ok(rv)
                    }
                    Some(bop) => {
                        let (lv, rv) = if *rhs_pure {
                            let rv = Self::eval_expr(rhs, slots, dirty)?;
                            (slots[*slot], rv)
                        } else {
                            let lv = slots[*slot];
                            let rv = Self::eval_expr(rhs, slots, dirty)?;
                            (lv, rv)
                        };
                        let nv = Self::apply_binop(*bop, lv, rv)?;
                        slots[*slot] = nv;
                        *dirty |= 1u64 << *slot;
                        Ok(nv)
                    }
                },
            }
        }

        fn apply_binop(op: BinOp, x: i64, y: i64) -> Result<i64, i32> {
            match op {
                BinOp::Add => Ok(x.wrapping_add(y)),
                BinOp::Sub => Ok(x.wrapping_sub(y)),
                BinOp::Mul => Ok(x.wrapping_mul(y)),
                BinOp::Div => {
                    if y == 0 {
                        Err(JIT_ERR_DIV0)
                    } else {
                        Ok(x.wrapping_div(y))
                    }
                }
                BinOp::Rem => {
                    if y == 0 {
                        Err(JIT_ERR_DIV0)
                    } else {
                        Ok(x.wrapping_rem(y))
                    }
                }
                BinOp::Pow => {
                    if y < 0 {
                        Err(JIT_ERR_NEG_EXP)
                    } else {
                        Ok(fold_binop(BinOp::Pow, x, y).unwrap())
                    }
                }
                BinOp::Shl => {
                    if y < 0 {
                        Err(JIT_ERR_NEG_SHIFT)
                    } else if y >= 64 {
                        Ok(0)
                    } else {
                        Ok(x.wrapping_shl(y as u32))
                    }
                }
                BinOp::Shr => {
                    if y < 0 {
                        Err(JIT_ERR_NEG_SHIFT)
                    } else if y >= 64 {
                        Ok(if x < 0 { -1 } else { 0 })
                    } else {
                        Ok(x.wrapping_shr(y as u32))
                    }
                }
                BinOp::BitAnd => Ok(x & y),
                BinOp::BitXor => Ok(x ^ y),
                BinOp::BitOr => Ok(x | y),
                BinOp::Eq => Ok((x == y) as i64),
                BinOp::Ne => Ok((x != y) as i64),
                BinOp::Lt => Ok((x < y) as i64),
                BinOp::Le => Ok((x <= y) as i64),
                BinOp::Gt => Ok((x > y) as i64),
                BinOp::Ge => Ok((x >= y) as i64),
                BinOp::LogAnd | BinOp::LogOr => unreachable!(),
            }
        }

        fn run_stmt(
            stmt: &IrStmt,
            slots: &mut [i64],
            pending: &AtomicBool,
            dirty: &mut u64,
            status: &mut i32,
            ticks: &mut u32,
        ) -> ExecCtrl {
            match stmt {
                IrStmt::Arith(e) => match Self::eval_expr(e, slots, dirty) {
                    Ok(v) => {
                        *status = (v == 0) as i32;
                        ExecCtrl::Next
                    }
                    Err(c) => ExecCtrl::Err(c),
                },
                IrStmt::SetStatus(st) => {
                    *status = *st;
                    ExecCtrl::Next
                }
                IrStmt::Seq(stmts) => {
                    if stmts.is_empty() {
                        *status = 0;
                        return ExecCtrl::Next;
                    }
                    for s in stmts {
                        match Self::run_stmt(s, slots, pending, dirty, status, ticks) {
                            ExecCtrl::Next => {}
                            other => return other,
                        }
                    }
                    ExecCtrl::Next
                }
                IrStmt::AndOr(l, and, r) => {
                    match Self::run_stmt(l, slots, pending, dirty, status, ticks) {
                        ExecCtrl::Next => {}
                        other => return other,
                    }
                    if (*status == 0) == *and {
                        Self::run_stmt(r, slots, pending, dirty, status, ticks)
                    } else {
                        ExecCtrl::Next
                    }
                }
                IrStmt::If { arms, else_ } => {
                    for (c, b) in arms {
                        let mut c_st = 0;
                        match Self::run_stmt(c, slots, pending, dirty, &mut c_st, ticks) {
                            ExecCtrl::Next => {}
                            other => return other,
                        }
                        if c_st == 0 {
                            return Self::run_stmt(b, slots, pending, dirty, status, ticks);
                        }
                    }
                    if let Some(el) = else_ {
                        Self::run_stmt(el, slots, pending, dirty, status, ticks)
                    } else {
                        *status = 0;
                        ExecCtrl::Next
                    }
                }
                IrStmt::CFor { init, cond, step, body } => {
                    if let Some(i) = init {
                        if let Err(c) = Self::eval_expr(i, slots, dirty) {
                            return ExecCtrl::Err(c);
                        }
                    }
                    *status = 0;
                    loop {
                        *ticks -= 1;
                        if *ticks == 0 {
                            *ticks = SIG_CHECK_INTERVAL;
                            if pending.load(Ordering::Relaxed) {
                                return ExecCtrl::Err(JIT_ERR_INTERRUPT);
                            }
                        }
                        if let Some(c) = cond {
                            match Self::eval_expr(c, slots, dirty) {
                                Ok(0) => break,
                                Ok(_) => {}
                                Err(code) => return ExecCtrl::Err(code),
                            }
                        }
                        match Self::run_stmt(body, slots, pending, dirty, status, ticks) {
                            ExecCtrl::Next => {}
                            ExecCtrl::Break(1) => break,
                            ExecCtrl::Break(n) => return ExecCtrl::Break(n - 1),
                            ExecCtrl::Continue(1) => {}
                            ExecCtrl::Continue(n) => return ExecCtrl::Continue(n - 1),
                            ExecCtrl::Err(code) => return ExecCtrl::Err(code),
                        }
                        if let Some(st) = step {
                            if let Err(code) = Self::eval_expr(st, slots, dirty) {
                                return ExecCtrl::Err(code);
                            }
                        }
                    }
                    ExecCtrl::Next
                }
                IrStmt::While { cond, body, until } => {
                    *status = 0;
                    loop {
                        *ticks -= 1;
                        if *ticks == 0 {
                            *ticks = SIG_CHECK_INTERVAL;
                            if pending.load(Ordering::Relaxed) {
                                return ExecCtrl::Err(JIT_ERR_INTERRUPT);
                            }
                        }
                        let mut c_st = 0;
                        match Self::run_stmt(cond, slots, pending, dirty, &mut c_st, ticks) {
                            ExecCtrl::Next => {}
                            ExecCtrl::Break(1) => {
                                *status = 0;
                                break;
                            }
                            ExecCtrl::Break(n) => {
                                *status = 0;
                                return ExecCtrl::Break(n - 1);
                            }
                            ExecCtrl::Continue(1) => {
                                *status = 0;
                                continue;
                            }
                            ExecCtrl::Continue(n) => {
                                *status = 0;
                                return ExecCtrl::Continue(n - 1);
                            }
                            ExecCtrl::Err(code) => return ExecCtrl::Err(code),
                        }
                        if (c_st == 0) == *until {
                            break;
                        }
                        match Self::run_stmt(body, slots, pending, dirty, status, ticks) {
                            ExecCtrl::Next => {}
                            ExecCtrl::Break(1) => {
                                *status = 0;
                                break;
                            }
                            ExecCtrl::Break(n) => {
                                *status = 0;
                                return ExecCtrl::Break(n - 1);
                            }
                            ExecCtrl::Continue(1) => {
                                *status = 0;
                            }
                            ExecCtrl::Continue(n) => {
                                *status = 0;
                                return ExecCtrl::Continue(n - 1);
                            }
                            ExecCtrl::Err(code) => return ExecCtrl::Err(code),
                        }
                    }
                    ExecCtrl::Next
                }
                IrStmt::Break(n) => {
                    *status = 0;
                    ExecCtrl::Break(*n)
                }
                IrStmt::Continue(n) => {
                    *status = 0;
                    ExecCtrl::Continue(*n)
                }
            }
        }
    }
}

enum Backend {
    #[cfg(all(unix, target_arch = "x86_64"))]
    Native(x86_64_jit::NativeCode),
    #[cfg(not(all(unix, target_arch = "x86_64")))]
    Vm(bytecode_vm::BytecodeProgram),
}

pub struct CompiledLoop {
    vars: Vec<VarInfo>,
    builtins_mask: u8,
    backend: Backend,
}

impl CompiledLoop {
    pub fn compile_cfor(
        init: &CompiledArith,
        cond: &CompiledArith,
        step: &CompiledArith,
        body: &Cmd,
    ) -> Option<Self> {
        let mut low = Lowerer::new();
        let init_ir = if init.is_empty() { None } else { Some(low.lower_arith(init)?) };
        let cond_ir = if cond.is_empty() { None } else { Some(low.lower_arith(cond)?) };
        let saved = low.definitely_written.clone();
        low.loop_depth = 1;
        let body_ir = low.lower_cmd(body)?;
        // Restore pre-body snapshot before lowering step because `continue` can skip body writes.
        low.definitely_written.truncate(saved.len());
        low.definitely_written.copy_from_slice(&saved);
        low.definitely_written.resize(low.vars.len(), false);
        let step_ir = if step.is_empty() { None } else { Some(low.lower_arith(step)?) };
        low.loop_depth = 0;

        let root = IrStmt::CFor {
            init: init_ir,
            cond: cond_ir,
            step: step_ir,
            body: Box::new(body_ir),
        };
        Self::build(low.vars, low.builtins_mask, root)
    }

    pub fn compile_while(cond: &Cmd, body: &Cmd, until: bool) -> Option<Self> {
        let mut low = Lowerer::new();
        low.loop_depth = 1;
        low.in_while_cond = true;
        let cond_ir = low.lower_cmd(cond)?;
        low.in_while_cond = false;
        let body_ir = low.lower_cmd(body)?;
        low.loop_depth = 0;

        let root = IrStmt::While {
            cond: Box::new(cond_ir),
            body: Box::new(body_ir),
            until,
        };
        Self::build(low.vars, low.builtins_mask, root)
    }

    fn build(vars: Vec<VarInfo>, builtins_mask: u8, root: IrStmt) -> Option<Self> {
        #[cfg(all(unix, target_arch = "x86_64"))]
        {
            let native = x86_64_jit::compile_native(&root)?;
            Some(Self {
                vars,
                builtins_mask,
                backend: Backend::Native(native),
            })
        }
        #[cfg(not(all(unix, target_arch = "x86_64")))]
        {
            Some(Self {
                vars,
                builtins_mask,
                backend: Backend::Vm(bytecode_vm::BytecodeProgram::compile(root)),
            })
        }
    }

    #[inline]
    fn exec_slots(&self, slots: &mut [i64], pending: &AtomicBool, dirty_out: &mut u64) -> i32 {
        match &self.backend {
            #[cfg(all(unix, target_arch = "x86_64"))]
            Backend::Native(code) => code.exec(slots, pending as *const AtomicBool, dirty_out),
            #[cfg(not(all(unix, target_arch = "x86_64")))]
            Backend::Vm(prog) => prog.exec(slots, pending, dirty_out),
        }
    }
}

/// Parse a simple decimal integer string for JIT variable marshaling.
fn parse_simple_int(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return Some(0);
    }
    let bytes = t.as_bytes();
    let body = if bytes[0] == b'-' || bytes[0] == b'+' {
        if bytes.len() == 1 {
            return None;
        }
        &t[1..]
    } else {
        t
    };
    // Reject octal-prefixed strings (010 -> 8) so interpreter handles radix edge cases.
    if body.len() > 1 && body.starts_with('0') {
        return None;
    }
    if !body.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    t.parse::<i64>().ok()
}

/// Attempt to execute a pre-compiled JIT loop against `Shell`.
/// Returns `None` if shell options or variable types require interpreter fallback.
pub fn try_run_compiled(sh: &mut Shell, compiled: &CompiledLoop) -> Option<Result<i32, Flow>> {
    if sh.opts.errexit
        || sh.opts.xtrace
        || sh.opts.strict_arith
        || sh.try_depth > 0
        || !sh.traps.is_empty()
        || sh.jit_disabled
    {
        return None;
    }

    let mask = compiled.builtins_mask;
    if mask != 0 {
        if (mask & BUILTIN_COLON != 0 && sh.funcs.contains_key(":"))
            || (mask & BUILTIN_TRUE != 0 && sh.funcs.contains_key("true"))
            || (mask & BUILTIN_FALSE != 0 && sh.funcs.contains_key("false"))
            || (mask & BUILTIN_BREAK != 0 && sh.funcs.contains_key("break"))
            || (mask & BUILTIN_CONTINUE != 0 && sh.funcs.contains_key("continue"))
        {
            return None;
        }
    }

    let n = compiled.vars.len();
    let mut slots = [0i64; MAX_JIT_VARS];

    for (i, v) in compiled.vars.iter().enumerate() {
        match sh.var(&v.name) {
            Some(var) => {
                if v.written && var.readonly {
                    return None;
                }
                match &var.val {
                    Val::Int(num) => slots[i] = *num,
                    Val::Str(s) => {
                        slots[i] = parse_simple_int(s)?;
                    }
                    Val::Unset => {
                        if sh.opts.nounset && v.read_before_write {
                            return None;
                        }
                        slots[i] = 0;
                    }
                    Val::Arr(_) | Val::Map(_) => return None,
                }
            }
            None => {
                if sh.opts.nounset && v.read_before_write {
                    return None;
                }
                slots[i] = 0;
            }
        }
    }

    static NEVER_PENDING: AtomicBool = AtomicBool::new(false);
    let pending_flag: &AtomicBool = if sh.interactive && !sh.is_child {
        &sys::PENDING[libc::SIGINT as usize]
    } else {
        &NEVER_PENDING
    };

    let mut dirty = 0u64;
    let rc = compiled.exec_slots(&mut slots[..n], pending_flag, &mut dirty);

    for (i, v) in compiled.vars.iter().enumerate() {
        if v.written && (dirty & (1u64 << i)) != 0 {
            if let Err(e) = sh.set_i64(&v.name, slots[i]) {
                return Some(sh.fail(e));
            }
        }
    }

    match rc {
        JIT_OK_ZERO => Some(Ok(0)),
        JIT_OK_ONE => Some(Ok(1)),
        JIT_ERR_DIV0 => Some(sh.fail("division by 0".into())),
        JIT_ERR_NEG_SHIFT => Some(sh.fail("negative shift".into())),
        JIT_ERR_NEG_EXP => Some(sh.fail("negative exponent".into())),
        JIT_ERR_INTERRUPT => match sh.check_signals() {
            Ok(()) => Some(Ok(130)),
            Err(flow) => Some(Err(flow)),
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::Parser;

    fn parse_one(src: &str) -> Cmd {
        let mut p = Parser::new(src);
        let mut cmd = p.parse_program_command().unwrap().unwrap();
        loop {
            match cmd {
                Cmd::List(mut items) if items.len() == 1 => cmd = items.pop().unwrap().cmd,
                Cmd::Group(inner) => cmd = *inner,
                other => return other,
            }
        }
    }

    #[test]
    fn native_jit_and_vm_parity_on_all_ops() {
        let src = "\
for ((i = 1; i <= 50; i++)); do
    ((s += i))
    ((p = (i & 3) == 0 ? p + i * 2 : p - 1))
    ((b = (i << 2) ^ (i >> 1) | (~i & 15)))
    if ((i % 7 == 0)); then
        ((hits++))
    elif ((i == 23)); then
        ((tw = 2 ** 10))
    else
        ((other += 1))
    fi
done";
        let cmd = parse_one(src);
        let Cmd::CFor { init, cond, step, body, .. } = cmd else {
            panic!("expected CFor");
        };

        let mut low = Lowerer::new();
        let root = IrStmt::CFor {
            init: Some(low.lower_arith(&init).unwrap()),
            cond: Some(low.lower_arith(&cond).unwrap()),
            step: Some(low.lower_arith(&step).unwrap()),
            body: {
                low.loop_depth = 1;
                let b = low.lower_cmd(&body).unwrap();
                low.loop_depth = 0;
                Box::new(b)
            },
        };
        let n = low.vars.len();
        let pending = AtomicBool::new(false);

        let vm = bytecode_vm::BytecodeProgram::compile(root.clone());
        let mut vm_slots = vec![0i64; n];
        let mut vm_dirty = 0u64;
        let vm_rc = vm.exec(&mut vm_slots, &pending, &mut vm_dirty);

        let compiled = CompiledLoop::compile_cfor(&init, &cond, &step, &body).unwrap();
        let mut jit_slots = vec![0i64; n];
        let mut jit_dirty = 0u64;
        let jit_rc = compiled.exec_slots(&mut jit_slots, &pending, &mut jit_dirty);

        assert_eq!(jit_rc, vm_rc);
        assert_eq!(jit_slots, vm_slots);
        assert_eq!(jit_dirty, vm_dirty);

        let idx = |name: &str| compiled.vars.iter().position(|v| v.name == name).unwrap();
        assert_eq!(jit_slots[idx("s")], 1275);
        assert_eq!(jit_slots[idx("hits")], 7);
        assert_eq!(jit_slots[idx("tw")], 1024);
    }

    #[test]
    fn jit_handles_edge_cases_and_errors_safely() {
        let pending = AtomicBool::new(false);
        let mut dirty = 0u64;

        // Division by zero returns JIT_ERR_DIV0 cleanly (no SIGFPE).
        let Cmd::CFor { init, cond, step, body, .. } =
            parse_one("for ((i=0; i<1; i++)); do ((x = 10 / 0)); done")
        else {
            panic!();
        };
        let c = CompiledLoop::compile_cfor(&init, &cond, &step, &body).unwrap();
        let mut slots = vec![0i64; c.vars.len()];
        assert_eq!(c.exec_slots(&mut slots, &pending, &mut dirty), JIT_ERR_DIV0);

        // i64::MIN / -1 and i64::MIN % -1 wrap safely without SIGFPE.
        let Cmd::CFor { init, cond, step, body, .. } =
            parse_one("for ((i=0; i<1; i++)); do ((q = m / -1)); ((r = m % -1)); done")
        else {
            panic!();
        };
        let c = CompiledLoop::compile_cfor(&init, &cond, &step, &body).unwrap();
        let mut slots = vec![0i64; c.vars.len()];
        let m_idx = c.vars.iter().position(|v| v.name == "m").unwrap();
        let q_idx = c.vars.iter().position(|v| v.name == "q").unwrap();
        let r_idx = c.vars.iter().position(|v| v.name == "r").unwrap();
        slots[m_idx] = i64::MIN;
        assert_eq!(c.exec_slots(&mut slots, &pending, &mut dirty), JIT_OK_ONE);
        assert_eq!(slots[q_idx], i64::MIN);
        assert_eq!(slots[r_idx], 0);
        assert_ne!(dirty & (1u64 << q_idx), 0);
        assert_ne!(dirty & (1u64 << r_idx), 0);
        assert_eq!(dirty & (1u64 << m_idx), 0);

        // Untaken conditional assignment leaves dirty bit clear.
        let Cmd::CFor { init, cond, step, body, .. } =
            parse_one("for ((i=0; i<0; i++)); do ((untouched = 99)); done")
        else {
            panic!();
        };
        let c = CompiledLoop::compile_cfor(&init, &cond, &step, &body).unwrap();
        let mut slots = vec![0i64; c.vars.len()];
        let u_idx = c.vars.iter().position(|v| v.name == "untouched").unwrap();
        assert_eq!(c.exec_slots(&mut slots, &pending, &mut dirty), JIT_OK_ZERO);
        assert_eq!(dirty & (1u64 << u_idx), 0);

        // Interrupt flag stops infinite loop promptly.
        let Cmd::While { cond, body, until, .. } = parse_one("while ((1)); do ((x++)); done")
        else {
            panic!();
        };
        let c = CompiledLoop::compile_while(&cond, &body, until).unwrap();
        let mut slots = vec![0i64; c.vars.len()];
        let stop = AtomicBool::new(true);
        assert_eq!(c.exec_slots(&mut slots, &stop, &mut dirty), JIT_ERR_INTERRUPT);
        assert!(slots[0] >= SIG_CHECK_INTERVAL as i64 - 1);
    }
}
