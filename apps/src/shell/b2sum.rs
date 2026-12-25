//! `b2sum`: print or check BLAKE2b message digests (RFC 7693).
//!
//! Matches GNU coreutils `b2sum` 8.32: 512-bit digest by default, `-l BITS`
//! for 8..512-bit digests in multiples of 8, binary/text markers, BSD tag
//! format, NUL-terminated `-z` output, and `-c` verification of classic or
//! tag checksum lists.  Input is hashed in `fs::IO_MAX` chunks with no heap.

use super::{to_str, Cmd, Sink, Shell, Stdin, MAX_ARGS, PATH_MAX};
use crate::fs;

const TRY: &[u8] = b"Try 'b2sum --help' for more information.\n";

const IV: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];

const SIGMA: [[usize; 16]; 12] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
];

fn puts(out: &mut dyn Sink, s: &str) {
    out.write(s.as_bytes());
}

fn putb(out: &mut dyn Sink, b: &[u8]) {
    out.write(b);
}

fn put_u64(out: &mut dyn Sink, mut n: u64) {
    let mut b = [0u8; 20];
    let mut i = b.len();
    if n == 0 {
        out.write(b"0");
        return;
    }
    while n > 0 {
        i -= 1;
        b[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    out.write(&b[i..]);
}

fn put_usize(out: &mut dyn Sink, n: usize) {
    put_u64(out, n as u64);
}

#[derive(Clone)]
pub(super) struct Blake2b {
    h: [u64; 8],
    buf: [u8; 128],
    blen: usize,
    total: u128,
    outlen: usize,
}

impl Blake2b {
    pub(super) fn new(outlen: usize) -> Blake2b {
        let mut h = IV;
        h[0] ^= 0x01010000 ^ (outlen as u64);
        Blake2b {
            h,
            buf: [0u8; 128],
            blen: 0,
            total: 0,
            outlen,
        }
    }

    fn g(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize, x: u64, y: u64) {
        v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
        v[d] = (v[d] ^ v[a]).rotate_right(32);
        v[c] = v[c].wrapping_add(v[d]);
        v[b] = (v[b] ^ v[c]).rotate_right(24);
        v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
        v[d] = (v[d] ^ v[a]).rotate_right(16);
        v[c] = v[c].wrapping_add(v[d]);
        v[b] = (v[b] ^ v[c]).rotate_right(63);
    }

    fn compress(&mut self, block: &[u8; 128], last: bool) {
        let mut m = [0u64; 16];
        let mut k = 0usize;
        while k < 16 {
            let o = k * 8;
            m[k] = u64::from_le_bytes([
                block[o],
                block[o + 1],
                block[o + 2],
                block[o + 3],
                block[o + 4],
                block[o + 5],
                block[o + 6],
                block[o + 7],
            ]);
            k += 1;
        }
        let mut v = [0u64; 16];
        let mut i = 0usize;
        while i < 8 {
            v[i] = self.h[i];
            v[i + 8] = IV[i];
            i += 1;
        }
        v[12] ^= self.total as u64;
        v[13] ^= (self.total >> 64) as u64;
        if last {
            v[14] = !v[14];
        }
        let mut r = 0usize;
        while r < 12 {
            let s = &SIGMA[r];
            Self::g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
            Self::g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
            Self::g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
            Self::g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
            Self::g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
            Self::g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
            Self::g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
            Self::g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
            r += 1;
        }
        i = 0;
        while i < 8 {
            self.h[i] ^= v[i] ^ v[i + 8];
            i += 1;
        }
    }

    pub(super) fn update(&mut self, data: &[u8]) {
        for &b in data {
            if self.blen == 128 {
                let block = self.buf;
                self.compress(&block, false);
                self.blen = 0;
            }
            self.buf[self.blen] = b;
            self.blen += 1;
            self.total += 1;
        }
    }

    pub(super) fn finalize(mut self) -> [u8; 64] {
        let mut k = self.blen;
        while k < 128 {
            self.buf[k] = 0;
            k += 1;
        }
        let block = self.buf;
        self.compress(&block, true);
        let mut out = [0u8; 64];
        let mut i = 0usize;
        while i < self.outlen {
            out[i] = (self.h[i / 8] >> (8 * (i % 8))) as u8;
            i += 1;
        }
        out
    }
}

fn hash_stdin_into(stdin: &mut Stdin, outlen: usize) -> [u8; 64] {
    let mut h = Blake2b::new(outlen);
    let mut buf = [0u8; fs::IO_MAX];
    loop {
        let n = stdin.read(&mut buf);
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    h.finalize()
}

fn print_hex(out: &mut dyn Sink, dig: &[u8; 64], len: usize) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut i = 0usize;
    while i < len {
        out.write(&[HEX[(dig[i] >> 4) as usize], HEX[(dig[i] & 15) as usize]]);
        i += 1;
    }
}

fn needs_escape(name: &[u8]) -> bool {
    name.iter().any(|&b| b == b'\\' || b == b'\n')
}

fn emit_escaped(out: &mut dyn Sink, name: &[u8]) {
    for &b in name {
        if b == b'\\' {
            puts(out, "\\\\");
        } else if b == b'\n' {
            puts(out, "\\n");
        } else {
            out.write(&[b]);
        }
    }
}

fn emit_digest(
    out: &mut dyn Sink,
    dig: &[u8; 64],
    dlen: usize,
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
        if dlen == 64 {
            puts(out, "BLAKE2b (");
        } else {
            puts(out, "BLAKE2b-");
            put_usize(out, dlen * 8);
            puts(out, " (");
        }
        if esc {
            emit_escaped(out, name);
        } else {
            putb(out, name);
        }
        puts(out, ") = ");
        print_hex(out, dig, dlen);
    } else {
        print_hex(out, dig, dlen);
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

enum HErr {
    BadPath,
    Missing,
    Directory,
    Open,
    Read,
}

fn diag(out: &mut dyn Sink, name: &[u8], e: HErr) {
    puts(out, "b2sum: ");
    putb(out, name);
    puts(out, ": ");
    puts(out, match e {
        HErr::BadPath => "File name too long",
        HErr::Missing => "No such file or directory",
        HErr::Directory => "Is a directory",
        HErr::Open => "Permission denied",
        HErr::Read => "Input/output error",
    });
    puts(out, "\n");
}

fn hash_named(shell: &Shell, name: &[u8], stdin: &mut Stdin, outlen: usize) -> Result<[u8; 64], HErr> {
    if name == b"-" {
        return Ok(hash_stdin_into(stdin, outlen));
    }
    let mut abs = [0u8; PATH_MAX];
    let n = shell.abs_path(name, &mut abs);
    if n == 0 {
        return Err(HErr::BadPath);
    }
    let ap = to_str(&abs[..n]);
    match fs::stat(ap) {
        None => return Err(HErr::Missing),
        Some(s) if s.mode == fs::MODE_DIR => return Err(HErr::Directory),
        Some(_) => {}
    }
    let fd = match fs::open(ap, false) {
        Some(f) => f,
        None => return Err(HErr::Open),
    };
    let mut h = Blake2b::new(outlen);
    let mut buf = [0u8; fs::IO_MAX];
    loop {
        let r = fs::read(fd, &mut buf);
        if r < 0 {
            fs::close(fd);
            return Err(HErr::Read);
        }
        if r == 0 {
            break;
        }
        h.update(&buf[..r as usize]);
    }
    fs::close(fd);
    Ok(h.finalize())
}

fn parse_len(v: &[u8], out: &mut dyn Sink) -> Option<usize> {
    if v.is_empty() {
        puts(out, "b2sum: invalid length: ''\n");
        return None;
    }
    let mut n: u128 = 0;
    for &c in v {
        if c < b'0' || c > b'9' {
            puts(out, "b2sum: invalid length: '");
            putb(out, v);
            puts(out, "'\n");
            return None;
        }
        n = n * 10 + (c - b'0') as u128;
        if n > 1_000_000_000 {
            n = 1_000_000_001;
        }
    }
    let bits = n as u64;
    if bits == 0 {
        return Some(64);
    }
    if bits % 8 != 0 {
        puts(out, "b2sum: invalid length: '");
        putb(out, v);
        puts(out, "'\n");
        puts(out, "b2sum: length is not a multiple of 8\n");
        return None;
    }
    if bits > 512 {
        puts(out, "b2sum: invalid length: '");
        putb(out, v);
        puts(out, "'\n");
        puts(out, "b2sum: maximum digest length for 'blake2b' is 512 bits\n");
        return None;
    }
    Some((bits / 8) as usize)
}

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
    dlen: usize,
    mode_set: bool,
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
        dlen: 64,
        mode_set: false,
    };
    let mut nops = 0usize;
    let mut only = false;
    let mut i = 1usize;
    while i < cmd.argc {
        let a = cmd.argv[i];
        if !only && a == b"--" {
            only = true;
            i += 1;
            continue;
        }
        if !only && a.len() > 2 && a[0] == b'-' && a[1] == b'-' {
            let body = &a[2..];
            let mut eq = None;
            let mut k = 0usize;
            while k < body.len() {
                if body[k] == b'=' {
                    eq = Some(k);
                    break;
                }
                k += 1;
            }
            let name = match eq {
                Some(k) => &body[..k],
                None => body,
            };
            let val = eq.map(|k| &body[k + 1..]);
            let known = matches!(
                name,
                b"binary" | b"text" | b"check" | b"tag" | b"zero" | b"quiet" | b"status"
                    | b"warn" | b"strict" | b"ignore-missing" | b"help" | b"version" | b"length"
            );
            if !known {
                puts(out, "b2sum: unrecognized option '--");
                putb(out, body);
                puts(out, "'\n");
                out.write(TRY);
                return Err(1);
            }
            if name == b"length" {
                let v: &[u8] = match val {
                    Some(v) => v,
                    None => {
                        if i + 1 >= cmd.argc {
                            puts(out, "b2sum: option '--length' requires an argument\n");
                            out.write(TRY);
                            return Err(1);
                        }
                        i += 1;
                        cmd.argv[i]
                    }
                };
                match parse_len(v, out) {
                    Some(d) => o.dlen = d,
                    None => return Err(1),
                }
                i += 1;
                continue;
            }
            if eq.is_some() {
                puts(out, "b2sum: option '--");
                putb(out, name);
                puts(out, "' doesn't allow an argument\n");
                out.write(TRY);
                return Err(1);
            }
            match name {
                b"binary" => { o.binary = true; o.mode_set = true; }
                b"text" => { o.binary = false; o.mode_set = true; }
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
        if !only && a.len() > 1 && a[0] == b'-' {
            let mut j = 1usize;
            while j < a.len() {
                match a[j] {
                    b'b' => { o.binary = true; o.mode_set = true; }
                    b't' => { o.binary = false; o.mode_set = true; }
                    b'c' => o.check = true,
                    b'w' => o.warn = true,
                    b'z' => o.zero = true,
                    b'l' => {
                        let v: &[u8] = if j + 1 < a.len() {
                            &a[j + 1..]
                        } else if i + 1 < cmd.argc {
                            i += 1;
                            cmd.argv[i]
                        } else {
                            puts(out, "b2sum: option requires an argument -- 'l'\n");
                            out.write(TRY);
                            return Err(1);
                        };
                        match parse_len(v, out) {
                            Some(d) => o.dlen = d,
                            None => return Err(1),
                        }
                        j = a.len();
                        continue;
                    }
                    ch => {
                        puts(out, "b2sum: invalid option -- '");
                        out.write(&[ch]);
                        puts(out, "'\n");
                        out.write(TRY);
                        return Err(1);
                    }
                }
                j += 1;
            }
            i += 1;
            continue;
        }
        if nops >= MAX_ARGS {
            puts(out, "b2sum: too many operands\n");
            return Err(2);
        }
        ops[nops] = i;
        nops += 1;
        i += 1;
    }
    Ok((o, nops))
}

/* ---- checksum-list verification ------------------------------------ */

struct CheckStats {
    matched: bool,
    mismatch: usize,
    unreadable: usize,
    malformed: usize,
    properly_formatted: bool,
    bsd_reversed: i8,
}

impl CheckStats {
    fn new() -> CheckStats {
        CheckStats {
            matched: false,
            mismatch: 0,
            unreadable: 0,
            malformed: 0,
            properly_formatted: false,
            bsd_reversed: -1,
        }
    }
}

fn is_white(c: u8) -> bool {
    c == b' ' || c == b'\t'
}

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

fn parse_hex_digest(hex: &[u8], dig: &mut [u8; 64]) -> Option<usize> {
    if hex.len() < 2 || hex.len() > 128 || hex.len() % 2 != 0 {
        return None;
    }
    let n = hex.len() / 2;
    let mut k = 0usize;
    while k < n {
        let hi = match hex[k * 2] {
            b'0'..=b'9' => hex[k * 2] - b'0',
            b'a'..=b'f' => hex[k * 2] - b'a' + 10,
            b'A'..=b'F' => hex[k * 2] - b'A' + 10,
            _ => return None,
        };
        let lo = match hex[k * 2 + 1] {
            b'0'..=b'9' => hex[k * 2 + 1] - b'0',
            b'a'..=b'f' => hex[k * 2 + 1] - b'a' + 10,
            b'A'..=b'F' => hex[k * 2 + 1] - b'A' + 10,
            _ => return None,
        };
        dig[k] = (hi << 4) | lo;
        k += 1;
    }
    Some(n)
}

struct ParsedLine<'a> {
    name: &'a [u8],
    expect: [u8; 64],
    dlen: usize,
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
    if body.starts_with(b"BLAKE2b") {
        let mut j = 7usize;
        let mut dlen = 64usize;
        if j < body.len() && body[j] == b'-' {
            j += 1;
            let ds = j;
            while j < body.len() && body[j].is_ascii_digit() {
                j += 1;
            }
            if j == ds || j - ds > 4 {
                return None;
            }
            let mut bits = 0usize;
            let mut q = ds;
            while q < j {
                bits = bits * 10 + (body[q] - b'0') as usize;
                q += 1;
            }
            if bits == 0 || bits > 512 || bits % 8 != 0 {
                return None;
            }
            dlen = bits / 8;
        }
        if j < body.len() && body[j] == b' ' {
            j += 1;
        }
        if j >= body.len() || body[j] != b'(' {
            return None;
        }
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
        let mut expect = [0u8; 64];
        let n = parse_hex_digest(hex, &mut expect)?;
        if n != dlen {
            return None;
        }
        return Some(ParsedLine { name, expect, dlen });
    }
    if body.len() < 16 {
        return None;
    }
    let mut hexend = 0usize;
    while hexend < body.len() && body[hexend] != b' ' && body[hexend] != b'\t' {
        hexend += 1;
    }
    let mut expect = [0u8; 64];
    let dlen = parse_hex_digest(&body[..hexend], &mut expect)?;
    if hexend >= body.len() {
        return None;
    }
    let mut q = hexend + 1;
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
    Some(ParsedLine { name, expect, dlen })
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
    st: &mut CheckStats,
) {
    if line.first() == Some(&b'#') {
        return;
    }
    let mut dec = [0u8; 2048];
    let parsed = if overflow {
        None
    } else {
        parse_check_line(line, &mut dec, &mut st.bsd_reversed)
    };
    let p = match parsed {
        Some(p) => p,
        None => {
            st.malformed += 1;
            if o.warn && !o.status {
                puts(out, "b2sum: ");
                putb(out, list_name);
                puts(out, ": ");
                put_usize(out, lineno);
                puts(out, ": improperly formatted BLAKE2 checksum line\n");
            }
            return;
        }
    };
    st.properly_formatted = true;
    match hash_named(shell, p.name, stdin, p.dlen) {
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
            if actual[..p.dlen] == p.expect[..p.dlen] {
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
            out: &mut dyn Sink, st: &mut CheckStats) {
        self.lineno += 1;
        let mut n = self.len;
        if n > 0 && self.buf[n - 1] == b'\r' {
            n -= 1;
        }
        let line = &self.buf[..n];
        list_line(line, self.lineno, self.overflow, list_name, o, shell, stdin, out, st);
        self.len = 0;
        self.overflow = false;
    }

    fn feed(&mut self, chunk: &[u8], list_name: &[u8], o: &Opts, shell: &mut Shell,
            stdin: &mut Stdin, out: &mut dyn Sink, st: &mut CheckStats) {
        let mut i = 0usize;
        while i < chunk.len() {
            let b = chunk[i];
            if b == b'\n' {
                self.emit(list_name, o, shell, stdin, out, st);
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
              out: &mut dyn Sink, st: &mut CheckStats) {
        if self.len != 0 || self.overflow {
            self.emit(list_name, o, shell, stdin, out, st);
        }
    }
}

fn check_finish(list_name: &[u8], o: &Opts, out: &mut dyn Sink, st: &CheckStats) -> bool {
    if !st.properly_formatted {
        puts(out, "b2sum: ");
        putb(out, list_name);
        puts(out, ": no properly formatted BLAKE2 checksum lines found\n");
        return false;
    }
    if !o.status {
        if st.malformed > 0 {
            puts(out, "b2sum: WARNING: ");
            put_usize(out, st.malformed);
            if st.malformed == 1 {
                puts(out, " line is improperly formatted\n");
            } else {
                puts(out, " lines are improperly formatted\n");
            }
        }
        if st.unreadable > 0 {
            puts(out, "b2sum: WARNING: ");
            put_usize(out, st.unreadable);
            if st.unreadable == 1 {
                puts(out, " listed file could not be read\n");
            } else {
                puts(out, " listed files could not be read\n");
            }
        }
        if st.mismatch > 0 {
            puts(out, "b2sum: WARNING: ");
            put_usize(out, st.mismatch);
            if st.mismatch == 1 {
                puts(out, " computed checksum did NOT match\n");
            } else {
                puts(out, " computed checksums did NOT match\n");
            }
        }
        if o.ignore_missing && !st.matched {
            puts(out, "b2sum: ");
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
    let mut lb = LineBuf::new();
    let mut st = CheckStats::new();
    if use_stdin {
        let dname: &[u8] = b"'standard input'";
        let mut buf = [0u8; fs::IO_MAX];
        loop {
            let n = stdin.read(&mut buf);
            if n == 0 {
                break;
            }
            lb.feed(&buf[..n], dname, o, shell, stdin, out, &mut st);
        }
        lb.finish(dname, o, shell, stdin, out, &mut st);
        return check_finish(dname, o, out, &st);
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
        lb.feed(&buf[..r as usize], list_name, o, shell, stdin, out, &mut st);
    }
    fs::close(fd);
    if !ok {
        return false;
    }
    lb.finish(list_name, o, shell, stdin, out, &mut st);
    check_finish(list_name, o, out, &st)
}

const HELP: &[u8] = b"Usage: b2sum [OPTION]... [FILE]...\n\
Print or check BLAKE2 (512-bit) checksums.\n\
\n\
With no FILE, or when FILE is -, read standard input.\n\
\n\
  -b, --binary         read in binary mode\n\
  -c, --check          read BLAKE2 sums from the FILEs and check them\n\
  -l, --length         digest length in bits; must not exceed the maximum for\n\
                       the blake2 algorithm and must be a multiple of 8\n\
      --tag            create a BSD-style checksum\n\
  -t, --text           read in text mode (default)\n\
  -z, --zero           end each output line with NUL, not newline,\n\
                       and disable file name escaping\n\
\n\
The following five options are useful only when verifying checksums:\n\
      --ignore-missing  don't fail or report status for missing files\n\
      --quiet          don't print OK for each successfully verified file\n\
      --status         don't output anything, status code shows success\n\
      --strict         exit non-zero for improperly formatted checksum lines\n\
  -w, --warn           warn about improperly formatted checksum lines\n\
\n\
      --help     display this help and exit\n\
      --version  output version information and exit\n";

pub(super) fn cmd_b2sum(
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
        out.write(HELP);
        return 0;
    }
    if o.version {
        puts(out, "b2sum (Novus OS nsh) 1.0\n");
        return 0;
    }
    if !o.check {
        let mut rc = 0i32;
        if nops == 0 {
            let dig = hash_stdin_into(stdin, o.dlen);
            emit_digest(out, &dig, o.dlen, b"-", o.binary, o.tag, o.zero);
            return 0;
        }
        let mut k = 0usize;
        while k < nops {
            let name = cmd.argv[ops[k]];
            match hash_named(shell, name, stdin, o.dlen) {
                Ok(dig) => emit_digest(out, &dig, o.dlen, name, o.binary, o.tag, o.zero),
                Err(e) => {
                    diag(out, name, e);
                    rc = 1;
                }
            }
            k += 1;
        }
        return rc;
    }
    if o.mode_set {
        puts(out, "b2sum: the --binary and --text options are meaningless when verifying checksums\n");
        out.write(TRY);
        return 1;
    }
    if o.tag {
        puts(out, "b2sum: the --tag option is meaningless when verifying checksums\n");
        out.write(TRY);
        return 1;
    }
    if o.zero {
        puts(out, "b2sum: the --zero option is not supported when verifying checksums\n");
        out.write(TRY);
        return 1;
    }
    let mut list_err = false;
    if nops == 0 {
        if !check_list(b"-", true, shell, stdin, out, &o) {
            list_err = true;
        }
    } else {
        let mut k = 0usize;
        while k < nops {
            let name = cmd.argv[ops[k]];
            let use_stdin = name == b"-";
            if !check_list(name, use_stdin, shell, stdin, out, &o) {
                list_err = true;
            }
            k += 1;
        }
    }
    if list_err { 1 } else { 0 }
}