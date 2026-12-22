//! `unexpand`: convert spaces to tabs.
//!
//! By default only leading blanks on each line are converted; `-a` converts
//! blanks everywhere and `--first-only` forces the leading-only mode even
//! when `-a` or `-t` appears on the command line (GNU unexpand semantics).
//! `-t` uses the same tab-stop list syntax as `expand`, including `/N` and
//! `+N`. Runs of spaces and existing tabs are re-encoded greedily so the
//! resulting expanded columns are unchanged; blank runs that fall after the
//! last explicit stop are left as spaces.

use super::{to_str, Cmd, Sink, Shell, Stdin, PATH_MAX};
use super::expand::{emit_spaces, tab_error, TabStops};
use crate::fs;

const UNEXPAND_USAGE: &[u8] = b"usage: unexpand [-a] [--first-only] [-t LIST] [FILE...]\n";

fn puts(out: &mut dyn Sink, s: &str) {
    out.write(s.as_bytes());
}

fn putb(out: &mut dyn Sink, b: &[u8]) {
    out.write(b);
}

struct Unexpander {
    tabs: TabStops,
    all_blanks: bool,
    initial: bool,
    col: u64,
    run_active: bool,
    run_start: u64,
    run_end: u64,
}

impl Unexpander {
    fn flush_run(&mut self, out: &mut dyn Sink) {
        if !self.run_active {
            return;
        }
        let end = self.run_end;
        let mut c = self.run_start;
        loop {
            match self.tabs.next_after(c) {
                Some(stop) if stop <= end => {
                    out.write(b"\t");
                    c = stop;
                }
                _ => break,
            }
        }
        if c < end {
            emit_spaces(out, end - c);
        }
        self.col = end;
        self.run_active = false;
    }

    fn begin_run(&mut self) {
        if !self.run_active {
            self.run_active = true;
            self.run_start = self.col;
            self.run_end = self.col;
        }
    }

    fn feed(&mut self, data: &[u8], out: &mut dyn Sink) {
        let mut i = 0usize;
        while i < data.len() {
            let b = data[i];
            match b {
                b'\n' => {
                    self.flush_run(out);
                    out.write(b"\n");
                    self.col = 0;
                    self.initial = true;
                }
                b' ' => {
                    if self.all_blanks || self.initial {
                        self.begin_run();
                        self.col = self.col.saturating_add(1);
                        self.run_end = self.col;
                    } else {
                        out.write(b" ");
                        self.col = self.col.saturating_add(1);
                    }
                }
                b'\t' => {
                    let target = self.tabs.next_after(self.col);
                    if self.all_blanks || self.initial {
                        match target {
                            Some(stop) => {
                                self.begin_run();
                                self.col = stop;
                                self.run_end = self.col;
                            }
                            None => {
                                /* Past an explicit finite stop list: keep the
                                 * tab rather than inventing new stops. */
                                self.flush_run(out);
                                out.write(b"\t");
                                self.col = self.col.saturating_add(1);
                            }
                        }
                    } else {
                        out.write(b"\t");
                        match target {
                            Some(stop) => self.col = stop,
                            None => self.col = self.col.saturating_add(1),
                        }
                    }
                }
                b'\x08' => {
                    self.flush_run(out);
                    out.write(&[b]);
                    self.col = self.col.saturating_sub(1);
                    self.initial = false;
                }
                _ => {
                    self.flush_run(out);
                    out.write(&[b]);
                    self.col = self.col.saturating_add(1);
                    self.initial = false;
                }
            }
            i += 1;
        }
    }
}

fn unexpand_fd(u: &mut Unexpander, fd: u64, out: &mut dyn Sink) -> i32 {
    let mut buf = [0u8; 4096];
    loop {
        let r = fs::read(fd, &mut buf);
        if r < 0 {
            puts(out, "unexpand: read error\n");
            return 1;
        }
        if r == 0 {
            return 0;
        }
        u.feed(&buf[..r as usize], out);
    }
}

fn unexpand_stdin(stdin: &mut Stdin, u: &mut Unexpander, out: &mut dyn Sink) -> i32 {
    let mut buf = [0u8; 4096];
    loop {
        let n = stdin.read(&mut buf);
        if n == 0 {
            return 0;
        }
        u.feed(&buf[..n], out);
    }
}

pub(super) fn cmd_unexpand(
    shell: &mut Shell,
    cmd: &Cmd,
    stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> i32 {
    let mut tabs = TabStops::default8();
    let mut all_blanks = false;
    let mut first_only = false;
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
            if name == b"all" || name == b"first-only" {
                if eq.is_some() {
                    puts(out, "unexpand: option '--");
                    putb(out, name);
                    puts(out, "' doesn't allow an argument\n");
                    out.write(UNEXPAND_USAGE);
                    return 2;
                }
                if name == b"first-only" {
                    first_only = true;
                    all_blanks = false;
                } else if !first_only {
                    all_blanks = true;
                }
            } else if name == b"tabs" {
                let val: &[u8];
                if let Some(v) = eq {
                    val = v;
                } else if i + 1 < cmd.argc {
                    i += 1;
                    val = cmd.argv[i];
                } else {
                    puts(out, "unexpand: option '--tabs' requires an argument\n");
                    out.write(UNEXPAND_USAGE);
                    return 2;
                }
                match TabStops::parse(val) {
                    Ok(t) => tabs = t,
                    Err(e) => {
                        tab_error(out, "unexpand", e, val);
                        return 1;
                    }
                }
                if !first_only {
                    all_blanks = true;
                }
            } else {
                puts(out, "unexpand: unrecognized option '");
                putb(out, a);
                puts(out, "'\n");
                out.write(UNEXPAND_USAGE);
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
                    b'a' => {
                        if !first_only {
                            all_blanks = true;
                        }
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
                            puts(out, "unexpand: option requires an argument -- 't'\n");
                            out.write(UNEXPAND_USAGE);
                            return 2;
                        }
                        match TabStops::parse(val) {
                            Ok(t) => tabs = t,
                            Err(e) => {
                                tab_error(out, "unexpand", e, val);
                                return 1;
                            }
                        }
                        if !first_only {
                            all_blanks = true;
                        }
                        j = a.len();
                    }
                    _ => {
                        puts(out, "unexpand: invalid option -- '");
                        out.write(&[ch]);
                        puts(out, "'\n");
                        out.write(UNEXPAND_USAGE);
                        return 2;
                    }
                }
            }
            i += 1;
            continue;
        }
        if nfiles >= files.len() {
            puts(out, "unexpand: too many files\n");
            return 1;
        }
        files[nfiles] = a;
        nfiles += 1;
        i += 1;
    }

    let mut u = Unexpander {
        tabs,
        all_blanks,
        initial: true,
        col: 0,
        run_active: false,
        run_start: 0,
        run_end: 0,
    };
    if nfiles == 0 {
        let rc = unexpand_stdin(stdin, &mut u, out);
        u.flush_run(out);
        return rc;
    }
    let mut status = 0;
    let mut k = 0usize;
    while k < nfiles {
        let a = files[k];
        if a == b"-" {
            let rc = unexpand_stdin(stdin, &mut u, out);
            if rc != 0 {
                status = rc;
            }
            k += 1;
            continue;
        }
        let mut abs = [0u8; PATH_MAX];
        let n = shell.abs_path(a, &mut abs);
        if n == 0 {
            puts(out, "unexpand: bad path\n");
            status = 1;
            k += 1;
            continue;
        }
        let ap = to_str(&abs[..n]);
        match fs::stat(ap) {
            Some(st) if st.mode == fs::MODE_DIR => {
                puts(out, "unexpand: ");
                putb(out, a);
                puts(out, ": is a directory\n");
                status = 1;
                k += 1;
                continue;
            }
            None => {
                puts(out, "unexpand: ");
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
                puts(out, "unexpand: ");
                putb(out, a);
                puts(out, ": no such file\n");
                status = 1;
                k += 1;
                continue;
            }
        };
        let rc = unexpand_fd(&mut u, fd, out);
        fs::close(fd);
        if rc != 0 {
            status = rc;
        }
        k += 1;
    }
    u.flush_run(out);
    status
}
