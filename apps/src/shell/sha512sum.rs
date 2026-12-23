//! `sha512sum`: print or check SHA-512 (512-bit) message digests.
//!
//! nsh could already verify MD5 but had no `sha512sum`: downloaded images
//! and release files ship SHA-512 manifests, and scripts calling
//! `sha512sum FILE` failed with "command not found". The digest comes from
//! the shell's existing FIPS 180-4 `Sha512` implementation, so no second
//! crypto routine is carried here. Input is hashed in `fs::IO_MAX` chunks,
//! which lets files larger than any fixed shell buffer work without a heap.
//!
//! Supported forms:
//!   sha512sum [FILE]...              classic "<hex>  <name>" (GNU default)
//!   sha512sum -b FILE                binary marker: "<hex> *<name>"
//!   sha512sum --tag FILE             "SHA512 (<name>) = <hex>"
//!   sha512sum -z FILE                NUL-terminated lines, no name escaping
//!   sha512sum -c [--quiet] [--status] [--warn] [--strict]
//!             [--ignore-missing] [LIST]...
//!                                    verify checksum lines from LIST or stdin
//!
//! Like GNU, names containing a backslash or newline are escaped with a
//! leading backslash on the line and `\\` / `\n` in the name (disabled by
//! -z), and checking accepts both GNU classic lines and BSD tag lines.

use super::{to_str, Cmd, Sink, Shell, Stdin, MAX_ARGS, PATH_MAX};
use super::crypto::sha512::Sha512;
use crate::fs;

const SHA512SUM_USAGE: &[u8] =
    b"usage: sha512sum [-bctwz] [--tag] [--quiet] [--status] [--strict] [--ignore-missing] [FILE]...\n";

fn puts(out: &mut dyn Sink, s: &str) {
    out.write(s.as_bytes());
}

fn putb(out: &mut dyn Sink, b: &[u8]) {
    out.write(b);
}

fn put_usize(out: &mut dyn Sink, mut n: usize) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    if n == 0 {
        puts(out, "0");
        return;
    }
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    out.write(&buf[i..]);
}

fn hex_val(c: u8) -> i8 {
    match c {
        b'0'..=b'9' => (c - b'0') as i8,
        b'a'..=b'f' => (c - b'a' + 10) as i8,
        b'A'..=b'F' => (c - b'A' + 10) as i8,
        _ => -1,
    }
}

fn print_hex(out: &mut dyn Sink, dig: &[u8; 64]) {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut buf = [0u8; 128];
    let mut i = 0usize;
    while i < 64 {
        buf[i * 2] = H[(dig[i] >> 4) as usize];
        buf[i * 2 + 1] = H[(dig[i] & 15) as usize];
        i += 1;
    }
    out.write(&buf);
}

fn parse_hex128(s: &[u8]) -> Option<[u8; 64]> {
    if s.len() != 128 {
        return None;
    }
    let mut out = [0u8; 64];
    let mut i = 0usize;
    while i < 64 {
        let hi = hex_val(s[i * 2]);
        let lo = hex_val(s[i * 2 + 1]);
        if hi < 0 || lo < 0 {
            return None;
        }
        out[i] = ((hi as u8) << 4) | (lo as u8);
        i += 1;
    }
    Some(out)
}

/* ---- file/stdin hashing -------------------------------------------- */

#[derive(Clone, Copy, PartialEq, Eq)]
enum HErr {
    BadPath,
    Missing,
    Directory,
    Open,
    Read,
}

fn err_text(e: HErr) -> &'static str {
    match e {
        HErr::BadPath => "bad path",
        HErr::Missing => "no such file",
        HErr::Directory => "is a directory",
        HErr::Open => "cannot open",
        HErr::Read => "read error",
    }
}

fn diag(out: &mut dyn Sink, name: &[u8], e: HErr) {
    puts(out, "sha512sum: ");
    putb(out, name);
    puts(out, ": ");
    puts(out, err_text(e));
    puts(out, "\n");
}

fn hash_stdin(stdin: &mut Stdin) -> [u8; 64] {
    let mut h = Sha512::new();
    let mut buf = [0u8; fs::IO_MAX];
    loop {
        let n = stdin.read(&mut buf);
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    h.finish()
}

fn hash_named(
    shell: &mut Shell,
    name: &[u8],
    stdin: &mut Stdin,
    allow_stdin: bool,
) -> Result<[u8; 64], HErr> {
    if allow_stdin && name == b"-" {
        return Ok(hash_stdin(stdin));
    }
    let mut abs = [0u8; PATH_MAX];
    let n = shell.abs_path(name, &mut abs);
    if n == 0 {
        return Err(HErr::BadPath);
    }
    let ap = to_str(&abs[..n]);
    match fs::stat(ap) {
        Some(st) if st.mode == fs::MODE_DIR => return Err(HErr::Directory),
        None => return Err(HErr::Missing),
        Some(_) => {}
    }
    let fd = match fs::open(ap, false) {
        Some(f) => f,
        None => return Err(HErr::Open),
    };
    let mut h = Sha512::new();
    let mut buf = [0u8; fs::IO_MAX];
    let mut err = None;
    loop {
        let r = fs::read(fd, &mut buf);
        if r < 0 {
            err = Some(HErr::Read);
            break;
        }
        if r == 0 {
            break;
        }
        h.update(&buf[..r as usize]);
    }
    fs::close(fd);
    match err {
        Some(e) => Err(e),
        None => Ok(h.finish()),
    }
}

fn needs_escape(name: &[u8]) -> bool {
    let mut i = 0usize;
    while i < name.len() {
        if name[i] == b'\\' || name[i] == b'\n' {
            return true;
        }
        i += 1;
    }
    false
}

/// Write a file name as GNU coreutils does: a backslash becomes `\\` and a
/// newline becomes `\n`. The caller emits the leading line backslash.
fn emit_escaped(out: &mut dyn Sink, name: &[u8]) {
    let mut i = 0usize;
    while i < name.len() {
        let b = name[i];
        if b == b'\\' {
            puts(out, "\\\\");
        } else if b == b'\n' {
            puts(out, "\\n");
        } else {
            out.write(&[b]);
        }
        i += 1;
    }
}

fn emit_digest(
    out: &mut dyn Sink,
    dig: &[u8; 64],
    name: &[u8],
    binary: bool,
    tag: bool,
    zero: bool,
) {
    let esc = !zero && needs_escape(name);
    if esc {
        out.write(b"\\");
    }
    if tag {
        puts(out, "SHA512 (");
        if esc {
            emit_escaped(out, name);
        } else {
            putb(out, name);
        }
        puts(out, ") = ");
        print_hex(out, dig);
    } else {
        print_hex(out, dig);
        if binary {
            puts(out, " *");
        } else {
            puts(out, "  ");
        }
        if esc {
            emit_escaped(out, name);
        } else {
            putb(out, name);
        }
    }
    out.write(&[if zero { 0 } else { b'\n' }]);
}

/* ---- option parsing ------------------------------------------------ */

struct Opts {
    binary: bool,
    tag: bool,
    zero: bool,
    check: bool,
    quiet: bool,
    status: bool,
    warn: bool,
    strict: bool,
    ignore_missing: bool,
    help: bool,
    version: bool,
}

fn parse_opts(cmd: &Cmd, out: &mut dyn Sink, ops: &mut [usize; MAX_ARGS]) -> Result<(Opts, usize), i32> {
    let mut o = Opts {
        binary: false,
        tag: false,
        zero: false,
        check: false,
        quiet: false,
        status: false,
        warn: false,
        strict: false,
        ignore_missing: false,
        help: false,
        version: false,
    };
    let mut nops = 0usize;
    let mut only_operands = false;
    let mut i = 1usize;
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
            let mut k = 0usize;
            while k < body.len() {
                if body[k] == b'=' {
                    eq_at = Some(k);
                    break;
                }
                k += 1;
            }
            let name = match eq_at {
                Some(k) => &body[..k],
                None => body,
            };
            let known = match name {
                b"binary" | b"text" | b"check" | b"tag" | b"zero" | b"quiet" | b"status"
                | b"warn" | b"strict" | b"ignore-missing" | b"help" | b"version" => true,
                _ => false,
            };
            if !known {
                puts(out, "sha512sum: unrecognized option '--");
                putb(out, body);
                puts(out, "'\n");
                puts(out, "Try 'sha512sum --help' for more information.\n");
                return Err(1);
            }
            if eq_at.is_some() {
                puts(out, "sha512sum: option '--");
                putb(out, name);
                puts(out, "' doesn't allow an argument\n");
                puts(out, "Try 'sha512sum --help' for more information.\n");
                return Err(1);
            }
            match name {
                b"binary" => o.binary = true,
                b"text" => o.binary = false,
                b"check" => o.check = true,
                b"tag" => o.tag = true,
                b"zero" => o.zero = true,
                b"quiet" => o.quiet = true,
                b"status" => o.status = true,
                b"warn" => o.warn = true,
                b"strict" => o.strict = true,
                b"ignore-missing" => o.ignore_missing = true,
                b"help" => o.help = true,
                b"version" => o.version = true,
                _ => {}
            }
            i += 1;
            continue;
        }
        if !only_operands && a.len() >= 2 && a[0] == b'-' {
            let mut j = 1usize;
            while j < a.len() {
                match a[j] {
                    b'b' => o.binary = true,
                    b't' => o.binary = false,
                    b'c' => o.check = true,
                    b'w' => o.warn = true,
                    b'z' => o.zero = true,
                    ch => {
                        puts(out, "sha512sum: invalid option -- '");
                        out.write(&[ch]);
                        puts(out, "'\n");
                        puts(out, "Try 'sha512sum --help' for more information.\n");
                        return Err(1);
                    }
                }
                j += 1;
            }
            i += 1;
            continue;
        }
        if nops >= MAX_ARGS {
            puts(out, "sha512sum: too many operands\n");
            return Err(2);
        }
        ops[nops] = i;
        nops += 1;
        i += 1;
    }
    Ok((o, nops))
}

/* ---- checksum-list verification ------------------------------------ */

struct Stats {
    matched: bool,
    mismatch: usize,
    unreadable: usize,
    malformed: usize,
}

fn is_white(c: u8) -> bool {
    c == b' ' || c == b'\t'
}

struct ParsedLine<'a> {
    name: &'a [u8],
    expect: [u8; 64],
}

/// Decode GNU's `\\` and `\n` name escapes. Returns `None` when the decoded
/// name would exceed the fixed line buffer.
fn decode_name<'a>(raw: &'a [u8], escaped: bool, dec: &'a mut [u8; 2048]) -> Option<&'a [u8]> {
    if !escaped {
        return Some(raw);
    }
    let mut n = 0usize;
    let mut i = 0usize;
    while i < raw.len() {
        let mut b = raw[i];
        if b == b'\\' && i + 1 < raw.len() {
            i += 1;
            match raw[i] {
                b'\\' => b = b'\\',
                b'n' => b = b'\n',
                other => {
                    /* GNU keeps the backslash for an unknown escape. */
                    if n + 2 > dec.len() {
                        return None;
                    }
                    dec[n] = b'\\';
                    dec[n + 1] = other;
                    n += 2;
                    i += 1;
                    continue;
                }
            }
        }
        if n >= dec.len() {
            return None;
        }
        dec[n] = b;
        n += 1;
        i += 1;
    }
    Some(&dec[..n])
}

fn parse_check_line<'a>(
    line: &'a [u8],
    dec: &'a mut [u8; 2048],
    bsd_reversed: &mut i8,
) -> Option<ParsedLine<'a>> {
    let mut i = 0usize;
    while i < line.len() && is_white(line[i]) {
        i += 1;
    }
    let escaped = if i < line.len() && line[i] == b'\\' {
        i += 1;
        true
    } else {
        false
    };
    let body = &line[i..];
    /* BSD tag form: "SHA512 (name) = <hex>" (space after SHA512 optional). */
    if body.len() >= 6 && &body[..6] == b"SHA512" {
        let mut j = 6usize;
        if j < body.len() && body[j] == b' ' {
            j += 1;
        }
        if j < body.len() && body[j] == b'(' {
            let name_start = j + 1;
            let mut p = body.len();
            let mut close = None;
            while p > name_start {
                p -= 1;
                if body[p] == b')' {
                    close = Some(p);
                    break;
                }
            }
            let p = close?;
            let name = decode_name(&body[name_start..p], escaped, dec)?;
            let mut q = p + 1;
            while q < body.len() && is_white(body[q]) {
                q += 1;
            }
            if q >= body.len() || body[q] != b'=' {
                return None;
            }
            q += 1;
            while q < body.len() && is_white(body[q]) {
                q += 1;
            }
            let hex = &body[q..];
            if hex.len() != 128 {
                return None;
            }
            let expect = parse_hex128(hex)?;
            return Some(ParsedLine { name, expect });
        }
        return None;
    }
    if body.len() < 130 {
        return None;
    }
    let expect = parse_hex128(&body[..128])?;
    if !is_white(body[128]) {
        return None;
    }
    let mut q = 129usize;
    let rem = body.len() - q;
    if rem == 1 || (body[q] != b' ' && body[q] != b'*') {
        if *bsd_reversed == 0 {
            return None;
        }
        *bsd_reversed = 1;
    } else if *bsd_reversed != 1 {
        *bsd_reversed = 0;
        q += 1;
    }
    let name = decode_name(&body[q..], escaped, dec)?;
    Some(ParsedLine { name, expect })
}

struct ListCounts {
    parsed: usize,
    malformed: usize,
    bsd_reversed: i8,
}

fn list_line(
    line: &[u8],
    lineno: usize,
    overflow: bool,
    list_name: &[u8],
    o: &Opts,
    shell: &mut Shell,
    stdin: &mut Stdin,
    out: &mut dyn Sink,
    st: &mut Stats,
    lc: &mut ListCounts,
) {
    if line.first() == Some(&b'#') {
        return;
    }
    let mut dec = [0u8; 2048];
    let parsed = if overflow {
        None
    } else {
        parse_check_line(line, &mut dec, &mut lc.bsd_reversed)
    };
    let p = match parsed {
        Some(p) => {
            lc.parsed += 1;
            p
        }
        None => {
            lc.malformed += 1;
            if o.warn && !o.status {
                puts(out, "sha512sum: ");
                putb(out, list_name);
                puts(out, ": ");
                put_usize(out, lineno);
                puts(out, ": improperly formatted SHA512 checksum line\n");
            }
            return;
        }
    };
    match hash_named(shell, p.name, stdin, false) {
        Err(HErr::Missing) if o.ignore_missing => {}
        Err(e) => {
            st.unreadable += 1;
            diag(out, p.name, e);
            if !o.status {
                putb(out, p.name);
                puts(out, ": FAILED open or read\n");
            }
        }
        Ok(actual) => {
            if actual == p.expect {
                st.matched = true;
                if !o.status && !o.quiet {
                    putb(out, p.name);
                    puts(out, ": OK\n");
                }
            } else {
                st.mismatch += 1;
                if !o.status {
                    putb(out, p.name);
                    puts(out, ": FAILED\n");
                }
            }
        }
    }
}

struct LineBuf {
    buf: [u8; 2048],
    len: usize,
    overflow: bool,
    lineno: usize,
}

impl LineBuf {
    fn new() -> LineBuf {
        LineBuf { buf: [0u8; 2048], len: 0, overflow: false, lineno: 0 }
    }

    fn emit(&mut self, list_name: &[u8], o: &Opts, shell: &mut Shell, stdin: &mut Stdin,
            out: &mut dyn Sink, st: &mut Stats, lc: &mut ListCounts) {
        self.lineno += 1;
        let mut n = self.len;
        if n > 0 && self.buf[n - 1] == b'\r' {
            n -= 1;
        }
        let line = &self.buf[..n];
        list_line(line, self.lineno, self.overflow, list_name, o, shell, stdin, out, st, lc);
        self.len = 0;
        self.overflow = false;
    }

    fn feed(&mut self, chunk: &[u8], list_name: &[u8], o: &Opts, shell: &mut Shell,
            stdin: &mut Stdin, out: &mut dyn Sink, st: &mut Stats, lc: &mut ListCounts) {
        let mut i = 0usize;
        while i < chunk.len() {
            let b = chunk[i];
            if b == b'\n' {
                self.emit(list_name, o, shell, stdin, out, st, lc);
            } else if self.len < self.buf.len() {
                self.buf[self.len] = b;
                self.len += 1;
            } else {
                self.overflow = true;
            }
            i += 1;
        }
    }

    fn finish(&mut self, list_name: &[u8], o: &Opts, shell: &mut Shell, stdin: &mut Stdin,
              out: &mut dyn Sink, st: &mut Stats, lc: &mut ListCounts) {
        if self.len != 0 || self.overflow {
            self.emit(list_name, o, shell, stdin, out, st, lc);
        }
    }
}

/// Emit the summary for one checksum list. GNU resets its counters for each
/// list and prints the warning right after that list's lines; a list with no
/// valid entries instead gets the "no properly formatted" diagnostic, even
/// under --quiet/--status, and contributes no generic malformed warning.
fn finish_list(
    list_name: &[u8],
    stdin_list: bool,
    o: &Opts,
    out: &mut dyn Sink,
    st: &mut Stats,
    lc: &ListCounts,
) -> bool {
    if lc.parsed == 0 {
        puts(out, "sha512sum: ");
        if stdin_list {
            puts(out, "'standard input'");
        } else {
            putb(out, list_name);
        }
        puts(out, ": no properly formatted SHA512 checksum lines found\n");
        return false;
    }
    st.malformed = lc.malformed;
    if !o.status {
        if st.malformed > 0 {
            puts(out, "sha512sum: WARNING: ");
            put_usize(out, st.malformed);
            if st.malformed == 1 {
                puts(out, " line is improperly formatted\n");
            } else {
                puts(out, " lines are improperly formatted\n");
            }
        }
        if st.unreadable > 0 {
            puts(out, "sha512sum: WARNING: ");
            put_usize(out, st.unreadable);
            if st.unreadable == 1 {
                puts(out, " listed file could not be read\n");
            } else {
                puts(out, " listed files could not be read\n");
            }
        }
        if st.mismatch > 0 {
            puts(out, "sha512sum: WARNING: ");
            put_usize(out, st.mismatch);
            if st.mismatch == 1 {
                puts(out, " computed checksum did NOT match\n");
            } else {
                puts(out, " computed checksums did NOT match\n");
            }
        }
        if o.ignore_missing && !st.matched {
            puts(out, "sha512sum: ");
            putb(out, list_name);
            puts(out, ": no file was verified\n");
        }
    }
    st.matched
        && st.mismatch == 0
        && st.unreadable == 0
        && (!o.strict || st.malformed == 0)
}

fn check_list(
    list_name: &[u8],
    use_stdin: bool,
    shell: &mut Shell,
    stdin: &mut Stdin,
    out: &mut dyn Sink,
    o: &Opts,
) -> bool {
    let mut st = Stats { matched: false, mismatch: 0, unreadable: 0, malformed: 0 };
    let mut lb = LineBuf::new();
    let mut lc = ListCounts { parsed: 0, malformed: 0, bsd_reversed: -1 };
    if use_stdin {
        let dname: &[u8] = b"'standard input'";
        let mut buf = [0u8; fs::IO_MAX];
        loop {
            let n = stdin.read(&mut buf);
            if n == 0 {
                break;
            }
            lb.feed(&buf[..n], dname, o, shell, stdin, out, &mut st, &mut lc);
        }
        lb.finish(dname, o, shell, stdin, out, &mut st, &mut lc);
        return finish_list(dname, false, o, out, &mut st, &lc);
    }
    let mut abs = [0u8; PATH_MAX];
    let n = shell.abs_path(list_name, &mut abs);
    if n == 0 {
        diag(out, list_name, HErr::BadPath);
        return false;
    }
    let ap = to_str(&abs[..n]);
    match fs::stat(ap) {
        Some(s) if s.mode == fs::MODE_DIR => {
            diag(out, list_name, HErr::Directory);
            return false;
        }
        None => {
            diag(out, list_name, HErr::Missing);
            return false;
        }
        Some(_) => {}
    }
    let fd = match fs::open(ap, false) {
        Some(f) => f,
        None => {
            diag(out, list_name, HErr::Open);
            return false;
        }
    };
    let mut buf = [0u8; fs::IO_MAX];
    let mut ok = true;
    loop {
        let r = fs::read(fd, &mut buf);
        if r < 0 {
            diag(out, list_name, HErr::Read);
            ok = false;
            break;
        }
        if r == 0 {
            break;
        }
        lb.feed(&buf[..r as usize], list_name, o, shell, stdin, out, &mut st, &mut lc);
    }
    if ok {
        lb.finish(list_name, o, shell, stdin, out, &mut st, &mut lc);
    }
    fs::close(fd);
    if !ok {
        return false;
    }
    finish_list(list_name, false, o, out, &mut st, &lc)
}

pub(super) fn cmd_sha512sum(
    shell: &mut Shell,
    cmd: &Cmd,
    stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> i32 {
    let mut ops = [0usize; MAX_ARGS];
    let (o, nops) = match parse_opts(cmd, out, &mut ops) {
        Ok(v) => v,
        Err(rc) => return rc,
    };
    if o.help {
        out.write(SHA512SUM_USAGE);
        puts(out, "Print or check SHA-512 (512-bit) checksums.\n\n");
        puts(out, "  -b, --binary         read in binary mode\n");
        puts(out, "  -c, --check          read SHA512 sums from FILEs and check them\n");
        puts(out, "      --tag            create a BSD-style checksum\n");
        puts(out, "  -t, --text           read in text mode (default)\n");
        puts(out, "  -z, --zero           end each output line with NUL and disable escaping\n");
        puts(out, "      --quiet          don't print OK for each verified file\n");
        puts(out, "      --status         don't output anything, status code shows success\n");
        puts(out, "      --strict         exit non-zero for improperly formatted lines\n");
        puts(out, "  -w, --warn           warn about improperly formatted checksum lines\n");
        puts(out, "      --ignore-missing don't fail or report status for missing files\n");
        puts(out, "      --help           display this help and exit\n");
        puts(out, "      --version        output version information and exit\n");
        return 0;
    }
    if o.version {
        puts(out, "sha512sum (Novus OS nsh) 1.0\n");
        return 0;
    }

    if o.check {
        if o.tag {
            puts(out, "sha512sum: the --tag option is meaningless when verifying checksums\n");
            puts(out, "Try 'sha512sum --help' for more information.\n");
            return 1;
        }
        if o.zero {
            puts(out, "sha512sum: the --zero option is not supported when verifying checksums\n");
            puts(out, "Try 'sha512sum --help' for more information.\n");
            return 1;
        }
        let mut failed = false;
        if nops == 0 {
            if !check_list(b"-", true, shell, stdin, out, &o) {
                failed = true;
            }
        } else {
            let mut k = 0usize;
            while k < nops {
                let name = cmd.argv[ops[k]];
                let use_stdin = name == b"-";
                if !check_list(name, use_stdin, shell, stdin, out, &o) {
                    failed = true;
                }
                k += 1;
            }
        }
        return if failed { 1 } else { 0 };
    }

    let mut rc = 0i32;
    if nops == 0 {
        let dig = hash_stdin(stdin);
        emit_digest(out, &dig, b"-", o.binary, o.tag, o.zero);
        return 0;
    }
    let mut k = 0usize;
    while k < nops {
        let name = cmd.argv[ops[k]];
        match hash_named(shell, name, stdin, true) {
            Ok(dig) => emit_digest(out, &dig, name, o.binary, o.tag, o.zero),
            Err(e) => {
                diag(out, name, e);
                rc = 1;
            }
        }
        k += 1;
    }
    rc
}
