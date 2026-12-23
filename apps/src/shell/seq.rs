//! `seq`: print a sequence of numbers.
//!
//! nsh had no `seq` builtin, so common loops and generators failed with
//! "seq: command not found". Numbers are parsed as exact fixed-point decimals
//! into a scaled `i128` (up to 18 fractional digits), so ordinary decimal
//! sequences such as `seq 0.1 0.1 0.3` do not accumulate binary floating-point
//! error. The builtin supports GNU's FIRST/INCREMENT/LAST operand forms,
//! `-s/--separator` and `-w/--equal-width`.

use super::{Cmd, Sink, Stdin};

const SEQ_TRY: &[u8] = b"Try 'seq --help' for more information.\n";
const SEQ_HELP_USAGE: &[u8] = b"Usage: seq [OPTION]... LAST
  or:  seq [OPTION]... FIRST LAST
  or:  seq [OPTION]... FIRST INCREMENT LAST
Print numbers from FIRST to LAST, in steps of INCREMENT.

Mandatory arguments to long options are mandatory for short options too.
  -f, --format=FORMAT      use printf style floating-point FORMAT
  -s, --separator=STRING   use STRING to separate numbers (default: \\n)
  -w, --equal-width        equalize width by padding with leading zeroes
      --help     display this help and exit
      --version  output version information and exit

If FIRST or INCREMENT is omitted, it defaults to 1.  That is, an
omitted INCREMENT defaults to 1 even when LAST is smaller than FIRST.
The sequence of numbers ends when the sum of the current number and
INCREMENT would become greater than LAST.
FIRST, INCREMENT, and LAST are interpreted as floating point values.
INCREMENT is usually positive if FIRST is smaller than LAST, and
INCREMENT is usually negative if FIRST is greater than LAST.
INCREMENT must not be 0; none of FIRST, INCREMENT and LAST may be NaN.
FORMAT must be suitable for printing one argument of type 'double';
it defaults to %.PRECf if FIRST, INCREMENT, and LAST are all fixed point
decimal numbers with maximum precision PREC, and to %g otherwise.
";
const MAX_SCALE: u32 = 18;
const FMT_MAX: usize = 80;

#[derive(Clone, Copy)]
struct Dec {
    val: i128,
    scale: u32,
    /* GNU scan_arg's print width: input length ignoring leading blanks and
       '+', with '.' and exponent adjustments (keeps leading zeroes). */
    width: usize,
}

fn puts(out: &mut dyn Sink, s: &str) {
    out.write(s.as_bytes());
}

fn pow10(n: u32) -> Option<i128> {
    let mut v: i128 = 1;
    let mut k = 0;
    while k < n {
        v = v.checked_mul(10)?;
        k += 1;
    }
    Some(v)
}

fn is_digit(b: u8) -> bool {
    b >= b'0' && b <= b'9'
}

/// Print width that GNU seq's scan_arg computes for a decimal/exponent
/// operand.  Spaces and '+' are ignored; leading zeroes are significant and
/// a '.' or exponent adjusts the width to match the fixed-point form.
fn dec_width(s: &[u8]) -> usize {
    let mut st = 0usize;
    while st < s.len() && (s[st] == b' ' || s[st] == b'\t' || s[st] == b'\n'
        || s[st] == b'\r' || s[st] == 0x0b || s[st] == 0x0c || s[st] == b'+')
    {
        st += 1;
    }
    let arg = &s[st..];
    let mut dot: Option<usize> = None;
    let mut epos: Option<usize> = None;
    let mut k = 0usize;
    while k < arg.len() {
        if dot.is_none() && arg[k] == b'.' {
            dot = Some(k);
        }
        if arg[k] == b'e' || arg[k] == b'E' {
            epos = Some(k);
            break;
        }
        k += 1;
    }
    let mut width = arg.len() as i64;
    let mut fraction_len = 0i64;
    if let Some(d) = dot {
        let mut q = d + 1;
        while q < arg.len() && is_digit(arg[q]) {
            q += 1;
        }
        fraction_len = (q - (d + 1)) as i64;
        if fraction_len == 0 {
            width -= 1;
        } else if d == 0 || !is_digit(arg[d - 1]) {
            width += 1;
        }
    }
    if let Some(e) = epos {
        let mut exp: i64 = 0;
        let mut q = e + 1;
        let mut neg = false;
        if q < arg.len() && (arg[q] == b'+' || arg[q] == b'-') {
            neg = arg[q] == b'-';
            q += 1;
        }
        while q < arg.len() && is_digit(arg[q]) {
            exp = exp * 10 + (arg[q] - b'0') as i64;
            q += 1;
        }
        if neg {
            exp = -exp;
        }
        width -= (arg.len() - e) as i64;
        if exp < 0 {
            if let Some(d) = dot {
                if e == d + 1 {
                    width += 1;
                }
            } else {
                width += 1;
            }
            width += -exp;
        } else {
            let prec = fraction_len - fraction_len.min(exp);
            if dot.is_some() && prec == 0 && fraction_len > 0 {
                width -= 1;
            }
            let used = fraction_len.min(exp);
            width += exp - used;
        }
    }
    if width < 0 { 0 } else { width as usize }
}

/// Parse a decimal number (`+`/`-`, digits, optional fraction, optional
/// decimal exponent) into an exact scaled integer. Trailing fractional zeros
/// are preserved in `scale`, because GNU seq uses the precision of FIRST and
/// INCREMENT for the printed values (`seq 1.0 3` prints `1.0`, `2.0`, `3.0`).
fn parse_dec(s: &[u8]) -> Option<Dec> {
    if s.is_empty() {
        return None;
    }
    let mut i = 0usize;
    let mut neg = false;
    if s[i] == b'+' || s[i] == b'-' {
        neg = s[i] == b'-';
        i += 1;
        if i == s.len() {
            return None;
        }
    }
    let mut digits: i128 = 0;
    let mut any = false;
    while i < s.len() && is_digit(s[i]) {
        any = true;
        digits = digits.checked_mul(10)?.checked_add((s[i] - b'0') as i128)?;
        i += 1;
    }
    let mut frac: u32 = 0;
    if i < s.len() && s[i] == b'.' {
        i += 1;
        while i < s.len() && is_digit(s[i]) {
            any = true;
            digits = digits.checked_mul(10)?.checked_add((s[i] - b'0') as i128)?;
            frac = frac.checked_add(1)?;
            if frac > MAX_SCALE {
                return None;
            }
            i += 1;
        }
    }
    if !any {
        return None;
    }
    let mut exp: i32 = 0;
    if i < s.len() && (s[i] == b'e' || s[i] == b'E') {
        i += 1;
        let mut eneg = false;
        if i < s.len() && (s[i] == b'+' || s[i] == b'-') {
            eneg = s[i] == b'-';
            i += 1;
        }
        if i == s.len() || !is_digit(s[i]) {
            return None;
        }
        while i < s.len() && is_digit(s[i]) {
            exp = exp.checked_mul(10)?.checked_add((s[i] - b'0') as i32)?;
            if exp > 1000 {
                return None;
            }
            i += 1;
        }
        if eneg {
            exp = -exp;
        }
    }
    if i != s.len() {
        return None;
    }
    let mut scale: i32 = frac as i32 - exp;
    let val = if scale < 0 {
        let mul = (-scale) as u32;
        scale = 0;
        digits.checked_mul(pow10(mul)?)?
    } else {
        digits
    };
    if scale as u32 > MAX_SCALE {
        return None;
    }
    Some(Dec {
        val: if neg { val.checked_neg()? } else { val },
        scale: scale as u32,
        width: dec_width(s),
    })
}

fn scale_to(d: Dec, target: u32) -> Option<i128> {
    if target < d.scale {
        return None;
    }
    d.val.checked_mul(pow10(target - d.scale)?)
}

/// Format `val / 10^scale` in plain fixed-point notation.
fn format_fixed(val: i128, scale: u32, buf: &mut [u8; FMT_MAX]) -> usize {
    let mut neg = false;
    let mut mag = val;
    if mag < 0 {
        neg = true;
        mag = -mag;
    }
    let div = pow10(scale).unwrap_or(1);
    let int_part = mag / div;
    let frac_part = mag % div;
    let mut rev = [0u8; 40];
    let mut rn = 0usize;
    let mut v = int_part;
    if v == 0 {
        rev[0] = b'0';
        rn = 1;
    } else {
        while v > 0 {
            rev[rn] = b'0' + (v % 10) as u8;
            v /= 10;
            rn += 1;
        }
    }
    let mut n = 0usize;
    if neg {
        buf[n] = b'-';
        n += 1;
    }
    while rn > 0 {
        rn -= 1;
        buf[n] = rev[rn];
        n += 1;
    }
    if scale > 0 {
        buf[n] = b'.';
        n += 1;
        let mut fdiv = div / 10;
        let mut f = frac_part;
        let mut k = 0u32;
        while k < scale {
            let d = if fdiv > 0 { (f / fdiv) as u8 } else { 0 };
            if fdiv > 0 {
                f %= fdiv;
                fdiv /= 10;
            }
            buf[n] = b'0' + d;
            n += 1;
            k += 1;
        }
    }
    n
}

fn write_padded(out: &mut dyn Sink, val: i128, scale: u32, width: usize) {
    let mut buf = [0u8; FMT_MAX];
    let n = format_fixed(val, scale, &mut buf);
    if n >= width || width > FMT_MAX {
        out.write(&buf[..n]);
        return;
    }
    let mut pad = width - n;
    if val < 0 {
        out.write(&[b'-']);
        /* Skip the '-' in the formatted buffer while inserting zeros. */
        while pad > 0 {
            out.write(&[b'0']);
            pad -= 1;
        }
        out.write(&buf[1..n]);
    } else {
        while pad > 0 {
            out.write(&[b'0']);
            pad -= 1;
        }
        out.write(&buf[..n]);
    }
}

fn numeric_operand_start(a: &[u8]) -> bool {
    if a.len() < 2 || a[0] != b'-' {
        return false;
    }
    if is_digit(a[1]) {
        return true;
    }
    a[1] == b'.' && a.len() >= 3 && is_digit(a[2])
}

/// Parsed `seq -f FORMAT` specification.  GNU seq accepts exactly one
/// floating conversion (after optional flags, width, precision and `L`
/// length modifier) plus literal text and `%%` escapes; backslashes are
/// ordinary bytes because seq does not interpret C escapes in the format.
#[derive(Clone, Copy)]
struct SeqFmt {
    start: usize,
    end: usize,
    conv: u8,
    plus: bool,
    space: bool,
    alt: bool,
    width: usize,
    left: bool,
    zero: bool,
    prec: Option<usize>,
}

fn seq_fmt_err_head(out: &mut dyn Sink, fmt: &[u8], tail: &[u8]) {
    puts(out, "seq: format '");
    out.write(fmt);
    puts(out, "' ");
    out.write(tail);
}

fn parse_seq_fmt(fmt: &[u8], out: &mut dyn Sink) -> Option<SeqFmt> {
    let mut k = 0usize;
    let mut got: Option<SeqFmt> = None;
    while k < fmt.len() {
        if fmt[k] != b'%' {
            k += 1;
            continue;
        }
        if k + 1 >= fmt.len() {
            seq_fmt_err_head(out, fmt, b"ends in %\n");
            return None;
        }
        if fmt[k + 1] == b'%' {
            k += 2;
            continue;
        }
        if got.is_some() {
            seq_fmt_err_head(out, fmt, b"has too many % directives\n");
            return None;
        }
        let start = k;
        k += 1;
        let mut plus = false;
        let mut space = false;
        let mut alt = false;
        let mut left = false;
        let mut zero = false;
        while k < fmt.len() {
            match fmt[k] {
                b'-' => left = true,
                b'+' => plus = true,
                b' ' => space = true,
                b'#' => alt = true,
                b'0' => zero = true,
                _ => break,
            }
            k += 1;
        }
        let mut width = 0usize;
        while k < fmt.len() && is_digit(fmt[k]) {
            width = width
                .saturating_mul(10)
                .saturating_add((fmt[k] - b'0') as usize)
                .min(1_000_000);
            k += 1;
        }
        let mut prec: Option<usize> = None;
        if k < fmt.len() && fmt[k] == b'.' {
            k += 1;
            let mut p = 0usize;
            while k < fmt.len() && is_digit(fmt[k]) {
                p = p
                    .saturating_mul(10)
                    .saturating_add((fmt[k] - b'0') as usize)
                    .min(1_000_000);
                k += 1;
            }
            prec = Some(p);
        }
        while k < fmt.len() && fmt[k] == b'L' {
            k += 1;
        }
        if k >= fmt.len() {
            seq_fmt_err_head(out, fmt, b"ends in %\n");
            return None;
        }
        let conv = fmt[k];
        if !matches!(conv, b'a' | b'A' | b'e' | b'E' | b'f' | b'F' | b'g' | b'G') {
            out.write(b"seq: format '");
            out.write(fmt);
            out.write(b"' has unknown %");
            out.write(&[conv]);
            out.write(b" directive\n");
            return None;
        }
        k += 1;
        got = Some(SeqFmt {
            start,
            end: k,
            conv,
            plus,
            space,
            alt,
            width,
            left,
            zero,
            prec,
        });
    }
    if got.is_none() {
        seq_fmt_err_head(out, fmt, b"has no % directive\n");
        return None;
    }
    got
}

fn emit_seq_literals(out: &mut dyn Sink, part: &[u8]) {
    let mut k = 0usize;
    while k < part.len() {
        if part[k] == b'%' && k + 1 < part.len() && part[k + 1] == b'%' {
            out.write(b"%");
            k += 2;
        } else {
            out.write(&part[k..k + 1]);
            k += 1;
        }
    }
}

/// Small fixed capture used to compare the formatted rounding of the
/// next (out-of-range) term with LAST, mirroring GNU seq's extra-number
/// check for formats like `%.0f`.  Oversized fields fall back to direct
/// streaming formatting.
struct SeqCap {
    buf: [u8; 512],
    len: usize,
    over: bool,
}

impl SeqCap {
    fn new() -> SeqCap {
        SeqCap { buf: [0u8; 512], len: 0, over: false }
    }
}

impl Sink for SeqCap {
    fn write(&mut self, data: &[u8]) {
        if self.len + data.len() > self.buf.len() {
            self.over = true;
            return;
        }
        self.buf[self.len..self.len + data.len()].copy_from_slice(data);
        self.len += data.len();
    }
}

#[allow(clippy::too_many_arguments)]
fn seq_render(
    out: &mut dyn Sink,
    shown: i128,
    scale: u32,
    equal_width: bool,
    width: usize,
    sf: Option<SeqFmt>,
) {
    if let Some(sf) = sf {
        let mut vb = [0u8; FMT_MAX];
        let vn = format_fixed(shown, scale, &mut vb);
        super::cmds::seq_emit_float(
            out, sf.conv, sf.plus, sf.space, sf.alt, sf.width, sf.left,
            sf.zero, sf.prec, &vb[..vn],
        );
    } else if equal_width {
        write_padded(out, shown, scale, width);
    } else {
        let mut b = [0u8; FMT_MAX];
        let n = format_fixed(shown, scale, &mut b);
        out.write(&b[..n]);
    }
}

fn seq_emit_captured(
    out: &mut dyn Sink,
    fmt: Option<&[u8]>,
    sf: Option<SeqFmt>,
    cap: &SeqCap,
) {
    if let (Some(fmt), Some(sf)) = (fmt, sf) {
        emit_seq_literals(out, &fmt[..sf.start]);
        out.write(&cap.buf[..cap.len]);
        emit_seq_literals(out, &fmt[sf.end..]);
    } else {
        out.write(&cap.buf[..cap.len]);
    }
}

fn dec_trim_eq(bytes: &[u8], last: Dec) -> bool {
    let mut a = 0usize;
    let mut b = bytes.len();
    while a < b && (bytes[a] == b' ' || bytes[a] == b'\t') {
        a += 1;
    }
    while b > a && (bytes[b - 1] == b' ' || bytes[b - 1] == b'\t') {
        b -= 1;
    }
    let d = match parse_dec(&bytes[a..b]) {
        Some(v) => v,
        None => return false,
    };
    let sc = d.scale.max(last.scale);
    match (scale_to(d, sc), scale_to(last, sc)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

pub(super) fn cmd_seq(
    _shell: &mut super::Shell,
    cmd: &Cmd,
    _stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> i32 {
    let mut sep: &[u8] = b"\n";
    let mut equal_width = false;
    let mut format_opt: Option<&[u8]> = None;
    let mut operands: [&[u8]; 3] = [b""; 3];
    let mut nops = 0usize;
    let mut i = 1usize;
    let mut only_operands = false;
    while i < cmd.argc {
        let a = cmd.argv[i];
        if only_operands {
            if nops >= 3 {
                puts(out, "seq: extra operand '");
                out.write(a);
                puts(out, "'\n");
                out.write(SEQ_TRY);
                return 1;
            }
            operands[nops] = a;
            nops += 1;
            i += 1;
            continue;
        }
        if a == b"--" {
            only_operands = true;
            i += 1;
            continue;
        }
        if a.len() > 2 && a[0] == b'-' && a[1] == b'-' {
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
            let opts: [&[u8]; 5] = [b"equal-width", b"separator", b"format", b"help", b"version"];
            let mut found: Option<usize> = None;
            let mut amb = false;
            let mut q = 0usize;
            while q < opts.len() {
                if !name.is_empty() && name.len() <= opts[q].len() && &opts[q][..name.len()] == name {
                    if found.is_some() {
                        amb = true;
                    } else {
                        found = Some(q);
                    }
                }
                q += 1;
            }
            if amb || found.is_none() {
                puts(out, "seq: unrecognized option '");
                out.write(a);
                puts(out, "'\n");
                out.write(SEQ_TRY);
                return 1;
            }
            let which = found.unwrap();
            if which == 0 {
                if eq.is_some() {
                    puts(out, "seq: option '--equal-width' doesn't allow an argument\n");
                    out.write(SEQ_TRY);
                    return 1;
                }
                equal_width = true;
            } else if which == 1 || which == 2 {
                let val: &[u8];
                if let Some(v) = eq {
                    val = v;
                } else if i + 1 < cmd.argc {
                    i += 1;
                    val = cmd.argv[i];
                } else {
                    puts(out, "seq: option '--");
                    out.write(opts[which]);
                    puts(out, "' requires an argument\n");
                    out.write(SEQ_TRY);
                    return 1;
                }
                if which == 1 {
                    sep = val;
                } else {
                    format_opt = Some(val);
                }
            } else {
                if eq.is_some() {
                    puts(out, "seq: option '--");
                    out.write(opts[which]);
                    puts(out, "' doesn't allow an argument\n");
                    out.write(SEQ_TRY);
                    return 1;
                }
                if which == 3 {
                    out.write(SEQ_HELP_USAGE);
                } else {
                    puts(out, "seq (Novus OS nsh) 1.0\n");
                }
                return 0;
            }
            i += 1;
            continue;
        }
        if numeric_operand_start(a) {
            only_operands = true;
            continue;
        }
        if a.len() >= 2 && a[0] == b'-' {
            let mut j = 1usize;
            while j < a.len() {
                let ch = a[j];
                match ch {
                    b'w' => {
                        equal_width = true;
                        j += 1;
                    }
                    b's' => {
                        if j + 1 < a.len() {
                            sep = &a[j + 1..];
                        } else if i + 1 < cmd.argc {
                            i += 1;
                            sep = cmd.argv[i];
                        } else {
                            puts(out, "seq: option requires an argument -- 's'\n");
                            out.write(SEQ_TRY);
                            return 1;
                        }
                        j = a.len();
                    }
                    b'f' => {
                        if j + 1 < a.len() {
                            format_opt = Some(&a[j + 1..]);
                        } else if i + 1 < cmd.argc {
                            i += 1;
                            format_opt = Some(cmd.argv[i]);
                        } else {
                            puts(out, "seq: option requires an argument -- 'f'\n");
                            out.write(SEQ_TRY);
                            return 1;
                        }
                        j = a.len();
                    }
                    _ => {
                        puts(out, "seq: invalid option -- '");
                        out.write(&[ch]);
                        puts(out, "'\n");
                        out.write(SEQ_TRY);
                        return 1;
                    }
                }
            }
            i += 1;
            continue;
        }
        /* Bare word operand: stop option processing so a later `-2` is an
         * operand rather than an option cluster. */
        only_operands = true;
    }

    let (first_s, inc_s, last_s): (&[u8], &[u8], &[u8]) = match nops {
        1 => (b"1", b"1", operands[0]),
        2 => (operands[0], b"1", operands[1]),
        3 => (operands[0], operands[1], operands[2]),
        _ => {
            puts(out, "seq: missing operand\n");
            out.write(SEQ_TRY);
            return 1;
        }
    };
    let seq_fmt = match format_opt {
        Some(fmt) => {
            if equal_width {
                puts(out, "seq: format string may not be specified when printing equal width strings\n");
                puts(out, "Try 'seq --help' for more information.\n");
                return 1;
            }
            match parse_seq_fmt(fmt, out) {
                Some(v) => Some(v),
                None => return 1,
            }
        }
        None => None,
    };
    let first = match parse_dec(first_s) {
        Some(v) => v,
        None => {
            puts(out, "seq: invalid floating point argument: '");
            out.write(first_s);
            puts(out, "'\n");
            out.write(SEQ_TRY);
            return 1;
        }
    };
    let step = match parse_dec(inc_s) {
        Some(v) => v,
        None => {
            puts(out, "seq: invalid floating point argument: '");
            out.write(inc_s);
            puts(out, "'\n");
            out.write(SEQ_TRY);
            return 1;
        }
    };
    if step.val == 0 {
        puts(out, "seq: invalid Zero increment value: '");
        out.write(inc_s);
        puts(out, "'\n");
        out.write(SEQ_TRY);
        return 1;
    }
    let last = match parse_dec(last_s) {
        Some(v) => v,
        None => {
            puts(out, "seq: invalid floating point argument: '");
            out.write(last_s);
            puts(out, "'\n");
            out.write(SEQ_TRY);
            return 1;
        }
    };

    let scale = first.scale.max(step.scale);
    let work = scale.max(last.scale);
    let (mut cur, _f, s, l) = match (
        scale_to(first, work),
        scale_to(first, work),
        scale_to(step, work),
        scale_to(last, work),
    ) {
        (_, Some(f), Some(s), Some(l)) => (f, f, s, l),
        _ => {
            puts(out, "seq: number out of range\n");
            return 1;
        }
    };
    let unit = pow10(work - scale).unwrap_or(1);
    let mut width = 0usize;
    if equal_width {
        /* GNU get_default_format: expand FIRST/LAST widths to the printed
           precision, accounting for a missing/extra decimal point. */
        let prec = scale as i64;
        let mut fw = first.width as i64 + (prec - first.scale as i64);
        let mut lw = last.width as i64 + (prec - last.scale as i64);
        if last.scale != 0 && prec == 0 {
            lw -= 1;
        }
        if last.scale == 0 && prec != 0 {
            lw += 1;
        }
        if first.scale == 0 && prec != 0 {
            fw += 1;
        }
        let w = if fw > lw { fw } else { lw };
        if w > 0 && w <= FMT_MAX as i64 {
            width = w as usize;
        } else if w > FMT_MAX as i64 {
            width = FMT_MAX;
        }
    }
    let mut first_out = true;
    loop {
        if (s > 0 && cur > l) || (s < 0 && cur < l) {
            break;
        }
        if !first_out {
            out.write(sep);
        }
        first_out = false;
        let shown = cur / unit;
        let mut cap_cur = SeqCap::new();
        seq_render(&mut cap_cur, shown, scale, equal_width, width, seq_fmt);
        if cap_cur.over {
            seq_render(out, shown, scale, equal_width, width, seq_fmt);
        } else {
            seq_emit_captured(out, format_opt, seq_fmt, &cap_cur);
        }
        let next = match cur.checked_add(s) {
            Some(v) => v,
            None => {
                puts(out, "\nseq: number out of range\n");
                return 1;
            }
        };
        let next_out = (s > 0 && next > l) || (s < 0 && next < l);
        if !next_out {
            cur = next;
            continue;
        }
        /* GNU seq prints one extra rounded term when the first term past
         * LAST formats to a value equal to LAST but differs from the last
         * printed term (e.g. `seq -f %.0f 0.25 3` ends with 3). */
        let is_hex = matches!(seq_fmt, Some(sf) if matches!(sf.conv, b'a' | b'A'));
        if !is_hex {
            let mut cap_next = SeqCap::new();
            seq_render(&mut cap_next, next / unit, scale, equal_width, width, seq_fmt);
            if !cap_cur.over
                && !cap_next.over
                && cap_next.buf[..cap_next.len] != cap_cur.buf[..cap_cur.len]
                && dec_trim_eq(&cap_next.buf[..cap_next.len], last)
            {
                out.write(sep);
                seq_emit_captured(out, format_opt, seq_fmt, &cap_next);
            }
        }
        break;
    }
    if !first_out {
        out.write(b"\n");
    }
    0
}
