//! `tr`: translate, delete or squeeze bytes from standard input.
//!
//! `tr` was missing from nsh while `cut` and `uniq` were present, so common
//! pipelines such as `echo hello | tr a-z A-Z` failed with "tr: command not
//! found".  The implementation works one byte per domain (POSIX C locale),
//! does not allocate, and streams input in chunks so arbitrarily large pipes
//! and files are handled without a fixed-size line or file buffer.

use super::{Cmd, Sink, Stdin};

const TR_USAGE: &[u8] = b"usage: tr [-cdst] SET1 [SET2]\n";
const MAX_SET: usize = 256;

struct Set {
    data: [u8; MAX_SET],
    len: usize,
}

impl Set {
    fn new() -> Set {
        Set { data: [0u8; MAX_SET], len: 0 }
    }

    fn push(&mut self, b: u8) -> bool {
        if self.len >= MAX_SET {
            return false;
        }
        self.data[self.len] = b;
        self.len += 1;
        true
    }

    fn contains(&self, b: u8) -> bool {
        let mut i = 0usize;
        while i < self.len {
            if self.data[i] == b {
                return true;
            }
            i += 1;
        }
        false
    }

    fn mark(&self, bits: &mut [bool; 256]) {
        let mut i = 0usize;
        while i < self.len {
            bits[self.data[i] as usize] = true;
            i += 1;
        }
    }
}

fn puts(out: &mut dyn Sink, s: &str) {
    out.write(s.as_bytes());
}

fn putb(out: &mut dyn Sink, b: &[u8]) {
    out.write(b);
}

fn usage_err(out: &mut dyn Sink, msg: &str) -> i32 {
    puts(out, msg);
    out.write(TR_USAGE);
    2
}

fn class_bits(name: &[u8], bits: &mut [bool; 256]) -> bool {
    let mut b = 0usize;
    while b < 256 {
        let c = b as u8;
        let hit = if name == b"alpha" {
            c.is_ascii_alphabetic()
        } else if name == b"alnum" {
            c.is_ascii_alphanumeric()
        } else if name == b"digit" {
            c.is_ascii_digit()
        } else if name == b"lower" {
            c.is_ascii_lowercase()
        } else if name == b"upper" {
            c.is_ascii_uppercase()
        } else if name == b"space" {
            c == b' ' || (c >= 0x09 && c <= 0x0d)
        } else if name == b"blank" {
            c == b' ' || c == b'\t'
        } else if name == b"punct" {
            c.is_ascii_punctuation()
        } else if name == b"cntrl" {
            c < 0x20 || c == 0x7f
        } else if name == b"graph" {
            c >= 0x21 && c <= 0x7e
        } else if name == b"print" {
            c >= 0x20 && c <= 0x7e
        } else if name == b"xdigit" {
            c.is_ascii_hexdigit()
        } else {
            return false;
        };
        bits[b] = hit;
        b += 1;
    }
    true
}

/// Read one (possibly backslash-escaped) byte at `spec[*i]`.
fn read_char(spec: &[u8], i: &mut usize) -> u8 {
    if *i >= spec.len() {
        return 0;
    }
    let c = spec[*i];
    *i += 1;
    if c != b'\\' || *i >= spec.len() {
        return c;
    }
    let e = spec[*i];
    *i += 1;
    match e {
        b'a' => 0x07,
        b'b' => 0x08,
        b'f' => 0x0c,
        b'n' => b'\n',
        b'r' => b'\r',
        b't' => b'\t',
        b'v' => 0x0b,
        b'\\' => b'\\',
        b'0'..=b'7' => {
            let mut v: u32 = (e - b'0') as u32;
            let mut n = 1usize;
            while n < 3 && *i < spec.len() && spec[*i] >= b'0' && spec[*i] <= b'7' {
                v = v * 8 + (spec[*i] - b'0') as u32;
                *i += 1;
                n += 1;
            }
            (v & 0xff) as u8
        }
        other => other,
    }
}

/// Parse a class name starting after `[:`; returns updated index past `:]`.
fn parse_class(spec: &[u8], start: usize) -> Option<(&[u8], usize)> {
    let mut k = start;
    while k + 1 < spec.len() {
        if spec[k] == b':' && spec[k + 1] == b']' {
            return Some((&spec[start..k], k + 2));
        }
        k += 1;
    }
    None
}

/// Expand one SET operand.  `repeat_need` is the number of bytes SET2 should
/// have when an unbounded `[c*]` construct is used (ignored for SET1).
fn parse_set(
    spec: &[u8],
    dst: &mut Set,
    is_set2: bool,
    repeat_need: usize,
    errs: &mut dyn Sink,
) -> i32 {
    let mut i = 0usize;
    while i < spec.len() {
        // Class and equivalence constructs.
        if spec[i] == b'[' && i + 1 < spec.len() && spec[i + 1] == b':' {
            if let Some((name, next)) = parse_class(spec, i + 2) {
                let mut bits = [false; 256];
                if !class_bits(name, &mut bits) {
                    puts(errs, "tr: invalid character class '");
                    putb(errs, name);
                    puts(errs, "'\n");
                    return 1;
                }
                let mut b = 0usize;
                while b < 256 {
                    if bits[b] && !dst.push(b as u8) {
                        puts(errs, "tr: too many characters in set\n");
                        return 1;
                    }
                    b += 1;
                }
                i = next;
                // A class cannot be the start of a range.
                if i < spec.len() && spec[i] == b'-' && i + 1 < spec.len() {
                    puts(errs, "tr: range cannot use a character class endpoint\n");
                    return 1;
                }
                continue;
            }
        }
        if spec[i] == b'[' && i + 2 < spec.len() && spec[i + 1] == b'=' {
            let mut k = i + 2;
            while k + 1 < spec.len() && !(spec[k] == b'=' && spec[k + 1] == b']') {
                k += 1;
            }
            if k + 1 < spec.len() {
                let body = &spec[i + 2..k];
                let mut p = 0usize;
                let ch = read_char(body, &mut p);
                if !dst.push(ch) {
                    puts(errs, "tr: too many characters in set\n");
                    return 1;
                }
                i = k + 2;
                continue;
            }
        }
        // Repeat construct `[c*]` / `[c*N]`.
        if spec[i] == b'[' && i + 2 < spec.len() {
            let mut p = i + 1;
            let ch = read_char(spec, &mut p);
            if p < spec.len() && spec[p] == b'*' {
                p += 1;
                let mut count: usize = 0;
                let mut have_count = false;
                while p < spec.len() && spec[p].is_ascii_digit() {
                    have_count = true;
                    count = count.saturating_mul(10).saturating_add((spec[p] - b'0') as usize);
                    p += 1;
                }
                if p < spec.len() && spec[p] == b']' {
                    if !is_set2 {
                        puts(errs, "tr: the [c*] repeat construct may not appear in string1\n");
                        return 1;
                    }
                    let n = if have_count {
                        count
                    } else {
                        let remain = if repeat_need > dst.len {
                            repeat_need - dst.len
                        } else {
                            0
                        };
                        if remain == 0 { 1 } else { remain }
                    };
                    let mut k = 0usize;
                    while k < n {
                        if !dst.push(ch) {
                            puts(errs, "tr: too many characters in set\n");
                            return 1;
                        }
                        k += 1;
                    }
                    i = p + 1;
                    continue;
                }
            }
        }

        let ch = read_char(spec, &mut i);
        if i + 1 < spec.len() && spec[i] == b'-' {
            // Range: `-` is only an operator when a following endpoint exists.
            let mut p = i + 1;
            let end = read_char(spec, &mut p);
            if p <= spec.len() && (ch > end) {
                puts(errs, "tr: range-endpoints of '");
                errs.write(&[ch]);
                puts(errs, "-");
                errs.write(&[end]);
                puts(errs, "' are in reverse collating sequence order\n");
                return 1;
            }
            let mut c = ch as u16;
            while c <= end as u16 {
                if !dst.push(c as u8) {
                    puts(errs, "tr: too many characters in set\n");
                    return 1;
                }
                c += 1;
            }
            i = p;
        } else {
            if !dst.push(ch) {
                puts(errs, "tr: too many characters in set\n");
                return 1;
            }
        }
    }
    0
}

fn emit_bytes(out: &mut dyn Sink, buf: &mut [u8], len: &mut usize) {
    if *len > 0 {
        out.write(&buf[..*len]);
        *len = 0;
    }
}

pub(super) fn cmd_tr(
    _shell: &mut super::Shell,
    cmd: &Cmd,
    stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> i32 {
    let mut complement = false;
    let mut delete = false;
    let mut squeeze = false;
    let mut truncate = false;
    let mut operands: [&[u8]; 4] = [b""; 4];
    let mut nops = 0usize;
    let mut i = 1usize;
    while i < cmd.argc && i < 64 {
        let a = cmd.argv[i];
        if a == b"--" {
            i += 1;
            while i < cmd.argc {
                if nops >= 4 {
                    puts(out, "tr: extra operand '");
                    putb(out, cmd.argv[i]);
                    puts(out, "'\n");
                    out.write(TR_USAGE);
                    return 1;
                }
                operands[nops] = cmd.argv[i];
                nops += 1;
                i += 1;
            }
            break;
        }
        if a.len() > 2 && a[0] == b'-' && a[1] == b'-' {
            let name = &a[2..];
            if name == b"complement" {
                complement = true;
            } else if name == b"delete" {
                delete = true;
            } else if name == b"squeeze-repeats" {
                squeeze = true;
            } else if name == b"truncate-set1" {
                truncate = true;
            } else {
                puts(out, "tr: unrecognized option '");
                putb(out, a);
                puts(out, "'\n");
                out.write(TR_USAGE);
                return 2;
            }
            i += 1;
            continue;
        }
        if a.len() >= 2 && a[0] == b'-' {
            let mut j = 1usize;
            while j < a.len() {
                match a[j] {
                    b'c' => complement = true,
                    b'd' => delete = true,
                    b's' => squeeze = true,
                    b't' => truncate = true,
                    ch => {
                        puts(out, "tr: invalid option -- '");
                        out.write(&[ch]);
                        puts(out, "'\n");
                        out.write(TR_USAGE);
                        return 2;
                    }
                }
                j += 1;
            }
            i += 1;
            continue;
        }
        if nops >= 4 {
            puts(out, "tr: extra operand '");
            putb(out, a);
            puts(out, "'\n");
            out.write(TR_USAGE);
            return 1;
        }
        operands[nops] = a;
        nops += 1;
        i += 1;
    }

    if nops == 0 {
        puts(out, "tr: missing operand\n");
        out.write(TR_USAGE);
        return 1;
    }
    if nops > 2 {
        puts(out, "tr: extra operand '");
        putb(out, operands[2]);
        puts(out, "'\n");
        out.write(TR_USAGE);
        return 1;
    }
    if delete && !squeeze && nops != 1 {
        puts(out, "tr: extra operand '");
        putb(out, operands[1]);
        puts(out, "'\n");
        out.write(TR_USAGE);
        return 1;
    }
    if delete && squeeze && nops != 2 {
        puts(out, "tr: missing operand\n");
        out.write(TR_USAGE);
        return 1;
    }
    if !delete && !squeeze && nops < 2 {
        puts(out, "tr: missing operand\n");
        out.write(TR_USAGE);
        return 1;
    }
    if delete && truncate {
        puts(out, "tr: cannot combine --truncate-set1 with --delete\n");
        return 1;
    }

    // Parse SET1.  `[c*]` is rejected inside SET1 before parsing, so the first
    // pass does not need a repeat target.
    let mut set1 = Set::new();
    let mut errs = ErrBuf { out, failed: false };
    let rc = parse_set(operands[0], &mut set1, false, 0, &mut errs);
    if rc != 0 {
        return rc;
    }

    let mut squeeze_set = Set::new();
    let mut map = [0u8; 256];
    let mut del = [false; 256];
    let mut sq = [false; 256];
    let mut k = 0usize;
    while k < 256 {
        map[k] = k as u8;
        k += 1;
    }

    if delete && !squeeze {
        set1.mark(&mut del);
        if complement {
            let mut b = 0usize;
            while b < 256 {
                del[b] = !del[b];
                b += 1;
            }
        }
    } else if delete && squeeze {
        // SET1 is deleted, SET2 is squeezed.  Complement applies to SET1.
        set1.mark(&mut del);
        if complement {
            let mut b = 0usize;
            while b < 256 {
                del[b] = !del[b];
                b += 1;
            }
        }
        let rc = parse_set(operands[1], &mut squeeze_set, true, 0, &mut errs);
        if rc != 0 {
            return rc;
        }
        squeeze_set.mark(&mut sq);
    } else if nops == 1 {
        // `tr -s SET1` (or `-cs SET1`): squeeze runs of SET1 bytes.
        set1.mark(&mut sq);
        if complement {
            let mut b = 0usize;
            while b < 256 {
                sq[b] = !sq[b];
                b += 1;
            }
        }
    } else {
        // Translation with two SETs.  Build the complemented SET1 sequence in
        // ascending byte order so mapping to SET2 matches GNU byte semantics.
        let mut seq1 = Set::new();
        if complement {
            let mut present = [false; 256];
            set1.mark(&mut present);
            let mut b = 0usize;
            while b < 256 {
                if !present[b] && !seq1.push(b as u8) {
                    puts(out, "tr: too many characters in set\n");
                    return 1;
                }
                b += 1;
            }
        } else {
            seq1 = set1;
        }
        let mut seq2 = Set::new();
        let rc = parse_set(operands[1], &mut seq2, true, seq1.len, &mut errs);
        if rc != 0 {
            return rc;
        }
        if seq2.len == 0 {
            puts(out, "tr: when not truncating set1, string2 must be non-empty\n");
            return 1;
        }
        let n = if truncate { seq1.len.min(seq2.len) } else { seq1.len };
        let mut p = 0usize;
        while p < n {
            let to = if p < seq2.len { seq2.data[p] } else { seq2.data[seq2.len - 1] };
            map[seq1.data[p] as usize] = to;
            p += 1;
        }
        if squeeze {
            seq2.mark(&mut sq);
        }
    }
    let _ = &mut errs;
    let _ = &mut squeeze_set;

    let mut inbuf = [0u8; 4096];
    let mut outbuf = [0u8; 4096];
    let mut outlen = 0usize;
    let mut prev: Option<u8> = None;
    loop {
        let n = stdin.read(&mut inbuf);
        if n == 0 {
            break;
        }
        let mut p = 0usize;
        while p < n {
            let ch = inbuf[p];
            p += 1;
            if del[ch as usize] {
                continue;
            }
            let o = map[ch as usize];
            if squeeze && sq[o as usize] && prev == Some(o) {
                continue;
            }
            prev = Some(o);
            outbuf[outlen] = o;
            outlen += 1;
            if outlen == outbuf.len() {
                emit_bytes(out, &mut outbuf, &mut outlen);
            }
        }
    }
    emit_bytes(out, &mut outbuf, &mut outlen);
    0
}

/// Small adapter kept for symmetry with the parser's error sink parameter.
struct ErrBuf<'a> {
    out: &'a mut dyn Sink,
    failed: bool,
}

impl<'a> Sink for ErrBuf<'a> {
    fn write(&mut self, data: &[u8]) {
        self.failed = true;
        self.out.write(data);
    }
}
