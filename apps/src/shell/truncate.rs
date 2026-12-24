//! `truncate`: shrink or extend files to a specified size.
//!
//! Supports `-c/--no-create`, `-o/--io-blocks` (4096-byte blocks),
//! `-r/--reference=FILE`, and GNU size expressions with `+ - < > / %`
//! modifiers and decimal/binary unit suffixes.

use super::{to_str, Cmd, Sink, Shell, MAX_ARGS, PATH_MAX};
use crate::fs;

const TRUNC_HELP: &str =
    "Usage: truncate OPTION... FILE...\nShrink or extend the size of each FILE to the specified size\n\nA FILE argument that does not exist is created.\n\n  -c, --no-create        do not create any files\n  -o, --io-blocks        treat SIZE as number of IO blocks instead of bytes\n  -r, --reference=RFILE  base size on RFILE\n  -s, --size=SIZE        set or adjust the file size by SIZE bytes\n      --help     display this help and exit\n      --version  output version information and exit\n";

const TRUNC_BLOCK: u64 = 4096;

fn puts(out: &mut dyn Sink, s: &str) { out.write(s.as_bytes()); }
fn putb(out: &mut dyn Sink, b: &[u8]) { out.write(b); }

fn diag_name(out: &mut dyn Sink, prefix: &str, name: &[u8], tail: &str) {
    puts(out, "truncate: ");
    puts(out, prefix);
    puts(out, "'");
    putb(out, name);
    puts(out, "'");
    puts(out, tail);
    puts(out, "\n");
}

enum SuffixMult {
    Valid(u64),
    Overflow,
    Invalid,
}

fn suffix_mult(s: &[u8]) -> SuffixMult {
    if s.is_empty() { return SuffixMult::Valid(1); }
    if s.len() != 1 && s.len() != 2 && s.len() != 3 { return SuffixMult::Invalid; }
    let base = s[0];
    let power = match base {
        b'K' | b'k' => 1u32,
        b'M' | b'm' => 2,
        b'G' | b'g' => 3,
        b'T' | b't' => 4,
        b'P' | b'p' => 5,
        b'E' | b'e' => 6,
        b'Z' | b'z' => 7,
        b'Y' | b'y' => 8,
        _ => return SuffixMult::Invalid,
    };
    let mult_base: u64 = if s.len() == 1 {
        1024
    } else if s.len() == 2 && s[1] == b'B' {
        1000
    } else if s.len() == 3 && s[1] == b'i' && s[2] == b'B' {
        1024
    } else { return SuffixMult::Invalid; };
    let mut r = 1u64;
    let mut p = power;
    while p > 0 {
        /* Z/Y multipliers exceed 64 bits; that is a numeric overflow when
         * the coefficient is nonzero, but "0Z" is still accepted as zero. */
        r = match r.checked_mul(mult_base) {
            Some(v) => v,
            None => return SuffixMult::Overflow,
        };
        p -= 1;
    }
    SuffixMult::Valid(r)
}

enum Mode { Set, Add, Sub, AtMost, AtLeast, RoundDown, RoundUp }

struct SizeSpec { mode: Mode, value: u64 }

fn invalid_number(out: &mut dyn Sink, arg: &[u8]) {
    diag_name(out, "Invalid number: ", arg, "");
}

fn overflow_number(out: &mut dyn Sink, arg: &[u8]) {
    diag_name(out, "Invalid number: ", arg, ": Value too large for defined data type");
}

fn parse_size(arg: &[u8], io_blocks: bool, out: &mut dyn Sink) -> Option<SizeSpec> {
    let mut s = arg;
    while !s.is_empty() && (s[0] == b' ' || s[0] == b'\t') { s = &s[1..]; }
    if s.is_empty() { invalid_number(out, s); return None; }
    /* The diagnostic quotes the number after leading blanks and any
     * comparison/rounding operator (< > / %), but keeps a + or - sign:
     * GNU's xstrtoumax sees "+5Z" as one number, while "<5Z" strips '<'. */
    let mut diag = s;
    let mut mode = Mode::Set;
    let mut had_sign = false;
    match s[0] {
        b'+' | b'-' => {
            mode = if s[0] == b'+' { Mode::Add } else { Mode::Sub };
            had_sign = true;
            s = &s[1..];
            if s.is_empty() || !(s[0] >= b'0' && s[0] <= b'9') {
                invalid_number(out, diag);
                return None;
            }
        }
        b'<' | b'>' | b'/' | b'%' => {
            mode = match s[0] {
                b'<' => Mode::AtMost, b'>' => Mode::AtLeast,
                b'/' => Mode::RoundDown, _ => Mode::RoundUp,
            };
            s = &s[1..];
            while !s.is_empty() && (s[0] == b' ' || s[0] == b'\t') { s = &s[1..]; }
            diag = s;
            if s.is_empty() || (s[0] == b'+' || s[0] == b'-') {
                if !s.is_empty() && (s[0] == b'+' || s[0] == b'-') {
                    puts(out, "truncate: multiple relative modifiers specified\nTry 'truncate --help' for more information.\n");
                    return None;
                }
                invalid_number(out, diag);
                return None;
            }
        }
        _ => {}
    }
    let mut val: u64 = 0;
    let mut any = false;
    let mut overflow = false;
    while !s.is_empty() && s[0] >= b'0' && s[0] <= b'9' {
        any = true;
        let d = (s[0] - b'0') as u64;
        match val.checked_mul(10).and_then(|v| v.checked_add(d)) {
            Some(v) => val = v,
            None => overflow = true,
        }
        s = &s[1..];
    }
    let sm = suffix_mult(s);
    if let SuffixMult::Invalid = sm {
        invalid_number(out, diag);
        return None;
    }
    if !any {
        /* GNU accepts a bare scale ("K", "MiB") as one unit, but not after
         * a + or - sign ("+K" is an invalid number). */
        if had_sign {
            invalid_number(out, diag);
            return None;
        }
        match sm {
            SuffixMult::Valid(_) => { val = 1; }
            SuffixMult::Overflow => { overflow_number(out, diag); return None; }
            SuffixMult::Invalid => unreachable!(),
        }
    }
    let mult = match sm {
        SuffixMult::Valid(m) => m,
        SuffixMult::Overflow => {
            /* 0Z/0Y are zero regardless of the overflowing multiplier. */
            if overflow || val != 0 {
                overflow_number(out, diag);
                return None;
            }
            1
        }
        SuffixMult::Invalid => unreachable!(),
    };
    if overflow {
        overflow_number(out, diag);
        return None;
    }
    val = match val.checked_mul(mult) {
        Some(v) => v,
        None => { overflow_number(out, diag); return None; }
    };
    if io_blocks {
        val = match val.checked_mul(TRUNC_BLOCK) {
            Some(v) => v,
            None => { overflow_number(out, diag); return None; }
        };
    }
    Some(SizeSpec { mode, value: val })
}

fn apply_size(cur: u64, spec: &SizeSpec, out: &mut dyn Sink) -> Option<u64> {
    match spec.mode {
        Mode::Set => Some(spec.value),
        Mode::Add => cur.checked_add(spec.value),
        Mode::Sub => Some(cur.saturating_sub(spec.value)),
        Mode::AtMost => Some(core::cmp::min(cur, spec.value)),
        Mode::AtLeast => Some(core::cmp::max(cur, spec.value)),
        Mode::RoundDown => {
            if spec.value == 0 { puts(out, "truncate: division by zero\n"); return None; }
            Some(cur - cur % spec.value)
        }
        Mode::RoundUp => {
            if spec.value == 0 { puts(out, "truncate: division by zero\n"); return None; }
            if cur % spec.value == 0 { Some(cur) }
            else {
                (cur / spec.value).checked_add(1).and_then(|q| q.checked_mul(spec.value))
            }
        }
    }
}

fn errno_text(code: i64) -> &'static str {
    match code {
        crate::sys::SVC_ENOENT => "No such file or directory",
        crate::sys::SVC_EISDIR => "Is a directory",
        crate::sys::SVC_ENOTDIR => "Not a directory",
        crate::sys::SVC_EACCES => "Permission denied",
        crate::sys::SVC_EFBIG => "File too large",
        _ => "Invalid argument",
    }
}

fn opt_error(out: &mut dyn Sink, name: &[u8]) {
    puts(out, "truncate: unrecognized option '--");
    putb(out, name);
    puts(out, "'\nTry 'truncate --help' for more information.\n");
}

pub(super) fn cmd_truncate(shell: &mut Shell, cmd: &Cmd, _stdin: &mut super::Stdin, out: &mut dyn Sink) -> i32 {
    let mut no_create = false;
    let mut io_blocks = false;
    let mut reference: Option<&[u8]> = None;
    let mut size_arg: Option<&[u8]> = None;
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
                opt_error(out, b"-");
                return 1;
            }
            let cands: [&[u8]; 5] = [b"no-create", b"io-blocks", b"reference", b"size", b"help"];
            let mut hit: Option<&[u8]> = None;
            let mut ambiguous = false;
            for name in cands {
                if name.starts_with(key) {
                    if hit.is_some() { ambiguous = true; } else { hit = Some(name); }
                }
            }
            if b"version".starts_with(key) {
                if hit.is_some() { ambiguous = true; } else { hit = Some(b"version"); }
            }
            if ambiguous || hit.is_none() {
                puts(out, "truncate: ");
                if ambiguous { puts(out, "option '--"); putb(out, body); puts(out, "' is ambiguous\n"); }
                else { puts(out, "unrecognized option '--"); putb(out, body); puts(out, "'\n"); }
                puts(out, "Try 'truncate --help' for more information.\n");
                return 1;
            }
            let name = hit.unwrap();
            if name == b"help" || name == b"version" {
                if eq.is_some() {
                    puts(out, "truncate: option '--"); putb(out, name);
                    puts(out, "' doesn't allow an argument\nTry 'truncate --help' for more information.\n");
                    return 1;
                }
                if name == b"help" { puts(out, TRUNC_HELP); }
                else { puts(out, "truncate (Novus OS nsh) 1.0\n"); }
                return 0;
            }
            if name == b"reference" || name == b"size" {
                let val: &[u8] = if let Some(q) = eq {
                    &body[q + 1..]
                } else {
                    if i + 1 >= cmd.argc {
                        puts(out, "truncate: option '--");
                        putb(out, name);
                        puts(out, "' requires an argument\nTry 'truncate --help' for more information.\n");
                        return 1;
                    }
                    i += 1;
                    cmd.argv[i]
                };
                if name == b"reference" { reference = Some(val); } else { size_arg = Some(val); }
            } else {
                if eq.is_some() {
                    puts(out, "truncate: option '--"); putb(out, name);
                    puts(out, "' doesn't allow an argument\nTry 'truncate --help' for more information.\n");
                    return 1;
                }
                if name == b"no-create" { no_create = true; } else { io_blocks = true; }
            }
            i += 1;
            continue;
        }
        if !only_ops && a.len() >= 2 && a[0] == b'-' && a != b"-" {
            let mut q = 1usize;
            while q < a.len() {
                match a[q] {
                    b'c' => no_create = true,
                    b'o' => io_blocks = true,
                    b'r' | b's' => {
                        let is_ref = a[q] == b'r';
                        let val: &[u8] = if q + 1 < a.len() {
                            &a[q + 1..]
                        } else {
                            if i + 1 >= cmd.argc {
                                puts(out, "truncate: option requires an argument -- '");
                                out.write(&[a[q]]);
                                puts(out, "'\nTry 'truncate --help' for more information.\n");
                                return 1;
                            }
                            i += 1;
                            cmd.argv[i]
                        };
                        if is_ref { reference = Some(val); } else { size_arg = Some(val); }
                        break;
                    }
                    ch => {
                        puts(out, "truncate: invalid option -- '");
                        out.write(&[ch]);
                        puts(out, "'\nTry 'truncate --help' for more information.\n");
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

    if size_arg.is_none() && reference.is_none() {
        puts(out, "truncate: you must specify either '--size' or '--reference'\nTry 'truncate --help' for more information.\n");
        return 1;
    }
    if nops == 0 {
        puts(out, "truncate: missing file operand\nTry 'truncate --help' for more information.\n");
        return 1;
    }
    let spec: Option<SizeSpec> = if let Some(sarg) = size_arg {
        match parse_size(sarg, io_blocks, out) { Some(s) => Some(s), None => return 1 }
    } else { None };
    let mut ref_size: Option<u64> = None;
    if let Some(rname) = reference {
        let mut abs = [0u8; PATH_MAX];
        let n = shell.abs_path(rname, &mut abs);
        let st = if n == 0 { None } else { fs::stat(to_str(&abs[..n])) };
        let Some(st) = st else {
            puts(out, "truncate: cannot stat '");
            putb(out, rname);
            puts(out, "': No such file or directory\n");
            return 1;
        };
        if let Some(sp) = spec.as_ref() {
            if matches!(sp.mode, Mode::Set) {
                puts(out, "truncate: you must specify a relative '--size' with '--reference'\nTry 'truncate --help' for more information.\n");
                return 1;
            }
        }
        ref_size = Some(st.size);
    }
    let fixed_target: Option<u64> = match (ref_size, spec.as_ref()) {
        (Some(base), Some(sp)) => match apply_size(base, sp, out) { Some(v) => Some(v), None => return 1 },
        (Some(base), None) => Some(base),
        _ => None,
    };

    let mut rc = 0i32;
    for k in 0..nops {
        let name = cmd.argv[ops[k]];
        let mut abs = [0u8; PATH_MAX];
        let n = shell.abs_path(name, &mut abs);
        if n == 0 {
            if no_create { continue; }
            puts(out, "truncate: cannot open '");
            putb(out, name);
            puts(out, "' for writing: No such file or directory\n");
            rc = 1;
            continue;
        }
        let ap = to_str(&abs[..n]);
        let existing = fs::stat(ap);
        if existing.is_none() && no_create { continue; }
        let target = if let Some(v) = fixed_target {
            v
        } else {
            let cur = existing.map(|s| s.size).unwrap_or(0);
            match apply_size(cur, spec.as_ref().unwrap(), out) {
                Some(v) => v,
                None => { rc = 1; continue; }
            }
        };
        let fd = match fs::openat(fs::AT_FDCWD, ap, fs::O_WRONLY | fs::O_CREAT) {
            Ok(f) => f,
            Err(code) => {
                puts(out, "truncate: cannot open '");
                putb(out, name);
                puts(out, "' for writing: ");
                puts(out, errno_text(code));
                puts(out, "\n");
                rc = 1;
                continue;
            }
        };
        let r = fs::ftruncate(fd, target);
        fs::close(fd);
        if r < 0 {
            puts(out, "truncate: failed to truncate '");
            putb(out, name);
            puts(out, "' to length ");
            let mut buf = [0u8; 20];
            let mut x = target;
            let mut idx = buf.len();
            if x == 0 { puts(out, "0"); }
            else {
                while x > 0 { idx -= 1; buf[idx] = b'0' + (x % 10) as u8; x /= 10; }
                out.write(&buf[idx..]);
            }
            puts(out, ": ");
            puts(out, errno_text(r));
            puts(out, "\n");
            rc = 1;
        }
    }
    rc
}
