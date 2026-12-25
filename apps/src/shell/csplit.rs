//! `csplit`: split a file into pieces determined by line numbers or regular
//! expressions.
//!
//! Implements the GNU coreutils interface for the common patterns:
//! `INTEGER`, `/REGEXP/[OFFSET]`, `%REGEXP%[OFFSET]`, `{INTEGER}` and `{*}`,
//! plus `-b/--suffix-format`, `-f/--prefix`, `-n/--digits`, `-s/--quiet`
//! (`-q`/`--silent`), `-z/--elide-empty-files`, `-k/--keep-files`,
//! `--suppress-matched`, `--help` and `--version`.  Input is buffered in a
//! static 64 KiB arena with a 4096-entry line table (no heap).

use core::cell::UnsafeCell;
use super::{to_str, Cmd, Sink, Shell, Stdin, PATH_MAX};
use super::sed::{compile_re, re_is_match, ReProg};
use crate::fs;

const CSPLIT_HELP: &str =
    "Usage: csplit [OPTION]... FILE PATTERN...\nOutput pieces of FILE separated by PATTERN(s) to files 'xx00', 'xx01', ...,\nand output byte counts of each piece to standard output.\n\nRead standard input if FILE is -\n\nMandatory arguments to long options are mandatory for short options too.\n  -b, --suffix-format=FORMAT  use sprintf FORMAT instead of %02d\n  -f, --prefix=PREFIX        use PREFIX instead of 'xx'\n  -k, --keep-files           do not remove output files on errors\n      --suppress-matched     suppress the lines matching PATTERN\n  -n, --digits=DIGITS        use specified number of digits instead of 2\n  -s, --quiet, --silent      do not print counts of output file sizes\n  -z, --elide-empty-files    remove empty output files\n      --help     display this help and exit\n      --version  output version information and exit\n\nEach PATTERN may be:\n  INTEGER            copy up to but not including specified line number\n  /REGEXP/[OFFSET]   copy up to but not including a matching line\n  %REGEXP%[OFFSET]   skip to, but not including a matching line\n  {INTEGER}          repeat the previous pattern specified number of times\n  {*}                repeat the previous pattern as many times as possible\n\nA line OFFSET is a required '+' or '-' followed by a positive integer.\n";

const INPUT_CAP: usize = 64 * 1024;
const MAX_LINES: usize = 4096;
const MAX_OUTS: usize = 1024;
const MAX_OPS: usize = 128;

fn puts(out: &mut dyn Sink, s: &str) { out.write(s.as_bytes()); }
fn putb(out: &mut dyn Sink, b: &[u8]) { out.write(b); }

fn put_u64(out: &mut dyn Sink, mut v: u64) {
    let mut buf = [0u8; 24];
    let mut n = 0usize;
    if v == 0 {
        out.write(b"0");
        return;
    }
    while v > 0 {
        buf[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
    }
    while n > 0 {
        n -= 1;
        out.write(&buf[n..n + 1]);
    }
}

fn try_help(out: &mut dyn Sink) {
    puts(out, "Try 'csplit --help' for more information.\n");
}

struct State {
    data: [u8; INPUT_CAP],
    off: [u32; MAX_LINES + 1],
    nbytes: usize,
    nlines: usize,
    outs: [u64; MAX_OUTS],
    nouts: usize,
    regex_floor: usize,
    discard_final: bool,
    force_cleanup: bool,
}

struct StateCell(UnsafeCell<State>);
unsafe impl Sync for StateCell {}

static STATE: StateCell = StateCell(UnsafeCell::new(State {
    data: [0u8; INPUT_CAP],
    off: [0u32; MAX_LINES + 1],
    nbytes: 0,
    nlines: 0,
    outs: [0u64; MAX_OUTS],
    nouts: 0,
    regex_floor: 0,
    discard_final: false,
    force_cleanup: false,
}));

fn st() -> &'static mut State {
    unsafe { &mut *STATE.0.get() }
}

struct ReCell(UnsafeCell<ReProg>);
unsafe impl Sync for ReCell {}

static CRE: ReCell = ReCell(UnsafeCell::new(ReProg::blank(false)));

fn build_lines(s: &mut State) -> bool {
    let mut n = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < s.nbytes {
        if s.data[i] == b'\n' {
            if n >= MAX_LINES { return false; }
            s.off[n] = start as u32;
            n += 1;
            start = i + 1;
        }
        i += 1;
    }
    if start < s.nbytes {
        if n >= MAX_LINES { return false; }
        s.off[n] = start as u32;
        n += 1;
    }
    s.off[n] = s.nbytes as u32;
    s.nlines = n;
    true
}

fn line_slice(s: &State, i: usize) -> &[u8] {
    let a = s.off[i] as usize;
    let b = s.off[i + 1] as usize;
    &s.data[a..b]
}

fn strip_nl(mut l: &[u8]) -> &[u8] {
    if l.last() == Some(&b'\n') { l = &l[..l.len() - 1]; }
    l
}

/* Search lines [start, nlines) for PAT (GNU basic regular expression).
 * An empty pattern matches the first searched line, like GNU csplit's //. */
fn find_match(pat: &[u8], start: usize, nlines: usize) -> Result<Option<usize>, &'static str> {
    if start >= nlines { return Ok(None); }
    if pat.is_empty() { return Ok(Some(start)); }
    let ptr = CRE.0.get();
    if let Err(e) = compile_re(pat, false, false, ptr) {
        return Err(e);
    }
    let prog = unsafe { &*ptr };
    let s = st();
    let mut i = start;
    while i < nlines {
        let line = strip_nl(line_slice(s, i));
        if re_is_match(prog, line) { return Ok(Some(i)); }
        i += 1;
    }
    Ok(None)
}

struct NamSpec<'a> {
    prefix: &'a [u8],
    fmt: Option<&'a [u8]>,
    digits: usize,
}

enum FmtErr { Missing, Invalid(u8), InvalidFlags, TooMany }

fn validate_fmt(fmt: &[u8]) -> Result<(), FmtErr> {
    let mut i = 0usize;
    let mut conv = 0usize;
    while i < fmt.len() {
        if fmt[i] == b'%' {
            i += 1;
            if i >= fmt.len() { return Err(FmtErr::Missing); }
            if fmt[i] == b'%' { i += 1; continue; }
            conv += 1;
            if conv > 1 { return Err(FmtErr::TooMany); }
            while i < fmt.len() && matches!(fmt[i], b'-' | b'0') { i += 1; }
            while i < fmt.len() && fmt[i].is_ascii_digit() { i += 1; }
            if i < fmt.len() && fmt[i] == b'.' {
                i += 1;
                while i < fmt.len() && fmt[i].is_ascii_digit() { i += 1; }
            }
            if i >= fmt.len() { return Err(FmtErr::Missing); }
            let c = fmt[i];
            if c == b'#' { return Err(FmtErr::InvalidFlags); }
            if c != b'd' && c != b'i' && c != b'u' { return Err(FmtErr::Invalid(c)); }
            i += 1;
        } else {
            i += 1;
        }
    }
    if conv == 0 { Err(FmtErr::Missing) } else { Ok(()) }
}

fn render_num(idx: u64, width: usize, zero: bool, left: bool, plus: bool, space: bool,
              prec: Option<usize>, dst: &mut [u8]) -> Option<usize> {
    let mut digs = [0u8; 64];
    let mut nd = 0usize;
    let mut v = idx;
    if v == 0 { digs[0] = b'0'; nd = 1; } else {
        while v > 0 { digs[nd] = b'0' + (v % 10) as u8; nd += 1; v /= 10; }
    }
    let min_digits = prec.unwrap_or(0);
    let zeros = if min_digits > nd { min_digits - nd } else { 0 };
    if nd + zeros > digs.len() { return None; }
    let mut full = [0u8; 64];
    let mut fnlen = 0usize;
    let mut kz = zeros;
    while kz > 0 { full[fnlen] = b'0'; fnlen += 1; kz -= 1; }
    let mut j = nd;
    while j > 0 { j -= 1; full[fnlen] = digs[j]; fnlen += 1; }
    let sign: Option<u8> = if plus { Some(b'+') } else if space { Some(b' ') } else { None };
    let body = fnlen + if sign.is_some() { 1 } else { 0 };
    let pad = if width > body { width - body } else { 0 };
    let total = body + pad;
    if total > dst.len() { return None; }
    let use_zero = zero && prec.is_none();
    let mut o = 0usize;
    if !left && !use_zero {
        let mut k = pad;
        while k > 0 { dst[o] = b' '; o += 1; k -= 1; }
    }
    if let Some(c) = sign { dst[o] = c; o += 1; }
    if !left && use_zero {
        let mut k = pad;
        while k > 0 { dst[o] = b'0'; o += 1; k -= 1; }
    }
    dst[o..o + fnlen].copy_from_slice(&full[..fnlen]);
    o += fnlen;
    if left {
        let mut k = pad;
        while k > 0 { dst[o] = b' '; o += 1; k -= 1; }
    }
    Some(o)
}

fn render_suffix(fmt: &[u8], idx: u64, dst: &mut [u8]) -> Option<usize> {
    let mut o = 0usize;
    let mut i = 0usize;
    while i < fmt.len() {
        if fmt[i] == b'%' && i + 1 < fmt.len() && fmt[i + 1] == b'%' {
            if o >= dst.len() { return None; }
            dst[o] = b'%';
            o += 1;
            i += 2;
            continue;
        }
        if fmt[i] == b'%' {
            i += 1;
            let mut zero = false;
            let mut left = false;
            while i < fmt.len() {
                match fmt[i] {
                    b'-' => left = true,
                    b'0' => zero = true,
                    _ => break,
                }
                i += 1;
            }
            let mut width = 0usize;
            while i < fmt.len() && fmt[i].is_ascii_digit() {
                width = width.saturating_mul(10).saturating_add((fmt[i] - b'0') as usize);
                i += 1;
            }
            let mut prec: Option<usize> = None;
            if i < fmt.len() && fmt[i] == b'.' {
                i += 1;
                let mut p = 0usize;
                while i < fmt.len() && fmt[i].is_ascii_digit() {
                    p = p.saturating_mul(10).saturating_add((fmt[i] - b'0') as usize);
                    i += 1;
                }
                prec = Some(p);
            }
            if i < fmt.len() && (fmt[i] == b'd' || fmt[i] == b'i' || fmt[i] == b'u') {
                i += 1;
                let mut tmp = [0u8; 128];
                let n = render_num(idx, width, zero, left, false, false, prec, &mut tmp)?;
                if o + n > dst.len() { return None; }
                dst[o..o + n].copy_from_slice(&tmp[..n]);
                o += n;
                continue;
            }
        }
        if o >= dst.len() { return None; }
        dst[o] = fmt[i];
        o += 1;
        i += 1;
    }
    Some(o)
}

fn render_name(spec: &NamSpec, idx: u64, buf: &mut [u8]) -> Option<usize> {
    if spec.prefix.len() >= buf.len() { return None; }
    buf[..spec.prefix.len()].copy_from_slice(spec.prefix);
    let mut o = spec.prefix.len();
    match spec.fmt {
        Some(f) => {
            let n = render_suffix(f, idx, &mut buf[o..])?;
            o += n;
        }
        None => {
            let n = render_num(idx, spec.digits, true, false, false, false, None, &mut buf[o..])?;
            o += n;
        }
    }
    Some(o)
}

fn errno_str(code: i64) -> &'static str {
    match code {
        crate::sys::SVC_EISDIR => "Is a directory",
        crate::sys::SVC_ENOENT => "No such file or directory",
        crate::sys::SVC_EACCES => "Permission denied",
        crate::sys::SVC_ENOTDIR => "Not a directory",
        _ => "Invalid argument",
    }
}

fn should_cleanup(keep: bool) -> bool { !keep || st().force_cleanup }

fn cleanup(shell: &mut Shell, spec: &NamSpec) {
    let s = st();
    let mut i = 0usize;
    while i < s.nouts {
        let idx = s.outs[i];
        i += 1;
        let mut name = [0u8; PATH_MAX];
        if let Some(n) = render_name(spec, idx, &mut name) {
            let mut abs = [0u8; PATH_MAX];
            let an = shell.abs_path(&name[..n], &mut abs);
            if an > 0 {
                let _ = fs::unlink(to_str(&abs[..an]));
            }
        }
    }
    st().nouts = 0;
}

fn emit_piece(shell: &mut Shell, out: &mut dyn Sink, spec: &NamSpec,
              quiet: bool, elide: bool, idx: &mut u64, from: usize, to: usize) -> bool {
    let empty = from == to;
    if empty && elide {
        return true;
    }
    let s = st();
    let mut name = [0u8; PATH_MAX];
    let nlen = match render_name(spec, *idx, &mut name) {
        Some(n) => n,
        None => {
            puts(out, "csplit: output file name too long\n");
            return false;
        }
    };
    let mut abs = [0u8; PATH_MAX];
    let an = shell.abs_path(&name[..nlen], &mut abs);
    if an == 0 {
        puts(out, "csplit: cannot open '");
        putb(out, &name[..nlen]);
        puts(out, "' for writing: No such file or directory\n");
        return false;
    }
    let flags = fs::O_CREAT | fs::O_TRUNC | fs::O_WRONLY;
    let fd = match fs::openat(fs::AT_FDCWD, to_str(&abs[..an]), flags) {
        Ok(fd) => fd,
        Err(code) => {
            puts(out, "csplit: cannot open '");
            putb(out, &name[..nlen]);
            puts(out, "' for writing: ");
            puts(out, errno_str(code));
            puts(out, "\n");
            return false;
        }
    };
    if s.nouts >= MAX_OUTS {
        fs::close(fd);
        puts(out, "csplit: too many output files\n");
        return false;
    }
    s.outs[s.nouts] = *idx;
    s.nouts += 1;
    let start = s.off[from] as usize;
    let end = s.off[to] as usize;
    let count = (end - start) as u64;
    let mut ok = true;
    if end > start {
        if !fs::write_all(fd, &s.data[start..end]) { ok = false; }
    }
    fs::close(fd);
    if !ok {
        puts(out, "csplit: write error\n");
        return false;
    }
    if !quiet {
        put_u64(out, count);
        puts(out, "\n");
    }
    *idx += 1;
    true
}

#[derive(Clone, Copy)]
struct Pat {
    kind: u8, // 0 = line number, 1 = /regex/ split, 2 = %regex% skip
    line_no: u64,
    offset: i64,
    argv_i: usize,
    pstart: usize,
    plen: usize,
}

enum PatErr {
    InvalidPattern,
    IntegerExpected,
    ZeroLine,
}

fn parse_pat(cmd: &Cmd, ai: usize) -> Result<Pat, PatErr> {
    let a = cmd.argv[ai];
    if a.is_empty() { return Err(PatErr::InvalidPattern); }
    if a[0] == b'/' || a[0] == b'%' {
        let delim = a[0];
        let mut end = 1usize;
        let mut closed = false;
        while end < a.len() {
            if a[end] == b'\\' && end + 1 < a.len() {
                end += 2;
                continue;
            }
            if a[end] == delim { closed = true; break; }
            end += 1;
        }
        if !closed { return Err(PatErr::InvalidPattern); }
        let mut offset: i64 = 0;
        let rest = &a[end + 1..];
        if !rest.is_empty() {
            if rest[0] != b'+' && rest[0] != b'-' {
                return Err(PatErr::IntegerExpected);
            }
            if rest.len() == 1 { return Err(PatErr::IntegerExpected); }
            let mut v: u64 = 0;
            let mut k = 1usize;
            while k < rest.len() {
                if !rest[k].is_ascii_digit() { return Err(PatErr::IntegerExpected); }
                v = v.saturating_mul(10).saturating_add((rest[k] - b'0') as u64);
                k += 1;
            }
            if v > i64::MAX as u64 { v = i64::MAX as u64; }
            offset = if rest[0] == b'-' { -(v as i64) } else { v as i64 };
        }
        return Ok(Pat {
            kind: if delim == b'/' { 1 } else { 2 },
            line_no: 0,
            offset,
            argv_i: ai,
            pstart: 1,
            plen: end - 1,
        });
    }
    let mut all_digits = true;
    for &c in a { if !c.is_ascii_digit() { all_digits = false; break; } }
    if all_digits {
        let mut v: u64 = 0;
        let mut ov = false;
        for &c in a {
            match v.checked_mul(10).and_then(|x| x.checked_add((c - b'0') as u64)) {
                Some(x) => v = x,
                None => { ov = true; break; }
            }
        }
        if !ov && v == 0 { return Err(PatErr::ZeroLine); }
        if ov { v = u64::MAX; }
        return Ok(Pat { kind: 0, line_no: v, offset: 0, argv_i: ai, pstart: 0, plen: 0 });
    }
    Err(PatErr::InvalidPattern)
}

fn is_brace(arg: &[u8]) -> bool {
    arg.len() >= 2 && arg[0] == b'{' && arg[arg.len() - 1] == b'}'
}

#[derive(Clone, Copy)]
enum RepSpec { Finite(u64), Star }

fn parse_rep(arg: &[u8]) -> Option<RepSpec> {
    if !is_brace(arg) { return None; }
    let inner = &arg[1..arg.len() - 1];
    if inner == b"*" { return Some(RepSpec::Star); }
    if inner.is_empty() { return None; }
    let mut v: u64 = 0;
    for &c in inner {
        if !c.is_ascii_digit() { return None; }
        v = v.checked_mul(10)?.checked_add((c - b'0') as u64)?;
    }
    Some(RepSpec::Finite(v))
}

fn diag_pat(out: &mut dyn Sink, cmd: &Cmd, ai: usize, msg: &str) {
    puts(out, "csplit: '");
    putb(out, cmd.argv[ai]);
    puts(out, "': ");
    puts(out, msg);
    puts(out, "\n");
}

fn diag_pat_num(out: &mut dyn Sink, cmd: &Cmd, ai: usize, msg: &str, n: u64) {
    puts(out, "csplit: '");
    putb(out, cmd.argv[ai]);
    puts(out, "': ");
    puts(out, msg);
    puts(out, " ");
    put_u64(out, n);
    puts(out, "\n");
}


fn touch_empty_untracked(shell: &mut Shell, spec: &NamSpec, idx: u64) {
    let mut name = [0u8; PATH_MAX];
    if let Some(nlen) = render_name(spec, idx, &mut name) {
        let mut abs = [0u8; PATH_MAX];
        let an = shell.abs_path(&name[..nlen], &mut abs);
        if an > 0 {
            let flags = fs::O_CREAT | fs::O_TRUNC | fs::O_WRONLY;
            if let Ok(fd) = fs::openat(fs::AT_FDCWD, to_str(&abs[..an]), flags) {
                fs::close(fd);
            }
        }
    }
}

fn keep_remainder(shell: &mut Shell, out: &mut dyn Sink, cfg: &NamSpec, quiet: bool,
                  elide: bool, out_idx: &mut u64, cur: usize, keep: bool) {
    if keep {
        let nlines = st().nlines;
        let _ = emit_piece(shell, out, cfg, quiet, elide, out_idx, cur, nlines);
    }
}

fn line_occ(
    cmd: &Cmd,
    ai: usize,
    pat: &Pat,
    occ_no: u64,
    rep_no: u64,
    shell: &mut Shell,
    out: &mut dyn Sink,
    cfg: &NamSpec,
    quiet: bool,
    elide: bool,
    suppress: bool,
    keep: bool,
    cur: &mut usize,
    out_idx: &mut u64,
    prev_line: &mut u64,
) -> Result<(), ()> {
    let line_val = pat.line_no.saturating_mul(occ_no);
    if *prev_line > 0 {
        if line_val < *prev_line {
            puts(out, "csplit: line number '");
            put_u64(out, line_val);
            puts(out, "' is smaller than preceding line number, ");
            put_u64(out, *prev_line);
            puts(out, "\n");
            st().force_cleanup = true;
            return Err(());
        } else if line_val == *prev_line {
            puts(out, "csplit: warning: line number '");
            put_u64(out, line_val);
            puts(out, "' is the same as preceding line number\n");
        }
    }
    *prev_line = line_val;
    let nlines = st().nlines;
    if nlines == 0 {
        if rep_no > 0 {
            diag_pat_num(out, cmd, ai, "line number out of range on repetition", rep_no);
        } else {
            touch_empty_untracked(shell, cfg, *out_idx);
            *out_idx += 1;
            puts(out, "csplit: input disappeared\n");
        }
        return Err(());
    }
    if line_val > nlines as u64 {
        keep_remainder(shell, out, cfg, quiet, elide, out_idx, *cur, keep);
        if rep_no > 0 {
            diag_pat_num(out, cmd, ai, "line number out of range on repetition", rep_no);
        } else {
            diag_pat(out, cmd, ai, "line number out of range");
        }
        return Err(());
    }
    let target = (line_val - 1) as usize;
    if target < *cur {
        /* GNU emits an empty piece without moving the current position
         * when a line pattern points behind the current cut point. */
        if !emit_piece(shell, out, cfg, quiet, elide, out_idx, *cur, *cur) {
            return Err(());
        }
        if suppress && *cur < nlines {
            *cur += 1;
        }
        return Ok(());
    }
    if !emit_piece(shell, out, cfg, quiet, elide, out_idx, *cur, target) {
        return Err(());
    }
    if suppress && target < nlines {
        *cur = target + 1;
    } else {
        *cur = target;
    }
    Ok(())
}


fn read_input(shell: &mut Shell, name: &[u8], stdin: &mut Stdin, out: &mut dyn Sink) -> Result<(), ()> {
    let s = st();
    s.nbytes = 0;
    s.nouts = 0;
    s.regex_floor = 0;
    s.discard_final = false;
    s.force_cleanup = false;
    if name == b"-" {
        let mut buf = [0u8; 2048];
        loop {
            let n = stdin.read(&mut buf);
            if n == 0 { break; }
            if s.nbytes + n > INPUT_CAP {
                puts(out, "csplit: input too large (limit 65536 bytes)\n");
                return Err(());
            }
            s.data[s.nbytes..s.nbytes + n].copy_from_slice(&buf[..n]);
            s.nbytes += n;
        }
    } else {
        let mut abs = [0u8; PATH_MAX];
        let an = shell.abs_path(name, &mut abs);
        if an == 0 {
            puts(out, "csplit: cannot open '");
            putb(out, name);
            puts(out, "' for reading: No such file or directory\n");
            return Err(());
        }
        let ap = to_str(&abs[..an]);
        match fs::stat(ap) {
            None => {
                puts(out, "csplit: cannot open '");
                putb(out, name);
                puts(out, "' for reading: No such file or directory\n");
                return Err(());
            }
            Some(v) if v.mode == fs::MODE_DIR => {
                puts(out, "csplit: cannot open '");
                putb(out, name);
                puts(out, "' for reading: Is a directory\n");
                return Err(());
            }
            Some(_) => {}
        }
        let fd = match fs::open(ap, false) {
            Some(f) => f,
            None => {
                puts(out, "csplit: cannot open '");
                putb(out, name);
                puts(out, "' for reading: Permission denied\n");
                return Err(());
            }
        };
        let mut buf = [0u8; 2048];
        loop {
            let n = fs::read(fd, &mut buf);
            if n <= 0 { break; }
            let n = n as usize;
            if s.nbytes + n > INPUT_CAP {
                fs::close(fd);
                puts(out, "csplit: input too large (limit 65536 bytes)\n");
                return Err(());
            }
            s.data[s.nbytes..s.nbytes + n].copy_from_slice(&buf[..n]);
            s.nbytes += n;
        }
        fs::close(fd);
    }
    Ok(())
}

/* Execute one pattern group: the pattern at `ai` plus any immediately
 * following {N}/{*} repeat operands.  Returns Ok(next_ai) or Err(()). */
fn run_group(
    cmd: &Cmd,
    ai: usize,
    shell: &mut Shell,
    out: &mut dyn Sink,
    cfg: &NamSpec,
    quiet: bool,
    elide: bool,
    suppress: bool,
    keep: bool,
    cur: &mut usize,
    out_idx: &mut u64,
    prev_line: &mut u64,
) -> Result<usize, ()> {
    let pat = match parse_pat(cmd, ai) {
        Ok(p) => p,
        Err(PatErr::ZeroLine) => {
            puts(out, "csplit: ");
            putb(out, cmd.argv[ai]);
            puts(out, ": line number must be greater than zero\n");
            return Err(());
        }
        Err(PatErr::IntegerExpected) => {
            diag_pat(out, cmd, ai, "integer expected after delimiter");
            return Err(());
        }
        Err(PatErr::InvalidPattern) => {
            diag_pat(out, cmd, ai, "invalid pattern");
            return Err(());
        }
    };
    /* Collect repeat operands attached to this pattern. */
    let mut reps: [RepSpec; 8] = [RepSpec::Finite(0); 8];
    let mut nreps = 0usize;
    let mut next_ai = ai + 1;
    while next_ai < cmd.argc && is_brace(cmd.argv[next_ai]) {
        match parse_rep(cmd.argv[next_ai]) {
            Some(r) => {
                if nreps >= reps.len() {
                    diag_pat(out, cmd, next_ai, "too many repeat specifications");
                    if should_cleanup(keep) { cleanup(shell, cfg); }
                    return Err(());
                }
                reps[nreps] = r;
                nreps += 1;
                next_ai += 1;
            }
            None => {
                diag_pat(out, cmd, next_ai, "invalid pattern");
                if should_cleanup(keep) { cleanup(shell, cfg); }
                return Err(());
            }
        }
    }
    let later_operand = next_ai < cmd.argc;

    if pat.kind == 0 {
        /* Line-number pattern, possibly repeated.  A repeat increments the
         * line number by the original value each time (3 {2} -> 3, 6, 9). */
        let mut occ_no: u64 = 1;
        if line_occ(cmd, ai, &pat, occ_no, 0, shell, out, cfg, quiet, elide,
                    suppress, keep, cur, out_idx, prev_line).is_err() {
            if should_cleanup(keep) { cleanup(shell, cfg); }
            return Err(());
        }
        let mut s = 0usize;
        while s < nreps {
            match reps[s] {
                RepSpec::Finite(n) => {
                    let mut k: u64 = 0;
                    while k < n {
                        k += 1;
                        occ_no += 1;
                        if line_occ(cmd, ai, &pat, occ_no, k, shell, out, cfg, quiet,
                                    elide, suppress, keep, cur, out_idx, prev_line).is_err() {
                            if should_cleanup(keep) { cleanup(shell, cfg); }
                            return Err(());
                        }
                    }
                    s += 1;
                }
                RepSpec::Star => {
                    let mut k: u64 = 0;
                    loop {
                        k += 1;
                        occ_no += 1;
                        if line_occ(cmd, ai, &pat, occ_no, k, shell, out, cfg, quiet,
                                    elide, suppress, keep, cur, out_idx, prev_line).is_err() {
                            if should_cleanup(keep) { cleanup(shell, cfg); }
                            return Err(());
                        }
                    }
                }
            }
        }
        return Ok(next_ai);
    }

    /* Regex patterns (/regex/ split or %regex% skip). */
    let parg = &cmd.argv[pat.argv_i][pat.pstart..pat.pstart + pat.plen];
    let mut spec_i = 0usize;
    let mut spec_started = false;
    let mut rem: u64 = 0;
    let mut rep_no: u64 = 0;
    let mut in_star = false;
    let mut first = true;
    loop {
        let floor = st().regex_floor;
        let search_start = if floor > *cur { floor } else { *cur };
        let m = match find_match(parg, search_start, st().nlines) {
            Ok(Some(m)) => m,
            Ok(None) => {
                /* {*} on a regex stops quietly; explicit patterns/repeats
                 * report a missing match. */
                if in_star {
                    if pat.kind == 2 && !later_operand { st().discard_final = true; }
                    break;
                }
                keep_remainder(shell, out, cfg, quiet, elide, out_idx, *cur, keep);
                if rep_no > 0 {
                    diag_pat_num(out, cmd, pat.argv_i, "match not found on repetition", rep_no);
                } else {
                    diag_pat(out, cmd, pat.argv_i, "match not found");
                }
                if should_cleanup(keep) { cleanup(shell, cfg); }
                return Err(());
            }
            Err(e) => {
                puts(out, "csplit: '");
                putb(out, cmd.argv[pat.argv_i]);
                puts(out, "': invalid regular expression: ");
                puts(out, e);
                puts(out, "\n");
                if should_cleanup(keep) { cleanup(shell, cfg); }
                return Err(());
            }
        };
        let target_i64 = m as i64 + pat.offset;
        let nlines = st().nlines;
        if target_i64 < 0 || target_i64 as usize > nlines || (target_i64 as usize) < *cur {
            keep_remainder(shell, out, cfg, quiet, elide, out_idx, *cur, keep);
            if rep_no > 0 {
                diag_pat_num(out, cmd, pat.argv_i, "line number out of range on repetition", rep_no);
            } else {
                diag_pat(out, cmd, pat.argv_i, "line number out of range");
            }
            if should_cleanup(keep) { cleanup(shell, cfg); }
            return Err(());
        }
        let target = target_i64 as usize;
        let future_occ = if first {
            reps[..nreps].iter().any(|r| match r {
                RepSpec::Star => true,
                RepSpec::Finite(n) => *n > 0,
            })
        } else if in_star {
            true
        } else {
            rem > 0 || spec_i + 1 < nreps
        };
        let future = later_operand || future_occ;
        if pat.kind == 1 {
            if suppress && future && target < nlines {
                if !emit_piece(shell, out, cfg, quiet, elide, out_idx, *cur, target) {
                    if should_cleanup(keep) { cleanup(shell, cfg); }
                    return Err(());
                }
                *cur = target + 1;
                st().regex_floor = *cur;
            } else {
                if !emit_piece(shell, out, cfg, quiet, elide, out_idx, *cur, target) {
                    if should_cleanup(keep) { cleanup(shell, cfg); }
                    return Err(());
                }
                *cur = target;
                let base = if target > m { target } else { m };
                st().regex_floor = base + 1;
            }
        } else {
            /* %regex% silently skips lines up to the match boundary. */
            *cur = target;
            let base = if target > m { target } else { m };
            st().regex_floor = base + 1;
        }
        first = false;
        /* Choose the next occurrence from the repeat specs. */
        let mut have_next = false;
        while spec_i < nreps {
            match reps[spec_i] {
                RepSpec::Finite(n) => {
                    if !spec_started {
                        spec_started = true;
                        rem = n;
                        rep_no = 0;
                    }
                    if rem > 0 {
                        rem -= 1;
                        rep_no += 1;
                        in_star = false;
                        have_next = true;
                        break;
                    }
                    spec_i += 1;
                    spec_started = false;
                }
                RepSpec::Star => {
                    rep_no += 1;
                    in_star = true;
                    have_next = true;
                    break;
                }
            }
        }
        if !have_next { break; }
    }
    Ok(next_ai)
}

pub(super) fn cmd_csplit(
    shell: &mut Shell,
    cmd: &Cmd,
    stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> i32 {
    let mut quiet = false;
    let mut elide = false;
    let mut keep = false;
    let mut suppress = false;
    let mut prefix: &[u8] = b"xx";
    let mut fmt: Option<&[u8]> = None;
    let mut digits: usize = 2;
    let mut ops: [usize; MAX_OPS] = [0; MAX_OPS];
    let mut nops = 0usize;
    let mut i = 1usize;
    let mut end_opts = false;
    while i < cmd.argc {
        let a = cmd.argv[i];
        if end_opts || a.len() < 2 || a[0] != b'-' || a == b"-" {
            if nops >= MAX_OPS {
                puts(out, "csplit: too many operands\n");
                return 1;
            }
            ops[nops] = i;
            nops += 1;
            i += 1;
            continue;
        }
        if a == b"--" {
            end_opts = true;
            i += 1;
            continue;
        }
        if a == b"--help" {
            puts(out, CSPLIT_HELP);
            return 0;
        }
        if a == b"--version" {
            puts(out, "csplit (Novus OS nsh) 1.0\n");
            return 0;
        }
        if a.len() > 2 && a[0] == b'-' && a[1] == b'-' {
            let mut name_end = 2usize;
            while name_end < a.len() && a[name_end] != b'=' { name_end += 1; }
            let name = &a[..name_end];
            let has_eq = name_end < a.len();
            let val_attached = if has_eq { Some(&a[name_end + 1..]) } else { None };
            let needs = name == b"--suffix-format" || name == b"--prefix" || name == b"--digits";
            let mut val = val_attached;
            if needs && val.is_none() {
                i += 1;
                if i >= cmd.argc {
                    puts(out, "csplit: option '");
                    putb(out, name);
                    puts(out, "' requires an argument\n");
                    try_help(out);
                    return 1;
                }
                val = Some(cmd.argv[i]);
            }
            if name == b"--keep-files" {
                if has_eq { puts(out, "csplit: option '--keep-files' doesn't allow an argument\n"); try_help(out); return 1; }
                keep = true;
            } else if name == b"--suppress-matched" {
                if has_eq { puts(out, "csplit: option '--suppress-matched' doesn't allow an argument\n"); try_help(out); return 1; }
                suppress = true;
            } else if name == b"--quiet" || name == b"--silent" {
                if has_eq { puts(out, "csplit: option '"); putb(out, name); puts(out, "' doesn't allow an argument\n"); try_help(out); return 1; }
                quiet = true;
            } else if name == b"--elide-empty-files" {
                if has_eq { puts(out, "csplit: option '--elide-empty-files' doesn't allow an argument\n"); try_help(out); return 1; }
                elide = true;
            } else if name == b"--suffix-format" {
                let v = val.unwrap();
                match validate_fmt(v) {
                    Ok(()) => { fmt = Some(v); }
                    Err(FmtErr::Missing) => { puts(out, "csplit: missing % conversion specification in suffix\n"); return 1; }
                    Err(FmtErr::Invalid(c)) => {
                        puts(out, "csplit: invalid conversion specifier in suffix: ");
                        out.write(&[c]);
                        puts(out, "\n");
                        return 1;
                    }
                    Err(FmtErr::InvalidFlags) => {
                        puts(out, "csplit: invalid flags in conversion specification: ");
                        putb(out, v);
                        puts(out, "\n");
                        return 1;
                    }
                    Err(FmtErr::TooMany) => { puts(out, "csplit: too many % conversion specifications in suffix\n"); return 1; }
                }
            } else if name == b"--prefix" {
                prefix = val.unwrap();
            } else if name == b"--digits" {
                let v = val.unwrap();
                let mut n = 0usize;
                let mut ok = !v.is_empty();
                for &c in v {
                    if !c.is_ascii_digit() { ok = false; break; }
                    n = n.saturating_mul(10).saturating_add((c - b'0') as usize);
                }
                if !ok {
                    puts(out, "csplit: invalid number: '");
                    putb(out, v);
                    puts(out, "'\n");
                    return 1;
                }
                digits = n;
            } else {
                puts(out, "csplit: unrecognized option '");
                putb(out, a);
                puts(out, "'\n");
                try_help(out);
                return 1;
            }
            i += 1;
            continue;
        }
        /* Short options (including clusters). */
        let mut k = 1usize;
        while k < a.len() {
            let c = a[k];
            if c == b's' || c == b'q' { quiet = true; k += 1; }
            else if c == b'z' { elide = true; k += 1; }
            else if c == b'k' { keep = true; k += 1; }
            else if c == b'f' || c == b'n' || c == b'b' {
                let val: &[u8];
                if k + 1 < a.len() {
                    val = &a[k + 1..];
                    k = a.len();
                } else {
                    i += 1;
                    if i >= cmd.argc {
                        puts(out, "csplit: option requires an argument -- '");
                        out.write(&[c]);
                        puts(out, "'\n");
                        try_help(out);
                        return 1;
                    }
                    val = cmd.argv[i];
                    k = a.len();
                }
                if c == b'f' {
                    prefix = val;
                } else if c == b'n' {
                    let mut n = 0usize;
                    let mut ok = !val.is_empty();
                    for &d in val {
                        if !d.is_ascii_digit() { ok = false; break; }
                        n = n.saturating_mul(10).saturating_add((d - b'0') as usize);
                    }
                    if !ok {
                        puts(out, "csplit: invalid number: '");
                        putb(out, val);
                        puts(out, "'\n");
                        return 1;
                    }
                    digits = n;
                } else {
                    match validate_fmt(val) {
                        Ok(()) => { fmt = Some(val); }
                        Err(FmtErr::Missing) => { puts(out, "csplit: missing % conversion specification in suffix\n"); return 1; }
                        Err(FmtErr::Invalid(ch)) => {
                            puts(out, "csplit: invalid conversion specifier in suffix: ");
                            out.write(&[ch]);
                            puts(out, "\n");
                            return 1;
                        }
                        Err(FmtErr::InvalidFlags) => {
                            puts(out, "csplit: invalid flags in conversion specification: ");
                            putb(out, val);
                            puts(out, "\n");
                            return 1;
                        }
                        Err(FmtErr::TooMany) => { puts(out, "csplit: too many % conversion specifications in suffix\n"); return 1; }
                    }
                }
            } else {
                puts(out, "csplit: invalid option -- '");
                out.write(&[c]);
                puts(out, "'\n");
                try_help(out);
                return 1;
            }
        }
        i += 1;
    }
    if nops == 0 {
        puts(out, "csplit: missing operand\n");
        try_help(out);
        return 1;
    }
    if nops == 1 {
        puts(out, "csplit: missing operand after '");
        putb(out, cmd.argv[ops[0]]);
        puts(out, "'\n");
        try_help(out);
        return 1;
    }
    let file_arg = cmd.argv[ops[0]];
    let spec = NamSpec { prefix, fmt, digits };
    if read_input(shell, file_arg, stdin, out).is_err() {
        return 1;
    }
    if !build_lines(st()) {
        puts(out, "csplit: too many lines (limit 4096)\n");
        return 1;
    }
    let mut cur: usize = 0;
    let mut out_idx: u64 = 0;
    let mut prev_line: u64 = 0;
    let mut op_i = 1usize;
    while op_i < nops {
        let ai = ops[op_i];
        if is_brace(cmd.argv[ai]) {
            /* A repeat without a preceding pattern is an invalid pattern. */
            diag_pat(out, cmd, ai, "invalid pattern");
            if should_cleanup(keep) { cleanup(shell, &spec); }
            return 1;
        }
        match run_group(cmd, ai, shell, out, &spec, quiet, elide, suppress, keep,
                        &mut cur, &mut out_idx, &mut prev_line) {
            Ok(next_ai) => {
                /* Advance to the operand index matching next_ai. */
                let mut found = op_i + 1;
                while found < nops && ops[found] < next_ai { found += 1; }
                op_i = found;
            }
            Err(()) => return 1,
        }
    }
    let nlines = st().nlines;
    let discard = st().discard_final;
    if !discard {
        if !emit_piece(shell, out, &spec, quiet, elide, &mut out_idx, cur, nlines) {
            if should_cleanup(keep) { cleanup(shell, &spec); }
            return 1;
        }
    }
    0
}