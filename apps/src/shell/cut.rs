//! `cut`: select byte/character positions or delimiter-separated fields.
//!
//! nsh had no `cut` builtin at all, so the usual
//! `cmd | cut -d: -f2` / `cut -c1-10 file` filters failed with
//! "cut: command not found". The implementation streams descriptors line by
//! line (a line is scanned once to find its length and whether it contains
//! the field delimiter, then replayed from the same offset), so input lines
//! are not limited to a fixed buffer. In-memory pipeline input is sliced
//! directly. `-c` and `-b` both select byte positions, matching GNU cut.

use super::{to_str, Cmd, Sink, Stdin, Shell, PATH_MAX};
use crate::fs;

const CUT_TRY: &[u8] = b"Try 'cut --help' for more information.\n";
const CUT_HELP: &[u8] = b"Usage: cut OPTION... [FILE]...\nPrint selected parts of lines from each FILE to standard output.\n\nWith no FILE, or when FILE is -, read standard input.\n\n  -b, --bytes=LIST          select only these bytes\n  -c, --characters=LIST     select only these characters\n  -d, --delimiter=DELIM     use DELIM instead of TAB for field delimiter\n  -f, --fields=LIST         select only these fields\n  -s, --only-delimited      do not print lines not containing delimiters\n      --complement          complement the set of selected bytes, characters or fields\n      --output-delimiter=STRING  use STRING as the output delimiter\n  -z, --zero-terminated     line delimiter is NUL, not newline\n      --help                display this help and exit\n      --version             output version information and exit\n";

/* GNU long option table order (used for ambiguous-prefix diagnostics). */
const CUT_LONG: &[(&[u8], u8)] = &[
    (b"bytes", b'b'),
    (b"characters", b'c'),
    (b"fields", b'f'),
    (b"delimiter", b'd'),
    (b"only-delimited", b's'),
    (b"output-delimiter", b'o'),
    (b"complement", b'm'),
    (b"zero-terminated", b'z'),
    (b"help", b'h'),
    (b"version", b'v'),
];

fn cut_long_resolve(name: &[u8]) -> Result<&'static [u8], i32> {
    let mut found: Option<&'static [u8]> = None;
    let mut count = 0usize;
    for &(n, _) in CUT_LONG {
        if n.starts_with(name) && !name.is_empty() {
            count += 1;
            if found.is_none() {
                found = Some(n);
            }
        }
    }
    if count == 1 {
        return Ok(found.unwrap());
    }
    Err(count as i32)
}
const MAX_RANGES: usize = 32;
const MAX_POS: u64 = 1 << 62;

#[derive(Clone, Copy)]
struct CutRange {
    start: u64,
    end: u64,
}

struct CutOpts<'a> {
    /// 0 = none, b'b'/b'c' = byte positions, b'f' = fields.
    mode: u8,
    ranges: [CutRange; MAX_RANGES],
    nr: usize,
    delim: u8,
    delim_set: bool,
    suppress: bool,
    complement: bool,
    out_delim: Option<&'a [u8]>,
    term: u8,
}

impl<'a> CutOpts<'a> {
    /// Return the sorted range index that selected position `n`, or `None`.
    /// With --complement the result is inverted; every contiguous run of
    /// unselected positions reports slot 0, and separators are inserted only
    /// when a gap actually broke the run.
    fn slot(&self, n: u64) -> Option<usize> {
        let mut hit = None;
        for (idx, r) in self.ranges[..self.nr].iter().enumerate() {
            if n >= r.start && n <= r.end {
                hit = Some(idx);
                break;
            }
        }
        if self.complement {
            if hit.is_none() { Some(0) } else { None }
        } else {
            hit
        }
    }

    fn selected(&self, n: u64) -> bool {
        self.slot(n).is_some()
    }
}

fn puts(out: &mut dyn Sink, s: &str) {
    out.write(s.as_bytes());
}

fn putb(out: &mut dyn Sink, b: &[u8]) {
    out.write(b);
}

enum ListErr<'a> {
    PosOne,
    EmptyEndpoint(&'a [u8]),
    Decreasing,
    TooMany,
    BadRange,
    BadValue(&'a [u8]),
}

/// Parse a comma-separated 1-based position list (`1`, `2-4`, `5-`, `-3`),
/// sort and merge overlapping/adjacent ranges so output follows input order
/// and never duplicates a selected byte or field.
fn parse_list<'a>(arg: &'a [u8], o: &mut CutOpts<'_>) -> Result<(), ListErr<'a>> {
    let mut n = 0usize;
    let mut i = 0usize;
    if arg.is_empty() {
        return Err(ListErr::PosOne);
    }
    loop {
        let start_i = i;
        while i < arg.len() && arg[i] != b',' {
            i += 1;
        }
        let item = &arg[start_i..i];
        if n >= MAX_RANGES {
            return Err(ListErr::TooMany);
        }
        if item.is_empty() {
            return Err(ListErr::PosOne);
        }
        let mut dash = None;
        for (k, &b) in item.iter().enumerate() {
            if b == b'-' {
                if dash.is_some() {
                    return Err(ListErr::BadRange);
                }
                dash = Some(k);
            }
        }
        let (start, end) = match dash {
            None => {
                let v = parse_num(item)?;
                (v, v)
            }
            Some(d) => {
                let left = &item[..d];
                let right = &item[d + 1..];
                if left.is_empty() && right.is_empty() {
                    return Err(ListErr::EmptyEndpoint(item));
                }
                let start = if left.is_empty() { 1 } else { parse_num(left)? };
                let end = if right.is_empty() { MAX_POS } else { parse_num(right)? };
                if start > end {
                    return Err(ListErr::Decreasing);
                }
                (start, end)
            }
        };
        o.ranges[n] = CutRange { start, end };
        n += 1;
        if i >= arg.len() {
            break;
        }
        i += 1;
        if i == arg.len() {
            return Err(ListErr::PosOne);
        }
    }
    /* Insertion sort by start, then coalesce overlapping/adjacent spans. */
    for a in 1..n {
        let cur = o.ranges[a];
        let mut b = a;
        while b > 0 && o.ranges[b - 1].start > cur.start {
            o.ranges[b] = o.ranges[b - 1];
            b -= 1;
        }
        o.ranges[b] = cur;
    }
    let mut outn = 0usize;
    for k in 0..n {
        let r = o.ranges[k];
        if outn > 0 {
            let last = &mut o.ranges[outn - 1];
            if r.start <= last.end {
                if r.end > last.end {
                    last.end = r.end;
                }
                continue;
            }
        }
        o.ranges[outn] = r;
        outn += 1;
    }
    o.nr = outn;
    Ok(())
}

fn parse_num<'a>(s: &'a [u8]) -> Result<u64, ListErr<'a>> {
    if s.is_empty() {
        return Err(ListErr::BadValue(s));
    }
    let mut v: u64 = 0;
    for &b in s.iter() {
        if !b.is_ascii_digit() {
            return Err(ListErr::BadValue(s));
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as u64);
        if v > MAX_POS {
            return Err(ListErr::BadValue(s));
        }
    }
    if v == 0 {
        return Err(ListErr::PosOne);
    }
    Ok(v)
}

fn report_range_error(out: &mut dyn Sink, o: &CutOpts<'_>, e: ListErr<'_>) -> i32 {
    puts(out, "cut: ");
    match e {
        ListErr::PosOne => {
            if o.mode == b'f' {
                puts(out, "fields are numbered from 1\n");
            } else {
                puts(out, "byte/character positions are numbered from 1\n");
            }
        }
        ListErr::EmptyEndpoint(tok) => {
            puts(out, "invalid range with no endpoint: ");
            putb(out, tok);
            puts(out, "\n");
        }
        ListErr::Decreasing => puts(out, "invalid decreasing range\n"),
        ListErr::TooMany => puts(out, "too many ranges\n"),
        ListErr::BadRange => {
            if o.mode == b'f' {
                puts(out, "invalid field range\n");
            } else {
                puts(out, "invalid byte or character range\n");
            }
        }
        ListErr::BadValue(tok) => {
            if o.mode == b'f' {
                puts(out, "invalid field value '");
            } else {
                puts(out, "invalid byte/character position '");
            }
            putb(out, tok);
            puts(out, "'\n");
        }
    }
    out.write(CUT_TRY);
    1
}

struct CutLine<'o, 'a> {
    o: &'o CutOpts<'a>,
    has_nl: bool,
    delim_seen: bool,
    pos: u64,
    field: u64,
    emitted_any: bool,
    at_field_start: bool,
    prev_sel: bool,
    prev_slot: Option<usize>,
}

impl<'o, 'a> CutLine<'o, 'a> {
    fn new(o: &'o CutOpts<'a>, has_nl: bool, delim_seen: bool) -> CutLine<'o, 'a> {
        CutLine {
            o,
            has_nl,
            delim_seen,
            pos: 1,
            field: 1,
            emitted_any: false,
            at_field_start: true,
            prev_sel: false,
            prev_slot: None,
        }
    }

    fn write_field_sep(&self, out: &mut dyn Sink) {
        if let Some(sep) = self.o.out_delim {
            out.write(sep);
        } else {
            out.write(&[self.o.delim]);
        }
    }

    fn feed(&mut self, data: &[u8], out: &mut dyn Sink) {
        match self.o.mode {
            b'b' | b'c' => {
                for &b in data.iter() {
                    let slot = self.o.slot(self.pos);
                    if slot.is_some() {
                        if let Some(sep) = self.o.out_delim {
                            if self.emitted_any && (!self.prev_sel || self.prev_slot != slot) {
                                out.write(sep);
                            }
                        }
                        out.write(&[b]);
                        self.emitted_any = true;
                    }
                    self.prev_sel = slot.is_some();
                    self.prev_slot = slot;
                    self.pos += 1;
                }
            }
            b'f' => {
                if !self.delim_seen {
                    if !self.o.suppress {
                        out.write(data);
                    }
                    return;
                }
                for &b in data.iter() {
                    if self.at_field_start {
                        if self.o.selected(self.field) {
                            if self.emitted_any {
                                self.write_field_sep(out);
                            }
                            self.emitted_any = true;
                        }
                        self.at_field_start = false;
                    }
                    if b == self.o.delim {
                        self.field += 1;
                        self.at_field_start = true;
                    } else if self.o.selected(self.field) {
                        out.write(&[b]);
                    }
                }
            }
            _ => {}
        }
    }

    fn finish(&mut self, out: &mut dyn Sink) {
        match self.o.mode {
            b'b' | b'c' => {
                if self.has_nl || self.pos > 1 {
                    out.write(&[self.o.term]);
                }
            }
            b'f' => {
                if !self.delim_seen {
                    if !self.o.suppress {
                        out.write(&[self.o.term]);
                    }
                    return;
                }
                /* A trailing delimiter starts one more (possibly empty) field;
                 * emit it when selected just like any other field. */
                if self.at_field_start && self.o.selected(self.field) {
                    if self.emitted_any {
                        self.write_field_sep(out);
                    }
                }
                out.write(&[self.o.term]);
            }
            _ => {}
        }
    }
}

fn err_read(out: &mut dyn Sink, name: &[u8]) -> i32 {
    puts(out, "cut: ");
    putb(out, name);
    puts(out, ": read error\n");
    1
}

/// Feed one memory buffer through the same line state machine as descriptors.
fn cut_mem(data: &[u8], o: &CutOpts<'_>, out: &mut dyn Sink) -> i32 {
    let mut start = 0usize;
    while start < data.len() {
        let mut end = start;
        while end < data.len() && data[end] != o.term {
            end += 1;
        }
        let has_nl = end < data.len();
        let line = &data[start..end];
        let delim_seen = o.mode == b'f' && line.contains(&o.delim);
        let mut cl = CutLine::new(o, has_nl, delim_seen);
        cl.feed(line, out);
        cl.finish(out);
        if !has_nl {
            break;
        }
        start = end + 1;
    }
    0
}

/// Cut a seekable descriptor without a fixed line buffer: scan to the next
/// newline to learn the line length and whether the field delimiter occurs,
/// rewind to the line start, replay exactly that many bytes, then skip the
/// newline. Empty input produces no output; an empty line still produces the
/// newline.
fn cut_fd(fd: u64, o: &CutOpts<'_>, out: &mut dyn Sink, label: &[u8]) -> i32 {
    let mut buf = [0u8; fs::IO_MAX];
    loop {
        let start = match fs::lseek(fd, 0, fs::SEEK_CUR) {
            v if v >= 0 => v,
            _ => {
                puts(out, "cut: seek error\n");
                return 1;
            }
        };
        let mut len: u64 = 0;
        let mut has_nl = false;
        let mut delim_seen = false;
        loop {
            let r = fs::read(fd, &mut buf);
            if r < 0 {
                return err_read(out, label);
            }
            if r == 0 {
                break;
            }
            let n = r as usize;
            let mut hit = None;
            for k in 0..n {
                let b = buf[k];
                if b == o.term {
                    hit = Some(k);
                    has_nl = true;
                    break;
                }
                if o.mode == b'f' && b == o.delim {
                    delim_seen = true;
                }
            }
            if let Some(k) = hit {
                len += k as u64;
                break;
            }
            len += n as u64;
        }
        if len == 0 && !has_nl {
            return 0;
        }
        if fs::lseek(fd, start, fs::SEEK_SET) < 0 {
            puts(out, "cut: seek error\n");
            return 1;
        }
        let mut cl = CutLine::new(o, has_nl, delim_seen);
        let mut left = len;
        while left > 0 {
            let want = left.min(buf.len() as u64) as usize;
            let r = fs::read(fd, &mut buf[..want]);
            if r <= 0 {
                return err_read(out, label);
            }
            cl.feed(&buf[..r as usize], out);
            left -= r as u64;
        }
        cl.finish(out);
        if has_nl {
            if fs::lseek(fd, start + len as i64 + 1, fs::SEEK_SET) < 0 {
                puts(out, "cut: seek error\n");
                return 1;
            }
        } else {
            return 0;
        }
    }
}

fn cut_stdin(stdin: &mut Stdin, o: &CutOpts<'_>, out: &mut dyn Sink) -> i32 {
    if let Some(fd) = stdin.fd() {
        return cut_fd(fd, o, out, b"-");
    }
    let mut buf = [0u8; super::SPILL_RAM];
    let mut n = 0usize;
    while n < buf.len() {
        let r = stdin.read(&mut buf[n..]);
        if r == 0 {
            break;
        }
        n += r;
    }
    cut_mem(&buf[..n], o, out)
}

pub(super) fn cmd_cut(
    shell: &mut Shell,
    cmd: &Cmd,
    stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> i32 {
    let mut o = CutOpts {
        mode: 0,
        ranges: [CutRange { start: 0, end: 0 }; MAX_RANGES],
        nr: 0,
        delim: b'\t',
        delim_set: false,
        suppress: false,
        complement: false,
        out_delim: None,
        term: b'\n',
    };
    let mut mask = 0u64;
    let mut i = 1usize;
    while i < cmd.argc.min(64) {
        let opt_i = i;
        let a = cmd.argv[i];
        if a == b"--" {
            mask |= 1u64 << i;
            break;
        }
        if a.len() > 2 && a[0] == b'-' && a[1] == b'-' {
            let body = &a[2..];
            let mut eq_at = None;
            for k in 0..body.len() {
                if body[k] == b'=' {
                    eq_at = Some(k);
                    break;
                }
            }
            let name: &[u8] = match eq_at {
                Some(k) => &body[..k],
                None => body,
            };
            let eq: Option<&[u8]> = match eq_at {
                Some(k) => Some(&body[k + 1..]),
                None => None,
            };
            let canonical = match cut_long_resolve(name) {
                Ok(c) => c,
                Err(0) => {
                    puts(out, "cut: unrecognized option '");
                    putb(out, a);
                    puts(out, "'\n");
                    out.write(CUT_TRY);
                    return 1;
                }
                Err(_) => {
                    puts(out, "cut: option '");
                    putb(out, a);
                    puts(out, "' is ambiguous; possibilities:");
                    for &(n, _) in CUT_LONG {
                        if n.starts_with(name) {
                            puts(out, " '--");
                            putb(out, n);
                            puts(out, "'");
                        }
                    }
                    puts(out, "\n");
                    out.write(CUT_TRY);
                    return 1;
                }
            };
            let mut opt = 0u8;
            let mut needs_arg = false;
            for &(n, ch) in CUT_LONG {
                if n == canonical {
                    opt = ch;
                    needs_arg = matches!(ch, b'b' | b'c' | b'f' | b'd' | b'o');
                }
            }
            if !needs_arg && eq.is_some() {
                puts(out, "cut: option '--");
                putb(out, canonical);
                puts(out, "' doesn't allow an argument\n");
                out.write(CUT_TRY);
                return 1;
            }
            let val: &[u8] = if needs_arg {
                if let Some(v) = eq {
                    v
                } else if i + 1 < cmd.argc {
                    i += 1;
                    if i < 64 {
                        mask |= 1u64 << i;
                    }
                    cmd.argv[i]
                } else {
                    puts(out, "cut: option '--");
                    putb(out, canonical);
                    puts(out, "' requires an argument\n");
                    out.write(CUT_TRY);
                    return 1;
                }
            } else {
                b""
            };
            match opt {
                b'h' => {
                    out.write(CUT_HELP);
                    return 0;
                }
                b'v' => {
                    puts(out, "cut (Novus OS nsh) 1.0\n");
                    return 0;
                }
                b'm' => o.complement = true,
                b's' => o.suppress = true,
                b'z' => o.term = 0,
                b'o' => {
                    /* GNU treats --output-delimiter='' as a single NUL. */
                    o.out_delim = Some(if val.is_empty() { b"\0" } else { val });
                }
                b'd' => {
                    if val.len() > 1 {
                        puts(out, "cut: the delimiter must be a single character\n");
                        out.write(CUT_TRY);
                        return 1;
                    }
                    /* GNU treats -d '' as the NUL byte. */
                    o.delim = if val.is_empty() { 0 } else { val[0] };
                    o.delim_set = true;
                }
                _ => {
                    if o.mode != 0 {
                        puts(out, "cut: only one type of list may be specified\n");
                        out.write(CUT_TRY);
                        return 1;
                    }
                    o.mode = opt;
                    if let Err(e) = parse_list(val, &mut o) {
                        return report_range_error(out, &o, e);
                    }
                }
            }
            mask |= 1u64 << opt_i;
            if i != opt_i && i < 64 {
                mask |= 1u64 << i;
            }
            i += 1;
            continue;
        }
        if a.len() < 2 || a[0] != b'-' {
            i += 1;
            continue;
        }
        let mut j = 1usize;
        while j < a.len() {
            let ch = a[j];
            match ch {
                b's' => {
                    o.suppress = true;
                    j += 1;
                }
                b'z' => {
                    o.term = 0;
                    j += 1;
                }
                b'n' => {
                    /* Obsolete GNU option: accepted and ignored. */
                    j += 1;
                }
                b'd' | b'f' | b'b' | b'c' => {
                    let val: &[u8];
                    if j + 1 < a.len() {
                        val = &a[j + 1..];
                    } else if i + 1 < cmd.argc {
                        i += 1;
                        if i < 64 {
                            mask |= 1u64 << i;
                        }
                        val = cmd.argv[i];
                    } else {
                        puts(out, "cut: option requires an argument -- '");
                        out.write(&[ch]);
                        puts(out, "'\n");
                        out.write(CUT_TRY);
                        return 1;
                    }
                    if ch == b'd' {
                        if val.len() > 1 {
                            puts(out, "cut: the delimiter must be a single character\n");
                            out.write(CUT_TRY);
                            return 1;
                        }
                        o.delim = if val.is_empty() { 0 } else { val[0] };
                        o.delim_set = true;
                    } else {
                        if o.mode != 0 {
                            puts(out, "cut: only one type of list may be specified\n");
                            out.write(CUT_TRY);
                            return 1;
                        }
                        o.mode = ch;
                        if let Err(e) = parse_list(val, &mut o) {
                            return report_range_error(out, &o, e);
                        }
                    }
                    j = a.len();
                }
                _ => {
                    puts(out, "cut: invalid option -- '");
                    out.write(&[ch]);
                    puts(out, "'\n");
                    out.write(CUT_TRY);
                    return 1;
                }
            }
        }
        mask |= 1u64 << opt_i;
        if i != opt_i && i < 64 {
            mask |= 1u64 << i;
        }
        i += 1;
    }

    if o.mode == 0 {
        puts(out, "cut: you must specify a list of bytes, characters, or fields\n");
        out.write(CUT_TRY);
        return 1;
    }
    if o.delim_set && o.mode != b'f' {
        puts(out, "cut: an input delimiter may be specified only when operating on fields\n");
        out.write(CUT_TRY);
        return 1;
    }
    if o.suppress && o.mode != b'f' {
        puts(out, "cut: suppressing non-delimited lines makes sense\n\tonly when operating on fields\n");
        out.write(CUT_TRY);
        return 1;
    }

    let mut any_file = false;
    for k in 1..cmd.argc {
        if !(k < 64 && mask & (1u64 << k) != 0) {
            any_file = true;
            break;
        }
    }
    if !any_file {
        return cut_stdin(stdin, &o, out);
    }

    let mut status = 0;
    for k in 1..cmd.argc {
        if k < 64 && mask & (1u64 << k) != 0 {
            continue;
        }
        let a = cmd.argv[k];
        if a == b"-" {
            status |= cut_stdin(stdin, &o, out);
            continue;
        }
        let mut abs = [0u8; PATH_MAX];
        let n = shell.abs_path(a, &mut abs);
        if n == 0 {
            puts(out, "cut: bad path\n");
            status = 1;
            continue;
        }
        let ap = to_str(&abs[..n]);
        match fs::stat(ap) {
            Some(st) if st.mode == fs::MODE_DIR => {
                puts(out, "cut: ");
                putb(out, a);
                puts(out, ": is a directory\n");
                status = 1;
                continue;
            }
            None => {
                puts(out, "cut: ");
                putb(out, a);
                puts(out, ": no such file\n");
                status = 1;
                continue;
            }
            Some(_) => {}
        }
        let fd = match fs::open(ap, false) {
            Some(f) => f,
            None => {
                puts(out, "cut: ");
                putb(out, a);
                puts(out, ": no such file\n");
                status = 1;
                continue;
            }
        };
        status |= cut_fd(fd, &o, out, a);
        fs::close(fd);
    }
    status
}
