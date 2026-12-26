//! `xxd`: make a hex dump or C include file from a byte stream.
//!
//! Matches the commonly used `xxd 2021-10-22` option set: normal 16-bit
//! grouped hex dumps, `-b` binary digits, `-e` little-endian word groups,
//! `-i` C include output, `-ps` plain hex, `-c`/`-g`/`-l`/`-s`/`-o`, `-u`,
//! `-d`, `-a` autoskip (for hex/bit/endian dumps), stdin/outfile support and
//! xxd's exit codes (1 usage, 2 input, 3 output, 4 seek).  Reverse mode
//! (`-r`) and EBCDIC translation (`-E`) are explicitly rejected rather than
//! silently mis-handled.  All buffers are fixed static storage (no heap).

use super::{to_str, Cmd, Sink, Shell, Stdin, PATH_MAX};
use crate::fs;

const XXD_HELP: &str = r#"Usage:
       xxd [options] [infile [outfile]]
    or
       xxd -r [-s [-]offset] [-c cols] [-ps] [infile [outfile]]
Options:
    -a          toggle autoskip: A single '*' replaces nul-lines. Default off.
    -b          binary digit dump (incompatible with -ps,-i,-r). Default hex.
    -C          capitalize variable names in C include file style (-i).
    -c cols     format <cols> octets per line. Default 16 (-i: 12, -ps: 30).
    -E          show characters in EBCDIC. Default ASCII.
    -e          little-endian dump (incompatible with -ps,-i,-r).
    -g bytes    number of octets per group in normal output. Default 2 (-e: 4).
    -h          print this summary.
    -i          output in C include file style.
    -l len      stop after <len> octets.
    -o off      add <off> to the displayed file position.
    -ps         output in postscript plain hexdump style.
    -r          reverse operation: convert (or patch) hexdump into binary.
    -r -s off   revert with <off> added to file positions found in hexdump.
    -d          show offset in decimal instead of hex.
    -s [+][-]seek  start at <seek> bytes abs. (or +: rel.) infile offset.
    -u          use upper case hex letters.
    -v          show version: "xxd (Novus OS nsh) 1.0".
"#;

const VERSION: &str = "xxd (Novus OS nsh) 1.0\n";

const MAX_LINE: usize = 256;
const BUF_CAP: usize = 4096;
const VAR_CAP: usize = PATH_MAX + 8;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Normal,
    Bits,
    Endian,
    Include,
    Plain,
}

struct Opts {
    mode: Mode,
    cols: usize,
    cols_set: bool,
    grp: usize,
    grp_set: bool,
    autoskip: bool,
    dec: bool,
    upper: bool,
    cap_var: bool,
    offset: i64,
    seek: i64,
    limit: Option<u64>,
    infile: usize,
    outfile: usize,
    has_in: bool,
    has_out: bool,
}

fn puts(out: &mut dyn Sink, s: &str) {
    out.write(s.as_bytes());
}

fn putb(out: &mut dyn Sink, b: &[u8]) {
    out.write(b);
}

fn diag_file(out: &mut dyn Sink, name: &[u8], msg: &str) {
    puts(out, "xxd: ");
    putb(out, name);
    puts(out, ": ");
    puts(out, msg);
    puts(out, "\n");
}

fn usage(out: &mut dyn Sink) -> i32 {
    puts(out, XXD_HELP);
    1
}

fn unsupported(out: &mut dyn Sink, opt: &str) -> i32 {
    puts(out, "xxd: option '");
    puts(out, opt);
    puts(out, "' is not supported by nsh xxd\n");
    1
}

fn seek_error(out: &mut dyn Sink) -> i32 {
    puts(out, "xxd: Sorry, cannot seek.\n");
    4
}

fn is_space(b: u8) -> bool {
    b == b' ' || b == b'\t' || b == b'\n' || b == b'\r' || b == 0x0b || b == 0x0c
}

/// xxd parses numeric options like strtol(base 0): leading whitespace and a
/// sign are accepted, `0x` is hexadecimal, a leading `0` is octal, trailing
/// characters are ignored, and an unparseable string becomes 0.
fn parse_num(arg: &[u8]) -> i64 {
    let mut p = 0usize;
    while p < arg.len() && is_space(arg[p]) {
        p += 1;
    }
    let mut neg = false;
    if p < arg.len() && (arg[p] == b'+' || arg[p] == b'-') {
        neg = arg[p] == b'-';
        p += 1;
    }
    let mut base: u64 = 10;
    if p < arg.len() && arg[p] == b'0' {
        if p + 1 < arg.len() && (arg[p + 1] == b'x' || arg[p + 1] == b'X') {
            if p + 2 < arg.len() && arg[p + 2].is_ascii_hexdigit() {
                base = 16;
                p += 2;
            } else {
                return 0;
            }
        } else {
            base = 8;
        }
    }
    let mut val: u64 = 0;
    let mut overflow = false;
    while p < arg.len() {
        let c = arg[p];
        let d = match c {
            b'0'..=b'9' => (c - b'0') as u64,
            b'a'..=b'f' => (c - b'a' + 10) as u64,
            b'A'..=b'F' => (c - b'A' + 10) as u64,
            _ => break,
        };
        if d >= base {
            break;
        }
        if !overflow {
            match val.checked_mul(base).and_then(|v| v.checked_add(d)) {
                Some(v) if v <= i64::MAX as u64 + 1 => val = v,
                _ => {
                    overflow = true;
                    val = if neg { i64::MAX as u64 + 1 } else { i64::MAX as u64 };
                }
            }
        }
        p += 1;
    }
    if neg {
        if overflow || val >= i64::MAX as u64 + 1 {
            i64::MIN
        } else {
            -(val as i64)
        }
    } else if overflow || val > i64::MAX as u64 {
        i64::MAX
    } else {
        val as i64
    }
}

struct ByteIn {
    fd: u64,
    is_stdin: bool,
    buf: [u8; BUF_CAP],
    pos: usize,
    len: usize,
    eof: bool,
    err: bool,
}

impl ByteIn {
    fn stdin() -> ByteIn {
        ByteIn { fd: 0, is_stdin: true, buf: [0; BUF_CAP], pos: 0, len: 0, eof: false, err: false }
    }

    fn file(fd: u64) -> ByteIn {
        ByteIn { fd, is_stdin: false, buf: [0; BUF_CAP], pos: 0, len: 0, eof: false, err: false }
    }

    fn read_line(&mut self, dst: &mut [u8], max: usize, stdin: &mut Stdin) -> usize {
        let mut got = 0usize;
        while got < max {
            if self.pos >= self.len {
                if self.eof || self.err {
                    break;
                }
                let n = if self.is_stdin {
                    stdin.read(&mut self.buf)
                } else {
                    let r = fs::read(self.fd, &mut self.buf);
                    if r < 0 {
                        self.err = true;
                        0
                    } else {
                        r as usize
                    }
                };
                self.pos = 0;
                self.len = n;
                if n == 0 {
                    self.eof = true;
                    break;
                }
            }
            let take = (self.len - self.pos).min(max - got);
            dst[got..got + take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            got += take;
        }
        got
    }
}

struct Output {
    fd: Option<u64>,
    failed: bool,
}

impl Output {
    fn stdout() -> Output {
        Output { fd: None, failed: false }
    }

    fn file(fd: u64) -> Output {
        Output { fd: Some(fd), failed: false }
    }

    fn write(&mut self, sink: &mut dyn Sink, b: &[u8]) {
        if let Some(fd) = self.fd {
            if !fs::write_all(fd, b) {
                self.failed = true;
            }
        } else {
            sink.write(b);
        }
    }

    fn close(&mut self) {
        if let Some(fd) = self.fd {
            fs::close(fd);
            self.fd = None;
        }
    }
}

fn write_u64_dec(out: &mut Output, sink: &mut dyn Sink, mut v: u64) {
    let mut buf = [0u8; 24];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    out.write(sink, &buf[i..]);
}

fn write_offset(out: &mut Output, sink: &mut dyn Sink, disp: i64, dec: bool) {
    if dec {
        if disp < 0 {
            out.write(sink, b"-");
            let mag = (disp as u64).wrapping_neg();
            let mut buf = [0u8; 24];
            let mut i = buf.len();
            let mut n = mag;
            loop {
                i -= 1;
                buf[i] = b'0' + (n % 10) as u8;
                n /= 10;
                if n == 0 {
                    break;
                }
            }
            let len = buf.len() - i;
            let mut pad = 7usize;
            while pad > len {
                out.write(sink, b"0");
                pad -= 1;
            }
            out.write(sink, &buf[i..]);
        } else {
            let mut buf = [0u8; 24];
            let mut i = buf.len();
            let mut n = disp as u64;
            loop {
                i -= 1;
                buf[i] = b'0' + (n % 10) as u8;
                n /= 10;
                if n == 0 {
                    break;
                }
            }
            let len = buf.len() - i;
            let mut pad = 8usize;
            while pad > len {
                out.write(sink, b"0");
                pad -= 1;
            }
            out.write(sink, &buf[i..]);
        }
    } else {
        let u = disp as u64;
        let digits = b"0123456789abcdef";
        let mut buf = [0u8; 24];
        let mut i = buf.len();
        let mut n = u;
        loop {
            i -= 1;
            buf[i] = digits[(n & 0xf) as usize];
            n >>= 4;
            if n == 0 {
                break;
            }
        }
        let len = buf.len() - i;
        let mut pad = 8usize;
        while pad > len {
            out.write(sink, b"0");
            pad -= 1;
        }
        out.write(sink, &buf[i..]);
    }
    out.write(sink, b": ");
}

fn hex_char(v: u8, upper: bool) -> u8 {
    let c = if v < 10 { b'0' + v } else { b'a' + (v - 10) };
    if upper && c >= b'a' {
        c - 32
    } else {
        c
    }
}

fn write_hex_byte(out: &mut Output, sink: &mut dyn Sink, b: u8, upper: bool) {
    out.write(sink, &[hex_char(b >> 4, upper), hex_char(b & 0xf, upper)]);
}

fn write_bits_byte(out: &mut Output, sink: &mut dyn Sink, b: u8) {
    let mut s = [0u8; 8];
    let mut k = 0usize;
    while k < 8 {
        s[k] = b'0' + ((b >> (7 - k)) & 1);
        k += 1;
    }
    out.write(sink, &s);
}

fn write_spaces(out: &mut Output, sink: &mut dyn Sink, mut n: usize) {
    let spaces = [b' '; 64];
    while n > 0 {
        let k = n.min(spaces.len());
        out.write(sink, &spaces[..k]);
        n -= k;
    }
}

fn sep_count(n: usize, g: usize) -> usize {
    if g == 0 || n == 0 {
        0
    } else {
        (n - 1) / g
    }
}

fn write_ascii(out: &mut Output, sink: &mut dyn Sink, line: &[u8]) {
    for &b in line {
        let c = if (0x20..=0x7e).contains(&b) { b } else { b'.' };
        out.write(sink, &[c]);
    }
}

fn render_line(
    out: &mut Output,
    sink: &mut dyn Sink,
    opts: &Opts,
    line: &[u8],
    pos: i64,
) {
    let n = line.len();
    if n == 0 {
        return;
    }
    write_offset(out, sink, pos.wrapping_add(opts.offset), opts.dec);
    match opts.mode {
        Mode::Normal => {
            let mut used = 0usize;
            let mut j = 0usize;
            while j < n {
                write_hex_byte(out, sink, line[j], opts.upper);
                used += 2;
                if j + 1 < n && opts.grp > 0 && (j + 1) % opts.grp == 0 {
                    out.write(sink, b" ");
                    used += 1;
                }
                j += 1;
            }
            let width = opts.cols * 2 + sep_count(opts.cols, opts.grp);
            write_spaces(out, sink, width.saturating_sub(used) + 2);
        }
        Mode::Bits => {
            let mut used = 0usize;
            let mut j = 0usize;
            while j < n {
                write_bits_byte(out, sink, line[j]);
                used += 8;
                if j + 1 < n && opts.grp > 0 && (j + 1) % opts.grp == 0 {
                    out.write(sink, b" ");
                    used += 1;
                }
                j += 1;
            }
            let width = opts.cols * 8 + sep_count(opts.cols, opts.grp);
            write_spaces(out, sink, width.saturating_sub(used) + 2);
        }
        Mode::Endian => {
            let g = if opts.grp == 0 { 1 } else { opts.grp };
            let gpl = (opts.cols + g - 1) / g;
            let width = gpl * (2 * g) + gpl.saturating_sub(1);
            let ngroups = (n + g - 1) / g;
            let mut used = 0usize;
            let mut gi = 0usize;
            while gi < ngroups {
                if gi > 0 {
                    out.write(sink, b" ");
                    used += 1;
                }
                let start = gi * g;
                let k = (n - start).min(g);
                if k < g {
                    write_spaces(out, sink, (g - k) * 2);
                    used += (g - k) * 2;
                }
                let mut idx = start + k;
                while idx > start {
                    idx -= 1;
                    write_hex_byte(out, sink, line[idx], opts.upper);
                    used += 2;
                }
                gi += 1;
            }
            write_spaces(out, sink, width.saturating_sub(used) + 2);
        }
        _ => {}
    }
    write_ascii(out, sink, line);
    out.write(sink, b"\n");
}

fn build_var(name: &[u8], cap: bool, buf: &mut [u8; VAR_CAP]) -> usize {
    let mut tmp = [0u8; VAR_CAP];
    let mut l = 0usize;
    for &c in name {
        if l + 4 >= VAR_CAP {
            break;
        }
        tmp[l] = if c.is_ascii_alphanumeric() || c == b'_' { c } else { b'_' };
        l += 1;
    }
    let mut n = 0usize;
    if l > 0 && tmp[0].is_ascii_digit() {
        buf[0] = b'_';
        buf[1] = b'_';
        n = 2;
    }
    let mut k = 0usize;
    while k < l {
        let mut c = tmp[k];
        if cap && c.is_ascii_lowercase() {
            c -= 32;
        }
        if n < VAR_CAP {
            buf[n] = c;
            n += 1;
        }
        k += 1;
    }
    if n == 0 {
        buf[0] = b'_';
        n = 1;
    }
    n
}

fn write_var_name(
    out: &mut Output,
    sink: &mut dyn Sink,
    base: &[u8; VAR_CAP],
    bn: usize,
    suffix: &[u8],
) {
    out.write(sink, &base[..bn]);
    out.write(sink, suffix);
}

fn open_input(
    shell: &Shell,
    name: &[u8],
    out: &mut dyn Sink,
) -> Result<(u64, bool), i32> {
    if name == b"-" {
        return Ok((0, true));
    }
    let mut abs = [0u8; PATH_MAX];
    let n = shell.abs_path(name, &mut abs);
    if n == 0 {
        diag_file(out, name, "No such file or directory");
        return Err(2);
    }
    let ap = to_str(&abs[..n]);
    match fs::stat(ap) {
        None => {
            if fs::stat_code(ap) == fs::ERR_DENIED {
                diag_file(out, name, "Permission denied");
            } else {
                diag_file(out, name, "No such file or directory");
            }
            Err(2)
        }
        Some(st) if st.mode == fs::MODE_DIR => {
            puts(out, "xxd: Is a directory\n");
            Err(2)
        }
        Some(_) => match fs::open(ap, false) {
            Some(fd) => Ok((fd, false)),
            None => {
                diag_file(out, name, "Permission denied");
                Err(2)
            }
        },
    }
}

fn open_output(
    shell: &Shell,
    name: &[u8],
    out: &mut dyn Sink,
) -> Result<Output, i32> {
    if name == b"-" {
        return Ok(Output::stdout());
    }
    let mut abs = [0u8; PATH_MAX];
    let n = shell.abs_path(name, &mut abs);
    if n == 0 {
        diag_file(out, name, "No such file or directory");
        return Err(3);
    }
    let ap = to_str(&abs[..n]);
    if let Some(st) = fs::stat(ap) {
        if st.mode == fs::MODE_DIR {
            diag_file(out, name, "Is a directory");
            return Err(3);
        }
    }
    let flags = fs::O_WRONLY | fs::O_CREAT | fs::O_TRUNC;
    match fs::openat(fs::AT_FDCWD, ap, flags) {
        Ok(fd) => Ok(Output::file(fd)),
        Err(code) => {
            if code == fs::ERR_DENIED || fs::stat_code(ap) == fs::ERR_DENIED {
                diag_file(out, name, "Permission denied");
            } else if fs::stat(ap).is_some() {
                diag_file(out, name, "Permission denied");
            } else {
                diag_file(out, name, "No such file or directory");
            }
            Err(3)
        }
    }
}

fn do_seek(
    fd: u64,
    is_stdin: bool,
    seek: i64,
    stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> Result<i64, i32> {
    if seek == 0 {
        return Ok(0);
    }
    if is_stdin {
        if seek < 0 {
            return Err(seek_error(out));
        }
        let mut left = seek as u64;
        let mut tmp = [0u8; 1024];
        while left > 0 {
            let want = (left as usize).min(tmp.len());
            let n = stdin.read(&mut tmp[..want]);
            if n == 0 {
                return Err(seek_error(out));
            }
            left -= n as u64;
        }
        return Ok(seek);
    }
    let r = if seek < 0 {
        fs::lseek(fd, seek, fs::SEEK_END)
    } else {
        fs::lseek(fd, seek, fs::SEEK_SET)
    };
    if r < 0 {
        Err(seek_error(out))
    } else {
        Ok(r)
    }
}

fn run_plain(
    inp: &mut ByteIn,
    out: &mut Output,
    sink: &mut dyn Sink,
    opts: &Opts,
    limit: Option<u64>,
    stdin: &mut Stdin,
) {
    let mut rem = limit.unwrap_or(u64::MAX);
    let mut line = [0u8; MAX_LINE];
    while rem > 0 {
        let max = (opts.cols as u64).min(rem) as usize;
        let n = inp.read_line(&mut line, max, stdin);
        if n == 0 {
            break;
        }
        let mut j = 0usize;
        while j < n {
            write_hex_byte(out, sink, line[j], opts.upper);
            j += 1;
        }
        out.write(sink, b"\n");
        rem -= n as u64;
    }
}

fn run_include(
    inp: &mut ByteIn,
    out: &mut Output,
    sink: &mut dyn Sink,
    opts: &Opts,
    limit: Option<u64>,
    stdin: &mut Stdin,
    var_name: &[u8],
    is_stdin: bool,
) {
    let mut base = [0u8; VAR_CAP];
    let mut lenvar = [0u8; VAR_CAP];
    let mut ln = 0usize;
    if !is_stdin {
        let bn = build_var(var_name, opts.cap_var, &mut base);
        lenvar[..bn].copy_from_slice(&base[..bn]);
        ln = bn;
        let suffix: &[u8] = if opts.cap_var { b"_LEN" } else { b"_len" };
        let mut si = 0usize;
        while si < suffix.len() && ln < VAR_CAP {
            lenvar[ln] = suffix[si];
            ln += 1;
            si += 1;
        }
        out.write(sink, b"unsigned char ");
        out.write(sink, &base[..bn]);
        out.write(sink, b"[] = {\n");
    }
    let mut rem = limit.unwrap_or(u64::MAX);
    let mut line = [0u8; MAX_LINE];
    let mut count: u64 = 0;
    while rem > 0 {
        let max = (opts.cols as u64).min(rem) as usize;
        let n = inp.read_line(&mut line, max, stdin);
        if n == 0 {
            break;
        }
        let mut j = 0usize;
        while j < n {
            if count == 0 {
                out.write(sink, b"  ");
            } else if count % (opts.cols as u64) == 0 {
                out.write(sink, b",\n  ");
            } else {
                out.write(sink, b", ");
            }
            out.write(sink, if opts.upper { b"0X" } else { b"0x" });
            write_hex_byte(out, sink, line[j], opts.upper);
            count += 1;
            j += 1;
        }
        rem -= n as u64;
    }
    if count > 0 {
        out.write(sink, b"\n");
    }
    if !is_stdin {
        out.write(sink, b"};\nunsigned int ");
        out.write(sink, &lenvar[..ln]);
        out.write(sink, b" = ");
        write_u64_dec(out, sink, count);
        out.write(sink, b";\n");
    }
}

fn run_hex(
    inp: &mut ByteIn,
    out: &mut Output,
    sink: &mut dyn Sink,
    opts: &Opts,
    base: i64,
    limit: Option<u64>,
    stdin: &mut Stdin,
) {
    let mut rem = limit.unwrap_or(u64::MAX);
    let mut pos = base;
    let mut buf = [0u8; MAX_LINE];
    let auto = opts.autoskip;
    let mut run = 0usize;
    let mut l1 = [0u8; MAX_LINE];
    let mut l2 = [0u8; MAX_LINE];
    let mut l3 = [0u8; MAX_LINE];
    let mut p1 = 0i64;
    let mut p2 = 0i64;
    let mut p3 = 0i64;
    let mut skipping = false;
    let mut last_zero = [0u8; MAX_LINE];
    let mut last_n = 0usize;
    let mut last_pos = 0i64;

    while rem > 0 {
        let max = (opts.cols as u64).min(rem) as usize;
        let n = inp.read_line(&mut buf, max, stdin);
        if n == 0 {
            break;
        }
        let line_pos = pos;
        pos = pos.wrapping_add(n as i64);
        rem -= n as u64;
        if !auto {
            render_line(out, sink, opts, &buf[..n], line_pos);
            continue;
        }
        let full_zero = n == opts.cols && buf[..n].iter().all(|&b| b == 0);
        if skipping {
            if full_zero {
                last_zero[..n].copy_from_slice(&buf[..n]);
                last_n = n;
                last_pos = line_pos;
            } else {
                render_line(out, sink, opts, &buf[..n], line_pos);
                skipping = false;
                last_n = 0;
            }
            continue;
        }
        if full_zero {
            if run == 3 {
                render_line(out, sink, opts, &l1[..opts.cols], p1);
                out.write(sink, b"*\n");
                run = 0;
                skipping = true;
                last_zero[..n].copy_from_slice(&buf[..n]);
                last_n = n;
                last_pos = line_pos;
            } else if run == 0 {
                l1[..n].copy_from_slice(&buf[..n]);
                p1 = line_pos;
                run = 1;
            } else if run == 1 {
                l2[..n].copy_from_slice(&buf[..n]);
                p2 = line_pos;
                run = 2;
            } else {
                l3[..n].copy_from_slice(&buf[..n]);
                p3 = line_pos;
                run = 3;
            }
            continue;
        }
        if run == 3 {
            render_line(out, sink, opts, &l1[..opts.cols], p1);
            out.write(sink, b"*\n");
            render_line(out, sink, opts, &buf[..n], line_pos);
            run = 0;
        } else {
            if run >= 1 {
                render_line(out, sink, opts, &l1[..opts.cols], p1);
            }
            if run >= 2 {
                render_line(out, sink, opts, &l2[..opts.cols], p2);
            }
            render_line(out, sink, opts, &buf[..n], line_pos);
            run = 0;
        }
    }
    if auto {
        if skipping {
            if last_n > 0 {
                render_line(out, sink, opts, &last_zero[..last_n], last_pos);
            }
        } else if run == 3 {
            render_line(out, sink, opts, &l1[..opts.cols], p1);
            render_line(out, sink, opts, &l2[..opts.cols], p2);
            render_line(out, sink, opts, &l3[..opts.cols], p3);
        } else {
            if run >= 1 {
                render_line(out, sink, opts, &l1[..opts.cols], p1);
            }
            if run >= 2 {
                render_line(out, sink, opts, &l2[..opts.cols], p2);
            }
        }
    }
}

fn default_cols(mode: Mode) -> usize {
    match mode {
        Mode::Normal => 16,
        Mode::Bits => 6,
        Mode::Endian => 16,
        Mode::Include => 12,
        Mode::Plain => 30,
    }
}

fn default_grp(mode: Mode) -> usize {
    match mode {
        Mode::Normal => 2,
        Mode::Bits => 1,
        Mode::Endian => 4,
        _ => 0,
    }
}

pub(super) fn cmd_xxd(
    shell: &mut Shell,
    cmd: &Cmd,
    stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> i32 {
    let mut opts = Opts {
        mode: Mode::Normal,
        cols: 0,
        cols_set: false,
        grp: 0,
        grp_set: false,
        autoskip: false,
        dec: false,
        upper: false,
        cap_var: false,
        offset: 0,
        seek: 0,
        limit: None,
        infile: 0,
        outfile: 0,
        has_in: false,
        has_out: false,
    };
    let mut i = 1usize;
    let mut first_op = 0usize;
    let mut stop = false;
    while i < cmd.argc {
        let a = cmd.argv[i];
        if a == b"--" {
            i += 1;
            first_op = i;
            stop = true;
            break;
        }
        if a.len() < 2 || a[0] != b'-' {
            first_op = i;
            stop = true;
            break;
        }
        let ch = a[1];
        let mut val: &[u8] = b"";
        match ch {
            b'a' | b'b' | b'C' | b'd' | b'e' | b'h' | b'i' | b'p' | b'u' | b'v' | b'E' | b'r' => {
                // Flags take no argument; xxd ignores any trailing characters.
            }
            b'c' | b'g' | b'l' | b'o' | b's' => {
                if a.len() > 2 {
                    val = &a[2..];
                } else if i + 1 < cmd.argc {
                    i += 1;
                    val = cmd.argv[i];
                } else {
                    return usage(out);
                }
            }
            _ => return usage(out),
        }
        match ch {
            b'a' => opts.autoskip = !opts.autoskip,
            b'b' => opts.mode = Mode::Bits,
            b'C' => opts.cap_var = true,
            b'c' => {
                let v = parse_num(val);
                if v < 0 || v > 256 {
                    puts(out, "xxd: invalid number of columns (max. 256).\n");
                    return 1;
                }
                if v > 0 {
                    opts.cols = v as usize;
                    opts.cols_set = true;
                }
            }
            b'd' => opts.dec = true,
            b'e' => opts.mode = Mode::Endian,
            b'E' => return unsupported(out, "-E"),
            b'g' => {
                let v = parse_num(val);
                if v < 0 {
                    opts.grp_set = false;
                } else {
                    opts.grp = v as usize;
                    opts.grp_set = true;
                }
            }
            b'h' => return usage(out),
            b'i' => opts.mode = Mode::Include,
            b'l' => {
                let v = parse_num(val);
                if v < 0 {
                    opts.limit = None;
                } else {
                    opts.limit = Some(v as u64);
                }
            }
            b'o' => opts.offset = parse_num(val),
            b'p' => opts.mode = Mode::Plain,
            b'r' => return unsupported(out, "-r"),
            b's' => opts.seek = parse_num(val),
            b'u' => opts.upper = true,
            b'v' => {
                puts(out, VERSION);
                return 0;
            }
            _ => return usage(out),
        }
        i += 1;
    }
    if !stop {
        first_op = i;
    }
    let nops = cmd.argc.saturating_sub(first_op);
    if nops > 2 {
        return usage(out);
    }
    if nops >= 1 {
        opts.infile = first_op;
        opts.has_in = true;
    }
    if nops >= 2 {
        opts.outfile = first_op + 1;
        opts.has_out = true;
    }
    if opts.mode == Mode::Endian
        && opts.grp_set
        && opts.grp > 0
        && (opts.grp & (opts.grp - 1)) != 0
    {
        puts(out, "xxd: number of octets per group must be a power of 2 with -e.\n");
        return 1;
    }
    let cols = if opts.cols_set { opts.cols } else { default_cols(opts.mode) };
    opts.cols = cols;
    let g = if opts.grp_set { opts.grp } else { default_grp(opts.mode) };
    opts.grp = if opts.mode == Mode::Endian {
        let base = if g == 0 { cols } else { g };
        base.min(cols)
    } else {
        g
    };

    let in_name: &[u8] = if opts.has_in { cmd.argv[opts.infile] } else { b"-" };
    let out_name: &[u8] = if opts.has_out { cmd.argv[opts.outfile] } else { b"-" };

    let (in_fd, in_stdin) = match open_input(shell, in_name, out) {
        Ok(v) => v,
        Err(rc) => return rc,
    };
    let mut output = match open_output(shell, out_name, out) {
        Ok(o) => o,
        Err(rc) => {
            if !in_stdin {
                fs::close(in_fd);
            }
            return rc;
        }
    };
    let base = match do_seek(in_fd, in_stdin, opts.seek, stdin, out) {
        Ok(b) => b,
        Err(rc) => {
            if !in_stdin {
                fs::close(in_fd);
            }
            output.close();
            return rc;
        }
    };
    let mut inp = if in_stdin { ByteIn::stdin() } else { ByteIn::file(in_fd) };
    match opts.mode {
        Mode::Plain => run_plain(&mut inp, &mut output, out, &opts, opts.limit, stdin),
        Mode::Include => run_include(
            &mut inp,
            &mut output,
            out,
            &opts,
            opts.limit,
            stdin,
            in_name,
            in_stdin,
        ),
        _ => run_hex(&mut inp, &mut output, out, &opts, base, opts.limit, stdin),
    }
    let failed = output.failed;
    output.close();
    if !in_stdin {
        fs::close(in_fd);
    }
    if inp.err {
        puts(out, "xxd: Input/output error\n");
        return 2;
    }
    if failed {
        return 3;
    }
    0
}