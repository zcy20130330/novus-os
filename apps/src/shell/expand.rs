//! `expand`: convert tabs to spaces.
//!
//! Tabs advance to the next tab stop, eight columns apart by default. `-t`
//! accepts a comma/whitespace separated stop list, including the `/N` and
//! `+N` repeat forms: `/N` repeats every N columns aligned to the origin,
//! `+N` repeats every N columns after the last explicit stop. With `-i`,
//! tabs after a non-blank byte on the same line are copied through unchanged.
//! Newline resets the column counter and backspace decrements it; other bytes
//! (including carriage return) advance it by one column, matching GNU expand.

use super::{to_str, Cmd, Sink, Shell, Stdin, PATH_MAX};
use crate::fs;

const EXPAND_USAGE: &[u8] = b"usage: expand [-i] [-t LIST] [FILE...]\n";
pub(super) const MAX_TABS: usize = 64;
const MAX_TAB_STOP: u64 = 65536;

#[derive(Clone, Copy)]
pub(super) enum TabError {
    Zero,
    Ascending,
    TooMany,
    TooLarge,
    Invalid,
}

#[derive(Clone, Copy)]
pub(super) struct TabStops {
    stops: [u64; MAX_TABS],
    n: usize,
    rep_start: u64,
    rep_step: u64,
}

impl TabStops {
    pub(super) fn default8() -> Self {
        TabStops { stops: [0; MAX_TABS], n: 0, rep_start: 8, rep_step: 8 }
    }

    /// First tab stop strictly greater than `col`, if there is one.
    pub(super) fn next_after(&self, col: u64) -> Option<u64> {
        let mut best: Option<u64> = None;
        let mut i = 0usize;
        while i < self.n {
            let s = self.stops[i];
            if s > col {
                best = Some(s);
                break;
            }
            i += 1;
        }
        if self.rep_step > 0 {
            let cand = if col < self.rep_start {
                self.rep_start
            } else {
                let k = (col - self.rep_start) / self.rep_step + 1;
                self.rep_start.saturating_add(k.saturating_mul(self.rep_step))
            };
            if cand > col {
                match best {
                    Some(b) if b < cand => {}
                    _ => best = Some(cand),
                }
            }
        }
        best
    }

    /// Like `next_after`, but also reports GNU's `last_tab` flag when the
    /// column is past a finite explicit stop list with no `/N` or `+N`
    /// continuation.  `unexpand` turns conversion off for the rest of the
    /// line in that case.
    pub(super) fn next_with_last(&self, col: u64) -> (u64, bool) {
        let mut i = 0usize;
        while i < self.n {
            if self.stops[i] > col {
                return (self.stops[i], false);
            }
            i += 1;
        }
        if self.rep_step > 0 {
            let cand = if col < self.rep_start {
                self.rep_start
            } else {
                let k = (col - self.rep_start) / self.rep_step + 1;
                self.rep_start.saturating_add(k.saturating_mul(self.rep_step))
            };
            return (cand, false);
        }
        (col.saturating_add(1), true)
    }

    /// Parse a `--tabs` list. Empty lists mean the default eight-column
    /// stops, matching GNU expand/unexpand.
    pub(super) fn parse(list: &[u8]) -> Result<Self, TabError> {
        let mut out = TabStops { stops: [0; MAX_TABS], n: 0, rep_start: 0, rep_step: 0 };
        let mut saw_stop = false;
        let mut saw_repeat = false;
        let mut last = 0u64;
        let mut i = 0usize;
        while i < list.len() {
            while i < list.len() && (list[i] == b',' || list[i] == b' ' || list[i] == b'\t') {
                i += 1;
            }
            if i >= list.len() {
                break;
            }
            let start = i;
            while i < list.len() && list[i] != b',' && list[i] != b' ' && list[i] != b'\t' {
                i += 1;
            }
            let tok = &list[start..i];
            let (prefix, digits): (u8, &[u8]) = if tok[0] == b'/' || tok[0] == b'+' {
                (tok[0], &tok[1..])
            } else {
                (0, tok)
            };
            if digits.is_empty() {
                return Err(TabError::Invalid);
            }
            let mut v: u64 = 0;
            let mut k = 0usize;
            while k < digits.len() {
                let b = digits[k];
                if b < b'0' || b > b'9' {
                    return Err(TabError::Invalid);
                }
                v = v.saturating_mul(10).saturating_add((b - b'0') as u64);
                if v > MAX_TAB_STOP {
                    return Err(TabError::TooLarge);
                }
                k += 1;
            }
            if v == 0 {
                return Err(TabError::Zero);
            }
            if prefix == 0 {
                if saw_repeat {
                    return Err(TabError::Invalid);
                }
                if out.n >= MAX_TABS {
                    return Err(TabError::TooMany);
                }
                if saw_stop && v <= last {
                    return Err(TabError::Ascending);
                }
                out.stops[out.n] = v;
                out.n += 1;
                saw_stop = true;
                last = v;
            } else {
                if saw_repeat {
                    return Err(TabError::Invalid);
                }
                saw_repeat = true;
                out.rep_step = v;
                if prefix == b'/' {
                    if saw_stop {
                        out.rep_start = (last / v + 1) * v;
                    } else {
                        out.rep_start = v;
                    }
                } else if saw_stop {
                    out.rep_start = last + v;
                } else {
                    out.rep_start = v;
                }
            }
        }
        if !saw_stop && !saw_repeat {
            return Ok(TabStops::default8());
        }
        if saw_stop && !saw_repeat && out.n == 1 {
            /* A single size means every N columns. */
            out.rep_start = last;
            out.rep_step = last;
        }
        Ok(out)
    }
}

fn puts(out: &mut dyn Sink, s: &str) {
    out.write(s.as_bytes());
}

fn putb(out: &mut dyn Sink, b: &[u8]) {
    out.write(b);
}

pub(super) fn emit_spaces(out: &mut dyn Sink, mut n: u64) {
    const SPACES: &[u8] = b"                ";
    while n > 0 {
        let take = if n > SPACES.len() as u64 { SPACES.len() } else { n as usize };
        out.write(&SPACES[..take]);
        n -= take as u64;
    }
}

struct Expander {
    tabs: TabStops,
    initial_only: bool,
    col: u64,
    leading: bool,
}

impl Expander {
    fn feed(&mut self, data: &[u8], out: &mut dyn Sink) {
        let mut i = 0usize;
        while i < data.len() {
            let b = data[i];
            match b {
                b'\n' => {
                    out.write(b"\n");
                    self.col = 0;
                    self.leading = true;
                }
                b'\t' => {
                    let target = match self.tabs.next_after(self.col) {
                        Some(t) => t,
                        None => self.col.saturating_add(1),
                    };
                    if !self.initial_only || self.leading {
                        emit_spaces(out, target - self.col);
                    } else {
                        out.write(b"\t");
                    }
                    self.col = target;
                }
                b'\x08' => {
                    out.write(&[b]);
                    self.col = self.col.saturating_sub(1);
                    self.leading = false;
                }
                b' ' => {
                    out.write(&[b]);
                    self.col = self.col.saturating_add(1);
                }
                _ => {
                    out.write(&[b]);
                    self.col = self.col.saturating_add(1);
                    self.leading = false;
                }
            }
            i += 1;
        }
    }
}

fn expand_fd(exp: &mut Expander, fd: u64, out: &mut dyn Sink) -> i32 {
    let mut buf = [0u8; 4096];
    loop {
        let r = fs::read(fd, &mut buf);
        if r < 0 {
            puts(out, "expand: read error\n");
            return 1;
        }
        if r == 0 {
            return 0;
        }
        exp.feed(&buf[..r as usize], out);
    }
}

fn expand_stdin(stdin: &mut Stdin, exp: &mut Expander, out: &mut dyn Sink) -> i32 {
    let mut buf = [0u8; 4096];
    loop {
        let n = stdin.read(&mut buf);
        if n == 0 {
            return 0;
        }
        exp.feed(&buf[..n], out);
    }
}

pub(super) fn tab_error(out: &mut dyn Sink, prog: &str, kind: TabError, raw: &[u8]) {
    match kind {
        TabError::Zero => {
            puts(out, prog);
            puts(out, ": tab size cannot be 0\n");
        }
        TabError::Ascending => {
            puts(out, prog);
            puts(out, ": tab sizes must be ascending\n");
        }
        TabError::TooMany => {
            puts(out, prog);
            puts(out, ": too many tab stops\n");
        }
        TabError::TooLarge => {
            puts(out, prog);
            puts(out, ": tab size too large\n");
        }
        TabError::Invalid => {
            puts(out, prog);
            puts(out, ": tab size contains invalid character(s): '");
            putb(out, raw);
            puts(out, "'\n");
        }
    }
}

fn parse_tabs_arg(
    out: &mut dyn Sink,
    prog: &str,
    raw: &[u8],
) -> Option<TabStops> {
    match TabStops::parse(raw) {
        Ok(t) => Some(t),
        Err(e) => {
            tab_error(out, prog, e, raw);
            None
        }
    }
}

pub(super) fn cmd_expand(
    shell: &mut Shell,
    cmd: &Cmd,
    stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> i32 {
    let mut tabs = TabStops::default8();
    let mut initial_only = false;
    let mut files: [&[u8]; 64] = [b""; 64];
    let mut nfiles = 0usize;
    let mut i = 1usize;
    let mut only_operands = false;
    while i < cmd.argc {
        let a = cmd.argv[i];
        if !only_operands && a == b"--" {
            only_operands = true;
            i += 1;
            continue;
        }
        if !only_operands && a.len() > 1 && a[0] == b'-' && a[1] == b'-' {
            let body = &a[2..];
            let mut eq_at = None;
            let mut k = 0;
            while k < body.len() {
                if body[k] == b'=' {
                    eq_at = Some(k);
                    break;
                }
                k += 1;
            }
            let name: &[u8] = match eq_at {
                Some(k) => &body[..k],
                None => body,
            };
            let eq: Option<&[u8]> = match eq_at {
                Some(k) => Some(&body[k + 1..]),
                None => None,
            };
            if name == b"initial" {
                if eq.is_some() {
                    puts(out, "expand: option '--initial' doesn't allow an argument\n");
                    out.write(EXPAND_USAGE);
                    return 2;
                }
                initial_only = true;
            } else if name == b"tabs" {
                let val: &[u8];
                if let Some(v) = eq {
                    val = v;
                } else if i + 1 < cmd.argc {
                    i += 1;
                    val = cmd.argv[i];
                } else {
                    puts(out, "expand: option '--tabs' requires an argument\n");
                    out.write(EXPAND_USAGE);
                    return 2;
                }
                match parse_tabs_arg(out, "expand", val) {
                    Some(t) => tabs = t,
                    None => return 1,
                }
            } else {
                puts(out, "expand: unrecognized option '");
                putb(out, a);
                puts(out, "'\n");
                out.write(EXPAND_USAGE);
                return 2;
            }
            i += 1;
            continue;
        }
        if !only_operands && a.len() >= 2 && a[0] == b'-' {
            let mut j = 1usize;
            while j < a.len() {
                let ch = a[j];
                match ch {
                    b'i' => {
                        initial_only = true;
                        j += 1;
                    }
                    b't' => {
                        let val: &[u8];
                        if j + 1 < a.len() {
                            val = &a[j + 1..];
                        } else if i + 1 < cmd.argc {
                            i += 1;
                            val = cmd.argv[i];
                        } else {
                            puts(out, "expand: option requires an argument -- 't'\n");
                            out.write(EXPAND_USAGE);
                            return 2;
                        }
                        match parse_tabs_arg(out, "expand", val) {
                            Some(t) => tabs = t,
                            None => return 1,
                        }
                        j = a.len();
                    }
                    _ => {
                        puts(out, "expand: invalid option -- '");
                        out.write(&[ch]);
                        puts(out, "'\n");
                        out.write(EXPAND_USAGE);
                        return 2;
                    }
                }
            }
            i += 1;
            continue;
        }
        if nfiles >= files.len() {
            puts(out, "expand: too many files\n");
            return 1;
        }
        files[nfiles] = a;
        nfiles += 1;
        i += 1;
    }

    let mut exp = Expander {
        tabs,
        initial_only,
        col: 0,
        leading: true,
    };
    if nfiles == 0 {
        return expand_stdin(stdin, &mut exp, out);
    }
    let mut status = 0;
    let mut k = 0usize;
    while k < nfiles {
        let a = files[k];
        if a == b"-" {
            let rc = expand_stdin(stdin, &mut exp, out);
            if rc != 0 {
                status = rc;
            }
            k += 1;
            continue;
        }
        let mut abs = [0u8; PATH_MAX];
        let n = shell.abs_path(a, &mut abs);
        if n == 0 {
            puts(out, "expand: bad path\n");
            status = 1;
            k += 1;
            continue;
        }
        let ap = to_str(&abs[..n]);
        match fs::stat(ap) {
            Some(st) if st.mode == fs::MODE_DIR => {
                puts(out, "expand: ");
                putb(out, a);
                puts(out, ": is a directory\n");
                status = 1;
                k += 1;
                continue;
            }
            None => {
                puts(out, "expand: ");
                putb(out, a);
                puts(out, ": no such file\n");
                status = 1;
                k += 1;
                continue;
            }
            Some(_) => {}
        }
        let fd = match fs::open(ap, false) {
            Some(f) => f,
            None => {
                puts(out, "expand: ");
                putb(out, a);
                puts(out, ": no such file\n");
                status = 1;
                k += 1;
                continue;
            }
        };
        let rc = expand_fd(&mut exp, fd, out);
        fs::close(fd);
        if rc != 0 {
            status = rc;
        }
        k += 1;
    }
    status
}
