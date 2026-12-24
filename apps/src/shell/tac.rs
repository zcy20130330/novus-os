//! `tac`: write each file with records in reverse order.
//!
//! Records are delimited by a separator string (newline by default).  In the
//! default mode the separator is attached to the record before it; `-b` keeps
//! it at the start of the following record.  Regular files are scanned
//! backwards with `pread` so arbitrary sizes work without a heap; stdin is
//! collected in a fixed 256 KiB buffer.

use super::{to_str, Cmd, Sink, Shell, Stdin, MAX_ARGS, PATH_MAX};
use crate::fs;
use core::cell::UnsafeCell;

const TAC_BUF_SIZE: usize = 256 * 1024;
struct TacBuf(UnsafeCell<[u8; TAC_BUF_SIZE]>);
unsafe impl Sync for TacBuf {}
static TAC_BUF: TacBuf = TacBuf(UnsafeCell::new([0u8; TAC_BUF_SIZE]));

const TAC_HELP: &str =
    "Usage: tac [OPTION]... [FILE]...\nWrite each FILE to standard output, last line first.\n\nWith no FILE, or when FILE is -, read standard input.\n\n  -b, --before             attach the separator before instead of after\n  -r, --regex              interpret the separator as a regular expression\n  -s, --separator=STRING   use STRING as the separator instead of newline\n      --help     display this help and exit\n      --version  output version information and exit\n";

fn puts(out: &mut dyn Sink, s: &str) { out.write(s.as_bytes()); }
fn putb(out: &mut dyn Sink, b: &[u8]) { out.write(b); }

fn find_prev_mem(data: &[u8], upto: usize, sep: &[u8]) -> Option<usize> {
    let k = sep.len();
    if k == 0 || upto < k { return None; }
    let mut m = upto - k + 1;
    while m > 0 {
        m -= 1;
        if &data[m..m + k] == sep { return Some(m); }
    }
    None
}

fn tac_mem(data: &[u8], sep: &[u8], before: bool, out: &mut dyn Sink) {
    let len = data.len();
    let k = sep.len();
    if len == 0 { return; }
    if k == 0 || k > len {
        out.write(data);
        return;
    }
    if before {
        let mut region_end = len;
        let mut search_limit = len;
        let mut tail = true;
        loop {
            match find_prev_mem(data, search_limit, sep) {
                Some(m) => {
                    if tail {
                        out.write(&data[m..len]);
                        tail = false;
                    } else {
                        out.write(&data[m..region_end]);
                    }
                    region_end = m;
                    search_limit = m;
                }
                None => {
                    out.write(&data[0..region_end]);
                    break;
                }
            }
        }
    } else {
        match find_prev_mem(data, len, sep) {
            Some(m) => {
                let tail = &data[m + k..len];
                if !tail.is_empty() { out.write(tail); }
                let mut region_end = m + k;
                let mut search_limit = m;
                loop {
                    match find_prev_mem(data, search_limit, sep) {
                        Some(p) => {
                            out.write(&data[p + k..region_end]);
                            region_end = p + k;
                            search_limit = p;
                        }
                        None => {
                            out.write(&data[0..region_end]);
                            break;
                        }
                    }
                }
            }
            None => out.write(data),
        }
    }
}

fn copy_range(fd: u64, mut start: usize, end: usize, out: &mut dyn Sink) -> bool {
    let mut buf = [0u8; fs::IO_MAX];
    while start < end {
        let want = core::cmp::min(buf.len(), end - start);
        let n = fs::pread(fd, &mut buf[..want], start as i64);
        if n <= 0 { return false; }
        out.write(&buf[..n as usize]);
        start += n as usize;
    }
    true
}

/// Largest separator occurrence starting such that m + k <= upto.
fn find_prev_fd(fd: u64, upto: usize, sep: &[u8]) -> Option<usize> {
    let k = sep.len();
    if k == 0 || upto < k || k >= fs::IO_MAX { return None; }
    let mut hi = upto;
    let mut buf = [0u8; fs::IO_MAX];
    loop {
        let bs = hi.saturating_sub(buf.len());
        let span = hi - bs;
        let n = fs::pread(fd, &mut buf[..span], bs as i64);
        if n <= 0 { return None; }
        let n = n as usize;
        if n >= k {
            let mut m = n - k + 1;
            while m > 0 {
                m -= 1;
                if &buf[m..m + k] == sep {
                    // Make sure this match was not already looked at in a
                    // previous (right-hand) window? Since windows move left
                    // and match positions decrease, only matches < previous
                    // window start are new; caller guarantees `upto` shrinks.
                    return Some(bs + m);
                }
            }
        }
        if bs == 0 { return None; }
        // Keep k-1 bytes of overlap so separators crossing the boundary are
        // found in the next window.
        hi = bs + k - 1;
    }
}

fn tac_fd(fd: u64, len: usize, sep: &[u8], before: bool, out: &mut dyn Sink) -> bool {
    let k = sep.len();
    if len == 0 { return true; }
    if k == 0 { return copy_range(fd, 0, len, out); }
    if before {
        let mut region_end = len;
        let mut search_limit = len;
        let mut tail = true;
        loop {
            match find_prev_fd(fd, search_limit, sep) {
                Some(m) => {
                    if tail {
                        if !copy_range(fd, m, len, out) { return false; }
                        tail = false;
                    } else if !copy_range(fd, m, region_end, out) { return false; }
                    region_end = m;
                    if m == 0 { return true; }
                    search_limit = m;
                }
                None => return copy_range(fd, 0, region_end, out),
            }
        }
    } else {
        match find_prev_fd(fd, len, sep) {
            Some(m) => {
                if m + k < len {
                    if !copy_range(fd, m + k, len, out) { return false; }
                }
                let mut region_end = m + k;
                let mut search_limit = m;
                loop {
                    match find_prev_fd(fd, search_limit, sep) {
                        Some(p) => {
                            if !copy_range(fd, p + k, region_end, out) { return false; }
                            region_end = p + k;
                            /* A separator at offset zero is the terminator of
                             * a leading (possibly empty) record. In default
                             * mode it belongs to that record and must be
                             * copied after the records that follow it; the
                             * old early return dropped it (e.g. "\na\n"
                             * produced "a\n" instead of "a\n\n"). */
                            if p == 0 { return copy_range(fd, 0, region_end, out); }
                            search_limit = p;
                        }
                        None => return copy_range(fd, 0, region_end, out),
                    }
                }
            }
            None => return copy_range(fd, 0, len, out),
        }
    }
}

fn diag(out: &mut dyn Sink, msg: &str, name: &[u8], tail: &str) {
    puts(out, "tac: ");
    puts(out, msg);
    puts(out, "'");
    putb(out, name);
    puts(out, "'");
    if !tail.is_empty() {
        puts(out, tail);
    }
    puts(out, "\n");
}

fn tac_stdin(stdin: &mut Stdin, sep: &[u8], before: bool, out: &mut dyn Sink) -> bool {
    let buf = unsafe { &mut *TAC_BUF.0.get() };
    let mut len = 0usize;
    loop {
        if len == buf.len() {
            // Drain one more byte to distinguish exactly-full from overflow.
            let mut one = [0u8; 1];
            if stdin.read(&mut one) > 0 {
                puts(out, "tac: stdin: input too large (limit 262144 bytes)\n");
                return false;
            }
            break;
        }
        let n = stdin.read(&mut buf[len..]);
        if n == 0 { break; }
        len += n;
    }
    tac_mem(&buf[..len], sep, before, out);
    true
}

fn tac_file(shell: &Shell, name: &[u8], sep: &[u8], before: bool, out: &mut dyn Sink) -> bool {
    let mut abs = [0u8; PATH_MAX];
    let n = shell.abs_path(name, &mut abs);
    if n == 0 {
        diag(out, "failed to open ", name, " for reading: No such file or directory");
        return false;
    }
    let ap = to_str(&abs[..n]);
    let st = match fs::stat(ap) {
        Some(s) => s,
        None => {
            diag(out, "failed to open ", name, " for reading: No such file or directory");
            return false;
        }
    };
    if st.mode == fs::MODE_DIR {
        puts(out, "tac: ");
        putb(out, name);
        puts(out, ": read error: Is a directory\n");
        return false;
    }
    let fd = match fs::open(ap, false) {
        Some(f) => f,
        None => {
            diag(out, "failed to open ", name, " for reading: Permission denied");
            return false;
        }
    };
    let ok = tac_fd(fd, st.size as usize, sep, before, out);
    fs::close(fd);
    if !ok {
        puts(out, "tac: ");
        putb(out, name);
        puts(out, ": read error\n");
    }
    ok
}

pub(super) fn cmd_tac(shell: &mut Shell, cmd: &Cmd, stdin: &mut Stdin, out: &mut dyn Sink) -> i32 {
    let mut before = false;
    let mut regex = false;
    let mut sep: &[u8] = b"\n";
    let mut ops = [0usize; MAX_ARGS];
    let mut nops = 0usize;
    let mut i = 1usize;
    let mut only_ops = false;
    while i < cmd.argc {
        let a = cmd.argv[i];
        if !only_ops && a == b"--" { only_ops = true; i += 1; continue; }
        if !only_ops && a.len() > 2 && a[0] == b'-' && a[1] == b'-' {
            let body = &a[2..];
            let mut eq = None;
            let mut q = 0usize;
            while q < body.len() { if body[q] == b'=' { eq = Some(q); break; } q += 1; }
            let key = match eq { Some(q) => &body[..q], None => body };
            if key.is_empty() {
                puts(out, "tac: unrecognized option '--'\nTry 'tac --help' for more information.\n");
                return 1;
            }
            let cands: [(&[u8], &[u8]); 4] = [
                (b"before", b"before"), (b"regex", b"regex"),
                (b"separator", b"separator"), (b"help", b"help"),
            ];
            let mut hit: Option<&[u8]> = None;
            let mut ambiguous = false;
            for &(name, _) in &cands {
                if name.starts_with(key) {
                    if hit.is_some() { ambiguous = true; } else { hit = Some(name); }
                }
            }
            if b"version".starts_with(key) {
                if hit.is_some() { ambiguous = true; } else { hit = Some(b"version"); }
            }
            if ambiguous || hit.is_none() {
                puts(out, "tac: ");
                if ambiguous { puts(out, "option '--"); putb(out, body); puts(out, "' is ambiguous\n"); }
                else { puts(out, "unrecognized option '--"); putb(out, body); puts(out, "'\n"); }
                puts(out, "Try 'tac --help' for more information.\n");
                return 1;
            }
            let name = hit.unwrap();
            if name == b"help" || name == b"version" {
                if eq.is_some() {
                    puts(out, "tac: option '--"); putb(out, name);
                    puts(out, "' doesn't allow an argument\nTry 'tac --help' for more information.\n");
                    return 1;
                }
                if name == b"help" { puts(out, TAC_HELP); }
                else { puts(out, "tac (Novus OS nsh) 1.0\n"); }
                return 0;
            }
            if name == b"separator" {
                if let Some(q) = eq { sep = &body[q + 1..]; }
                else {
                    if i + 1 >= cmd.argc {
                        puts(out, "tac: option '--separator' requires an argument\nTry 'tac --help' for more information.\n");
                        return 1;
                    }
                    i += 1;
                    sep = cmd.argv[i];
                }
            } else {
                if eq.is_some() {
                    puts(out, "tac: option '--"); putb(out, name);
                    puts(out, "' doesn't allow an argument\nTry 'tac --help' for more information.\n");
                    return 1;
                }
                if name == b"before" { before = true; } else { regex = true; }
            }
            i += 1;
            continue;
        }
        if !only_ops && a.len() >= 2 && a[0] == b'-' && a != b"-" {
            let mut q = 1usize;
            while q < a.len() {
                match a[q] {
                    b'b' => before = true,
                    b'r' => regex = true,
                    b's' => {
                        if q + 1 < a.len() { sep = &a[q + 1..]; }
                        else {
                            if i + 1 >= cmd.argc {
                                puts(out, "tac: option requires an argument -- 's'\nTry 'tac --help' for more information.\n");
                                return 1;
                            }
                            i += 1;
                            sep = cmd.argv[i];
                        }
                        break;
                    }
                    ch => {
                        puts(out, "tac: invalid option -- '");
                        out.write(&[ch]);
                        puts(out, "'\nTry 'tac --help' for more information.\n");
                        return 1;
                    }
                }
                q += 1;
            }
            i += 1;
            continue;
        }
        ops[nops] = i;
        nops += 1;
        i += 1;
    }
    if regex {
        puts(out, "tac: regular expression separators (-r) are not supported\n");
        return 1;
    }
    if sep.len() >= fs::IO_MAX {
        puts(out, "tac: separator too long (limit 4095 bytes)\n");
        return 1;
    }
    if nops == 0 {
        return if tac_stdin(stdin, sep, before, out) { 0 } else { 1 };
    }
    let mut rc = 0;
    for k in 0..nops {
        let name = cmd.argv[ops[k]];
        if name == b"-" {
            if !tac_stdin(stdin, sep, before, out) { rc = 1; }
        } else if !tac_file(shell, name, sep, before, out) {
            rc = 1;
        }
    }
    rc
}
