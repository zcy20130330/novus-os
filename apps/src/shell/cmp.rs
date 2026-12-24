//! `cmp`: compare two files byte by byte.
//!
//! Scripts use `cmp` (often with `-s`) to test whether two files are
//! identical, or to report the first differing byte and line.  This
//! implementation supports `-s/--quiet/--silent`, `-l/--verbose`,
//! `-b/--print-bytes`, `-n/--bytes=LIMIT`, `-i/--ignore-initial=SKIP1[:SKIP2]`
//! and the positional `SKIP1`/`SKIP2` operands.  One operand may be `-` for
//! standard input; both streams are read forward in small chunks so there is
//! no fixed file-size limit and no heap use.

use super::{to_str, Cmd, Sink, Shell, Stdin, MAX_ARGS, PATH_MAX};
use crate::fs;

const CMP_HELP: &str =
    "Usage: cmp [OPTION]... FILE1 [FILE2 [SKIP1 [SKIP2]]]\nCompare two files byte by byte.\n\nThe optional SKIP1 and SKIP2 specify the number of bytes to skip at the\nbeginning of each file (same as --ignore-initial=SKIP1:SKIP2).\n\n  -b, --print-bytes          print differing bytes\n  -i, --ignore-initial=SKIP[:SKIP]  skip first SKIP bytes of both inputs\n  -l, --verbose              output byte numbers and differing byte values\n  -n, --bytes=LIMIT          compare at most LIMIT bytes\n  -s, --quiet, --silent      suppress all normal output\n      --help                 display this help and exit\n      --version              output version information and exit\n\nSKIP and LIMIT may be followed by the multiplicative suffixes kB=1000,\nK=1024, MB=10^6, M=1024^2, GB=10^9, G=1024^3 and the corresponding KiB,\nMiB, GiB forms.\n";

const BUF_CAP: usize = 4096;

fn puts(out: &mut dyn Sink, s: &str) {
    out.write(s.as_bytes());
}

fn putb(out: &mut dyn Sink, b: &[u8]) {
    out.write(b);
}

fn diag(out: &mut dyn Sink, name: &[u8], msg: &str) {
    puts(out, "cmp: ");
    putb(out, name);
    puts(out, ": ");
    puts(out, msg);
    puts(out, "\n");
}

fn usage_error(out: &mut dyn Sink, msg: &str) {
    puts(out, "cmp: ");
    puts(out, msg);
    puts(out, "\ncmp: Try 'cmp --help' for more information.\n");
}

fn put_u64(out: &mut dyn Sink, mut v: u64) {
    if v == 0 {
        out.write(b"0");
        return;
    }
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    out.write(&buf[i..]);
}

/* Right-aligned octal in a 3-column field; values 0..=255 always fit. */
fn put_oct3(out: &mut dyn Sink, b: u8) {
    let mut buf = [b' '; 3];
    buf[2] = b'0' + (b & 7);
    if b >= 8 {
        buf[1] = b'0' + ((b >> 3) & 7);
    }
    if b >= 64 {
        buf[0] = b'0' + ((b >> 6) & 7);
    }
    out.write(&buf);
}

/* GNU cmp style byte description: printable ASCII as-is, control bytes as
 * ^X, DEL as ^?, and high-bit bytes prefixed with M-. */
fn put_desc(out: &mut dyn Sink, b: u8) {
    if b >= 128 {
        puts(out, "M-");
        put_desc_low(out, b & 0x7f);
    } else {
        put_desc_low(out, b);
    }
}

fn put_desc_low(out: &mut dyn Sink, b: u8) {
    if b < 32 {
        out.write(&[b'^', b + 64]);
    } else if b == 127 {
        out.write(b"^?");
    } else {
        out.write(&[b]);
    }
}

fn parse_count(s: &[u8]) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    /* Split the decimal digits from the optional suffix. */
    let mut n = 0u64;
    let mut i = 0usize;
    let mut digits = 0usize;
    while i < s.len() && s[i] >= b'0' && s[i] <= b'9' {
        n = n.checked_mul(10)?.checked_add((s[i] - b'0') as u64)?;
        i += 1;
        digits += 1;
    }
    if digits == 0 {
        return None;
    }
    let suf = &s[i..];
    let mult: u64 = match suf {
        b"" => 1,
        b"kB" | b"KB" => 1000,
        b"K" | b"KiB" => 1024,
        b"MB" => 1_000_000,
        b"M" | b"MiB" => 1024 * 1024,
        b"GB" => 1_000_000_000,
        b"G" | b"GiB" => 1024 * 1024 * 1024,
        b"TB" => 1_000_000_000_000,
        b"T" | b"TiB" => 1024u64 * 1024 * 1024 * 1024,
        _ => return None,
    };
    n.checked_mul(mult)
}

fn parse_skip(s: &[u8]) -> Option<(u64, u64)> {
    let mut colon = None;
    let mut i = 0usize;
    while i < s.len() {
        if s[i] == b':' {
            if colon.is_some() {
                colon = Some(usize::MAX);
                break;
            }
            colon = Some(i);
        }
        i += 1;
    }
    match colon {
        None => {
            let v = parse_count(s)?;
            Some((v, v))
        }
        Some(usize::MAX) => None,
        Some(at) => {
            let a = parse_count(&s[..at])?;
            let b = parse_count(&s[at + 1..])?;
            Some((a, b))
        }
    }
}

struct Stream {
    fd: u64,
    is_stdin: bool,
    buf: [u8; BUF_CAP],
    pos: usize,
    len: usize,
    eof: bool,
}

impl Stream {
    fn file(fd: u64) -> Stream {
        Stream { fd, is_stdin: false, buf: [0; BUF_CAP], pos: 0, len: 0, eof: false }
    }

    fn stdin() -> Stream {
        Stream { fd: 0, is_stdin: true, buf: [0; BUF_CAP], pos: 0, len: 0, eof: false }
    }

    fn fill(&mut self, stdin: &mut Stdin) -> bool {
        if self.pos < self.len {
            return true;
        }
        if self.eof {
            return false;
        }
        let n = if self.is_stdin {
            stdin.read(&mut self.buf)
        } else {
            let r = fs::read(self.fd, &mut self.buf);
            if r < 0 {
                0
            } else {
                r as usize
            }
        };
        self.pos = 0;
        self.len = n;
        if n == 0 {
            self.eof = true;
            return false;
        }
        true
    }

    fn next(&mut self, stdin: &mut Stdin) -> Option<u8> {
        if !self.fill(stdin) {
            return None;
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        Some(b)
    }
}

struct Side {
    stream: Stream,
    bytes: u64,
    line: u64,
}

impl Side {
    fn new(stream: Stream) -> Side {
        Side { stream, bytes: 0, line: 1 }
    }

    fn next(&mut self, stdin: &mut Stdin) -> Option<u8> {
        let b = self.stream.next(stdin)?;
        self.bytes += 1;
        Some(b)
    }

    /* Consume `skip` bytes before comparison, keeping the line counter in
     * sync so EOF/diff messages refer to the original file line. */
    fn skip(&mut self, skip: u64, stdin: &mut Stdin) {
        let mut left = skip;
        while left > 0 {
            let b = match self.stream.next(stdin) {
                Some(v) => v,
                None => break,
            };
            if b == b'\n' {
                self.line += 1;
            }
            left -= 1;
        }
        /* Byte offsets and EOF counts report bytes compared after the skip. */
        self.bytes = 0;
    }
}

fn skip_diag(out: &mut dyn Sink, name: &[u8], side: &Side, verbose: bool, quiet: bool) {
    if quiet {
        return;
    }
    puts(out, "cmp: EOF on ");
    putb(out, name);
    if side.bytes == 0 {
        puts(out, " which is empty\n");
    } else {
        puts(out, " after byte ");
        put_u64(out, side.bytes);
        if !verbose {
            puts(out, ", in line ");
            put_u64(out, side.line);
        }
        puts(out, "\n");
    }
}

pub(super) fn cmd_cmp(
    shell: &mut Shell,
    cmd: &Cmd,
    stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> i32 {
    let mut quiet = false;
    let mut verbose = false;
    let mut print_bytes = false;
    let mut limit: u64 = u64::MAX;
    let mut skip1: u64 = 0;
    let mut skip2: u64 = 0;
    let mut skip_set = false;
    let mut ops = [0usize; MAX_ARGS];
    let mut nops = 0usize;
    let mut only_operands = false;
    let mut i = 1usize;
    let mut parse_err = false;

    while i < cmd.argc {
        let a = cmd.argv[i];
        if !only_operands && a == b"--" {
            only_operands = true;
            i += 1;
            continue;
        }
        if !only_operands && a.len() >= 2 && a[0] == b'-' && a[1] == b'-' {
            let body = &a[2..];
            if body == b"help" {
                puts(out, CMP_HELP);
                return 0;
            }
            if body == b"version" {
                puts(out, "cmp (Novus OS nsh) 1.0\n");
                return 0;
            }
            if body == b"quiet" || body == b"silent" {
                quiet = true;
            } else if body == b"verbose" {
                verbose = true;
            } else if body == b"print-bytes" {
                print_bytes = true;
            } else if body.starts_with(b"bytes=") {
                match parse_count(&body[6..]) {
                    Some(v) => limit = v,
                    None => {
                        puts(out, "cmp: invalid --bytes value '");
                        putb(out, &body[6..]);
                        puts(out, "'\ncmp: Try 'cmp --help' for more information.\n");
                        parse_err = true;
                        break;
                    }
                }
            } else if body.starts_with(b"ignore-initial=") {
                match parse_skip(&body[15..]) {
                    Some((a, b)) => {
                        skip1 = a;
                        skip2 = b;
                        skip_set = true;
                    }
                    None => {
                        puts(out, "cmp: invalid --ignore-initial value '");
                        putb(out, &body[15..]);
                        puts(out, "'\ncmp: Try 'cmp --help' for more information.\n");
                        parse_err = true;
                        break;
                    }
                }
            } else {
                puts(out, "cmp: unrecognized option '");
                putb(out, a);
                puts(out, "'\ncmp: Try 'cmp --help' for more information.\n");
                return 2;
            }
            i += 1;
            continue;
        }
        if !only_operands && a.len() >= 2 && a[0] == b'-' {
            let mut k = 1usize;
            let mut consumed_next = false;
            while k < a.len() {
                let c = a[k];
                match c {
                    b's' => quiet = true,
                    b'l' => verbose = true,
                    b'b' => print_bytes = true,
                    b'n' | b'i' => {
                        let val: &[u8] = if k + 1 < a.len() {
                            &a[k + 1..]
                        } else if i + 1 < cmd.argc {
                            consumed_next = true;
                            cmd.argv[i + 1]
                        } else {
                            puts(out, "cmp: option requires an argument -- '");
                            out.write(&[c]);
                            puts(out, "'\ncmp: Try 'cmp --help' for more information.\n");
                            return 2;
                        };
                        if c == b'n' {
                            match parse_count(val) {
                                Some(v) => limit = v,
                                None => {
                                    puts(out, "cmp: invalid --bytes value '");
                                    putb(out, val);
                                    puts(out, "'\ncmp: Try 'cmp --help' for more information.\n");
                                    return 2;
                                }
                            }
                        } else {
                            match parse_skip(val) {
                                Some((x, y)) => {
                                    skip1 = x;
                                    skip2 = y;
                                    skip_set = true;
                                }
                                None => {
                                    puts(out, "cmp: invalid --ignore-initial value '");
                                    putb(out, val);
                                    puts(out, "'\ncmp: Try 'cmp --help' for more information.\n");
                                    return 2;
                                }
                            }
                        }
                        break;
                    }
                    _ => {
                        puts(out, "cmp: invalid option -- '");
                        out.write(&[c]);
                        puts(out, "'\ncmp: Try 'cmp --help' for more information.\n");
                        return 2;
                    }
                }
                k += 1;
            }
            i += 1;
            if consumed_next {
                i += 1;
            }
            continue;
        }
        ops[nops] = i;
        nops += 1;
        i += 1;
    }
    if parse_err {
        return 2;
    }
    if nops == 0 {
        usage_error(out, "missing operand after 'cmp'");
        return 2;
    }
    if nops > 4 {
        puts(out, "cmp: extra operand '");
        putb(out, cmd.argv[ops[4]]);
        puts(out, "'\ncmp: Try 'cmp --help' for more information.\n");
        return 2;
    }
    /* Positional SKIP operands are accepted when -i was not used. */
    if nops >= 3 {
        if skip_set {
            puts(out, "cmp: cannot use both --ignore-initial and SKIP operands\n");
            puts(out, "cmp: Try 'cmp --help' for more information.\n");
            return 2;
        }
        let v = match parse_count(cmd.argv[ops[2]]) {
            Some(v) => v,
            None => {
                puts(out, "cmp: invalid --ignore-initial value '");
                putb(out, cmd.argv[ops[2]]);
                puts(out, "'\ncmp: Try 'cmp --help' for more information.\n");
                return 2;
            }
        };
        skip1 = v;
        skip2 = v;
        if nops == 4 {
            match parse_count(cmd.argv[ops[3]]) {
                Some(v2) => skip2 = v2,
                None => {
                    puts(out, "cmp: invalid --ignore-initial value '");
                    putb(out, cmd.argv[ops[3]]);
                    puts(out, "'\ncmp: Try 'cmp --help' for more information.\n");
                    return 2;
                }
            }
        }
    }

    let name1 = cmd.argv[ops[0]];
    let name2: &[u8] = if nops >= 2 { cmd.argv[ops[1]] } else { b"-" };

    /* GNU cmp treats identical operands (including - -) as equal without
     * reading them, but still diagnoses a nonexistent path. */
    if name1 == name2 {
        if name1 == b"-" {
            return 0;
        }
        let mut abs = [0u8; PATH_MAX];
        let n = shell.abs_path(name1, &mut abs);
        if n == 0 {
            diag(out, name1, "No such file or directory");
            return 2;
        }
        match fs::stat(to_str(&abs[..n])) {
            None => {
                diag(out, name1, "No such file or directory");
                return 2;
            }
            Some(_) => return 0,
        }
    }

    let mut f1 = match open_side(shell, name1, out) {
        Some(s) => s,
        None => return 2,
    };
    let f2 = match open_side(shell, name2, out) {
        Some(s) => s,
        None => {
            close_stream(&mut f1);
            return 2;
        }
    };

    let mut s1 = Side::new(f1);
    let mut s2 = Side::new(f2);
    s1.skip(skip1, stdin);
    s2.skip(skip2, stdin);

    let mut off = 0u64;
    let mut differ = false;
    let rc;

    if limit == 0 {
        rc = 0;
    } else {
        loop {
            if off >= limit {
                rc = if differ { 1 } else { 0 };
                break;
            }
            let a = s1.next(stdin);
            let b = s2.next(stdin);
            match (a, b) {
                (None, None) => {
                    rc = if differ { 1 } else { 0 };
                    break;
                }
                (Some(_), None) => {
                    skip_diag(out, name2, &s2, verbose, quiet);
                    rc = 1;
                    break;
                }
                (None, Some(_)) => {
                    skip_diag(out, name1, &s1, verbose, quiet);
                    rc = 1;
                    break;
                }
                (Some(x), Some(y)) => {
                    off += 1;
                    if x != y {
                        if verbose {
                            put_u64(out, off);
                            out.write(b" ");
                            put_oct3(out, x);
                            if print_bytes {
                                out.write(b" ");
                                put_desc(out, x);
                            }
                            out.write(b" ");
                            put_oct3(out, y);
                            if print_bytes {
                                out.write(b" ");
                                put_desc(out, y);
                            }
                            out.write(b"\n");
                            differ = true;
                        } else {
                            if !quiet {
                                putb(out, name1);
                                out.write(b" ");
                                putb(out, name2);
                                puts(out, " differ: byte ");
                                put_u64(out, off);
                                puts(out, ", line ");
                                put_u64(out, s1.line);
                                if print_bytes {
                                    puts(out, " is ");
                                    put_oct3(out, x);
                                    out.write(b" ");
                                    put_desc(out, x);
                                    out.write(b" ");
                                    put_oct3(out, y);
                                    out.write(b" ");
                                    put_desc(out, y);
                                }
                                out.write(b"\n");
                            }
                            rc = 1;
                            break;
                        }
                    }
                    if x == b'\n' {
                        s1.line += 1;
                    }
                    if y == b'\n' {
                        s2.line += 1;
                    }
                }
            }
        }
    }
    close_stream(&mut s1.stream);
    close_stream(&mut s2.stream);
    rc
}

fn open_side(shell: &Shell, name: &[u8], out: &mut dyn Sink) -> Option<Stream> {
    if name == b"-" {
        return Some(Stream::stdin());
    }
    let mut abs = [0u8; PATH_MAX];
    let n = shell.abs_path(name, &mut abs);
    if n == 0 {
        diag(out, name, "No such file or directory");
        return None;
    }
    let ap = to_str(&abs[..n]);
    match fs::stat(ap) {
        None => {
            diag(out, name, "No such file or directory");
            None
        }
        Some(st) if st.mode == fs::MODE_DIR => {
            diag(out, name, "Is a directory");
            None
        }
        Some(_) => match fs::open(ap, false) {
            Some(fd) => Some(Stream::file(fd)),
            None => {
                diag(out, name, "Permission denied");
                None
            }
        },
    }
}

fn close_stream(s: &mut Stream) {
    if !s.is_stdin {
        fs::close(s.fd);
    }
}
