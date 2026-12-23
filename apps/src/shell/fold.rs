//! `fold`: wrap input lines to a fixed width.
//!
//! Streaming implementation: bytes are emitted as soon as a segment reaches
//! the requested width. In column mode tabs advance to the next multiple of
//! 8, backspace moves one column back and carriage return resets to column
//! 0; `-b` counts raw bytes instead. With `-s`, a segment breaks after the
//! last blank (space or tab) that fits.
//!
//! Each input file is an independent stream, like GNU fold: an unterminated
//! final line from one file is flushed without a newline before the next
//! file starts. Long options accept unique prefixes and `--help`/`--version`
//! bypass input processing.

use super::{to_str, Cmd, Sink, Shell, Stdin, PATH_MAX};
use crate::fs;

const FOLD_TRY: &[u8] = b"Try 'fold --help' for more information.\n";
const FOLD_HELP_USAGE: &[u8] = b"Usage: fold [OPTION]... [FILE]...\n";
/// The segment buffer bounds a single output line. Widths larger than this
/// cannot be wrapped without growing unreachable memory, so they are refused
/// explicitly instead of silently wrapping at a different width.
const SEG_MAX: usize = 16384;

/// GNU long options, in table order.  Unique prefixes are accepted.
const LONG_OPTS: [&[u8]; 5] = [b"bytes", b"spaces", b"width", b"help", b"version"];

fn resolve_long(name: &[u8]) -> Option<&'static [u8]> {
    if name.is_empty() {
        return None;
    }
    let mut found: Option<&'static [u8]> = None;
    let mut k = 0usize;
    while k < LONG_OPTS.len() {
        let cand = LONG_OPTS[k];
        if cand.starts_with(name) {
            if found.is_some() {
                return None;
            }
            found = Some(cand);
        }
        k += 1;
    }
    found
}

struct Folder<'a> {
    width: u64,
    byte_mode: bool,
    break_spaces: bool,
    buf: &'a mut [u8],
    len: usize,
    col: u64,
    last_blank: Option<usize>,
}

fn puts(out: &mut dyn Sink, s: &str) {
    out.write(s.as_bytes());
}

fn putb(out: &mut dyn Sink, b: &[u8]) {
    out.write(b);
}

fn advance(col: u64, b: u8, byte_mode: bool) -> u64 {
    if byte_mode {
        return col.saturating_add(1);
    }
    match b {
        b'\t' => (col / 8 + 1) * 8,
        b'\x08' => col.saturating_sub(1),
        b'\r' => 0,
        _ => col.saturating_add(1),
    }
}

impl<'a> Folder<'a> {
    fn recompute(&mut self) {
        self.col = 0;
        self.last_blank = None;
        let mut k = 0usize;
        while k < self.len {
            let b = self.buf[k];
            if b == b' ' || b == b'\t' {
                self.last_blank = Some(k);
            }
            self.col = advance(self.col, b, self.byte_mode);
            k += 1;
        }
    }

    fn emit_line(&mut self, out: &mut dyn Sink, newline: bool) {
        if self.len > 0 {
            putb(out, &self.buf[..self.len]);
        }
        if newline {
            out.write(b"\n");
        }
        self.len = 0;
        self.col = 0;
        self.last_blank = None;
    }

    /// Finish one input stream.  Like GNU fold, a partial trailing line is
    /// emitted without adding a newline and without carrying bytes into the
    /// next file.
    fn finish_stream(&mut self, out: &mut dyn Sink) {
        if self.len > 0 {
            self.emit_line(out, false);
        }
    }

    fn feed_byte(&mut self, out: &mut dyn Sink, b: u8) {
        if b == b'\n' {
            self.emit_line(out, true);
            return;
        }
        let mut guard = 0usize;
        loop {
            if self.len > 0 {
                let next = advance(self.col, b, self.byte_mode);
                if next > self.width {
                    if self.break_spaces {
                        if let Some(lb) = self.last_blank {
                            putb(out, &self.buf[..=lb]);
                            out.write(b"\n");
                            let rem = self.len - (lb + 1);
                            let mut k = 0usize;
                            while k < rem {
                                self.buf[k] = self.buf[lb + 1 + k];
                                k += 1;
                            }
                            self.len = rem;
                            self.recompute();
                            guard += 1;
                            if guard < 4 {
                                continue;
                            }
                            self.emit_line(out, true);
                            continue;
                        }
                    }
                    self.emit_line(out, true);
                    guard += 1;
                    if guard >= 4 {
                        /* Defensive: column arithmetic above should always
                         * make progress; never spin forever. */
                        self.buf[0] = b;
                        self.len = 1;
                        self.emit_line(out, true);
                        return;
                    }
                    continue;
                }
            }
            self.buf[self.len] = b;
            if b == b' ' || b == b'\t' {
                self.last_blank = Some(self.len);
            }
            self.len += 1;
            self.col = advance(self.col, b, self.byte_mode);
            return;
        }
    }

    fn feed(&mut self, out: &mut dyn Sink, data: &[u8]) {
        for &b in data.iter() {
            self.feed_byte(out, b);
        }
    }
}

fn fold_read(folder: &mut Folder<'_>, fd: u64, out: &mut dyn Sink) -> i32 {
    let mut buf = [0u8; 4096];
    loop {
        let r = fs::read(fd, &mut buf);
        if r < 0 {
            puts(out, "fold: read error\n");
            return 1;
        }
        if r == 0 {
            return 0;
        }
        folder.feed(out, &buf[..r as usize]);
    }
}

fn fold_stdin(stdin: &mut Stdin, folder: &mut Folder<'_>, out: &mut dyn Sink) -> i32 {
    let mut buf = [0u8; 4096];
    loop {
        let n = stdin.read(&mut buf);
        if n == 0 {
            return 0;
        }
        folder.feed(out, &buf[..n]);
    }
}

enum WidthErr {
    Invalid,
    Range,
    Overflow,
}

/// Parse a `--width`/`-w` argument like GNU's xstrtoumax call: leading ASCII
/// whitespace and one optional `+` are accepted; trailing text, a sign or an
/// empty value is invalid.  Zero reports the ERANGE diagnostic, while values
/// beyond u64 print the overflow diagnostic.
fn parse_width(s: &[u8]) -> Result<u64, WidthErr> {
    let mut i = 0usize;
    while i < s.len() && (s[i] == b' ' || s[i] == b'\t' || s[i] == b'\n'
        || s[i] == b'\r' || s[i] == b'\x0b' || s[i] == b'\x0c')
    {
        i += 1;
    }
    if i < s.len() && s[i] == b'+' {
        i += 1;
    }
    if i >= s.len() {
        return Err(WidthErr::Invalid);
    }
    let mut v: u128 = 0;
    let mut overflow = false;
    while i < s.len() {
        let b = s[i];
        if b < b'0' || b > b'9' {
            return Err(WidthErr::Invalid);
        }
        if !overflow {
            v = v * 10 + (b - b'0') as u128;
            if v > u64::MAX as u128 {
                overflow = true;
            }
        }
        i += 1;
    }
    if overflow {
        return Err(WidthErr::Overflow);
    }
    if v == 0 {
        return Err(WidthErr::Range);
    }
    if v > SEG_MAX as u128 {
        return Err(WidthErr::Invalid);
    }
    Ok(v as u64)
}

fn bad_width(out: &mut dyn Sink, val: &[u8], err: WidthErr) {
    puts(out, "fold: invalid number of columns: '");
    putb(out, val);
    puts(out, "'");
    match err {
        WidthErr::Range => puts(out, ": Numerical result out of range"),
        WidthErr::Overflow => puts(out, ": Value too large for defined data type"),
        WidthErr::Invalid => {}
    }
    puts(out, "\n");
}

pub(super) fn cmd_fold(
    shell: &mut Shell,
    cmd: &Cmd,
    stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> i32 {
    let mut width: u64 = 80;
    let mut byte_mode = false;
    let mut break_spaces = false;
    let mut help = false;
    let mut version = false;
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
        if !only_operands && a.len() > 2 && a[0] == b'-' && a[1] == b'-' {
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
            let canon = match resolve_long(name) {
                Some(c) => c,
                None => {
                    puts(out, "fold: unrecognized option '");
                    putb(out, a);
                    puts(out, "'\n");
                    out.write(FOLD_TRY);
                    return 1;
                }
            };
            if canon == b"bytes" || canon == b"spaces" || canon == b"help" || canon == b"version" {
                if eq.is_some() {
                    puts(out, "fold: option '--");
                    putb(out, canon);
                    puts(out, "' doesn't allow an argument\n");
                    out.write(FOLD_TRY);
                    return 1;
                }
                if canon == b"bytes" {
                    byte_mode = true;
                } else if canon == b"spaces" {
                    break_spaces = true;
                } else if canon == b"help" {
                    help = true;
                } else {
                    version = true;
                }
            } else {
                let val: &[u8];
                if let Some(v) = eq {
                    val = v;
                } else if i + 1 < cmd.argc {
                    i += 1;
                    val = cmd.argv[i];
                } else {
                    puts(out, "fold: option '--width' requires an argument\n");
                    out.write(FOLD_TRY);
                    return 1;
                }
                match parse_width(val) {
                    Ok(v) => width = v,
                    Err(e) => {
                        bad_width(out, val, e);
                        return 1;
                    }
                }
            }
            i += 1;
            continue;
        }
        if !only_operands && a.len() >= 2 && a[0] == b'-' {
            let mut j = 1usize;
            while j < a.len() {
                let ch = a[j];
                match ch {
                    b'b' => {
                        byte_mode = true;
                        j += 1;
                    }
                    b's' => {
                        break_spaces = true;
                        j += 1;
                    }
                    b'w' => {
                        let val: &[u8];
                        if j + 1 < a.len() {
                            val = &a[j + 1..];
                        } else if i + 1 < cmd.argc {
                            i += 1;
                            val = cmd.argv[i];
                        } else {
                            puts(out, "fold: option requires an argument -- 'w'\n");
                            out.write(FOLD_TRY);
                            return 1;
                        }
                        match parse_width(val) {
                            Ok(v) => width = v,
                            Err(e) => {
                                bad_width(out, val, e);
                                return 1;
                            }
                        }
                        j = a.len();
                    }
                    _ => {
                        puts(out, "fold: invalid option -- '");
                        out.write(&[ch]);
                        puts(out, "'\n");
                        out.write(FOLD_TRY);
                        return 1;
                    }
                }
            }
            i += 1;
            continue;
        }
        if nfiles >= files.len() {
            puts(out, "fold: too many files\n");
            return 1;
        }
        files[nfiles] = a;
        nfiles += 1;
        i += 1;
    }

    if help {
        out.write(FOLD_HELP_USAGE);
        puts(out, "Wrap input lines in each FILE, writing to standard output.\n\n");
        puts(out, "With no FILE, or when FILE is -, read standard input.\n\n");
        puts(out, "Mandatory arguments to long options are mandatory for short options too.\n");
        puts(out, "  -b, --bytes         count bytes rather than columns\n");
        puts(out, "  -s, --spaces        break at spaces\n");
        puts(out, "  -w, --width=WIDTH   use WIDTH columns instead of 80\n");
        puts(out, "      --help     display this help and exit\n");
        puts(out, "      --version  output version information and exit\n");
        return 0;
    }
    if version {
        puts(out, "fold (Novus OS nsh) 1.0\n");
        return 0;
    }

    let mut seg = [0u8; SEG_MAX];
    let mut folder = Folder {
        width,
        byte_mode,
        break_spaces,
        buf: &mut seg,
        len: 0,
        col: 0,
        last_blank: None,
    };
    if nfiles == 0 {
        let rc = fold_stdin(stdin, &mut folder, out);
        if rc == 0 {
            folder.finish_stream(out);
        }
        return rc;
    }
    let mut status = 0;
    let mut k = 0usize;
    while k < nfiles {
        let a = files[k];
        if a == b"-" {
            let rc = fold_stdin(stdin, &mut folder, out);
            if rc != 0 {
                status = rc;
            }
            folder.finish_stream(out);
            k += 1;
            continue;
        }
        let mut abs = [0u8; PATH_MAX];
        let n = shell.abs_path(a, &mut abs);
        if n == 0 {
            puts(out, "fold: bad path\n");
            status = 1;
            k += 1;
            continue;
        }
        let ap = to_str(&abs[..n]);
        match fs::stat(ap) {
            Some(st) if st.mode == fs::MODE_DIR => {
                puts(out, "fold: ");
                putb(out, a);
                puts(out, ": is a directory\n");
                status = 1;
                k += 1;
                continue;
            }
            None => {
                puts(out, "fold: ");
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
                puts(out, "fold: ");
                putb(out, a);
                puts(out, ": no such file\n");
                status = 1;
                k += 1;
                continue;
            }
        };
        let rc = fold_read(&mut folder, fd, out);
        fs::close(fd);
        folder.finish_stream(out);
        if rc != 0 {
            status = rc;
        }
        k += 1;
    }
    status
}
