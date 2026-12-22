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

const CUT_USAGE: &[u8] =
    b"usage: cut -b LIST | -c LIST | -f LIST [-d DELIM] [-s] [file...]\n";
const MAX_RANGES: usize = 32;
const MAX_POS: u64 = 1 << 62;

#[derive(Clone, Copy)]
struct CutRange {
    start: u64,
    end: u64,
}

#[derive(Clone, Copy)]
struct CutOpts {
    /// 0 = none, b'b'/b'c' = byte positions, b'f' = fields.
    mode: u8,
    ranges: [CutRange; MAX_RANGES],
    nr: usize,
    delim: u8,
    delim_set: bool,
    suppress: bool,
}

impl CutOpts {
    fn selected(&self, n: u64) -> bool {
        for r in self.ranges[..self.nr].iter() {
            if n >= r.start && n <= r.end {
                return true;
            }
        }
        false
    }
}

fn puts(out: &mut dyn Sink, s: &str) {
    out.write(s.as_bytes());
}

fn putb(out: &mut dyn Sink, b: &[u8]) {
    out.write(b);
}

/// Parse a comma-separated 1-based position list (`1`, `2-4`, `5-`, `-3`),
/// sort and merge overlapping/adjacent ranges so output follows input order
/// and never duplicates a selected byte or field.
fn parse_list(arg: &[u8], o: &mut CutOpts) -> Result<(), &'static [u8]> {
    let mut n = 0usize;
    let mut i = 0usize;
    if arg.is_empty() {
        return Err(b"invalid range");
    }
    loop {
        let start_i = i;
        while i < arg.len() && arg[i] != b',' {
            i += 1;
        }
        let item = &arg[start_i..i];
        if item.is_empty() || n >= MAX_RANGES {
            return Err(if n >= MAX_RANGES { b"too many ranges" } else { b"invalid range" });
        }
        let mut dash = None;
        for (k, &b) in item.iter().enumerate() {
            if b == b'-' {
                if dash.is_some() {
                    return Err(b"invalid range");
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
                    return Err(b"invalid range with no endpoint");
                }
                let start = if left.is_empty() { 1 } else { parse_num(left)? };
                let end = if right.is_empty() { MAX_POS } else { parse_num(right)? };
                if start > end {
                    return Err(b"invalid decreasing range");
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
            return Err(b"invalid range");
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
            if r.start <= last.end.saturating_add(1) {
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

fn parse_num(s: &[u8]) -> Result<u64, &'static [u8]> {
    if s.is_empty() {
        return Err(b"invalid range");
    }
    let mut v: u64 = 0;
    for &b in s.iter() {
        if !b.is_ascii_digit() {
            return Err(b"invalid range");
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as u64);
        if v > MAX_POS {
            return Err(b"invalid range");
        }
    }
    if v == 0 {
        return Err(b"positions are numbered from 1");
    }
    Ok(v)
}

fn range_name(o: &CutOpts) -> &'static [u8] {
    if o.mode == b'f' {
        b"field range"
    } else if o.mode == b'b' {
        b"byte range"
    } else {
        b"character range"
    }
}

fn report_range_error(out: &mut dyn Sink, o: &CutOpts, e: &[u8]) -> i32 {
    puts(out, "cut: ");
    if e == b"positions are numbered from 1" {
        if o.mode == b'f' {
            puts(out, "fields are numbered from 1\n");
        } else {
            puts(out, "byte/character positions are numbered from 1\n");
        }
    } else if e == b"invalid decreasing range" {
        puts(out, "invalid decreasing range\n");
    } else if e == b"too many ranges" {
        puts(out, "too many ranges\n");
    } else {
        putb(out, e);
        puts(out, "\n");
    }
    1
}

struct CutLine<'a> {
    o: &'a CutOpts,
    has_nl: bool,
    delim_seen: bool,
    pos: u64,
    field: u64,
    emitted_any: bool,
    at_field_start: bool,
}

impl<'a> CutLine<'a> {
    fn new(o: &'a CutOpts, has_nl: bool, delim_seen: bool) -> CutLine<'a> {
        CutLine {
            o,
            has_nl,
            delim_seen,
            pos: 1,
            field: 1,
            emitted_any: false,
            at_field_start: true,
        }
    }

    fn feed(&mut self, data: &[u8], out: &mut dyn Sink) {
        match self.o.mode {
            b'b' | b'c' => {
                for &b in data.iter() {
                    if self.o.selected(self.pos) {
                        out.write(&[b]);
                    }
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
                                out.write(&[self.o.delim]);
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
                    out.write(b"\n");
                }
            }
            b'f' => {
                if !self.delim_seen {
                    if !self.o.suppress {
                        out.write(b"\n");
                    }
                    return;
                }
                /* A trailing delimiter starts one more (possibly empty) field;
                 * emit it when selected just like any other field. */
                if self.at_field_start && self.o.selected(self.field) {
                    if self.emitted_any {
                        out.write(&[self.o.delim]);
                    }
                }
                out.write(b"\n");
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
fn cut_mem(data: &[u8], o: &CutOpts, out: &mut dyn Sink) -> i32 {
    let mut start = 0usize;
    while start < data.len() {
        let mut end = start;
        while end < data.len() && data[end] != b'\n' {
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
fn cut_fd(fd: u64, o: &CutOpts, out: &mut dyn Sink, label: &[u8]) -> i32 {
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
                if b == b'\n' {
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

fn cut_stdin(stdin: &mut Stdin, o: &CutOpts, out: &mut dyn Sink) -> i32 {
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
    };
    let mut mask = 0u64;
    let mut i = 1usize;
    while i < cmd.argc.min(64) {
        let a = cmd.argv[i];
        if a == b"--" {
            mask |= 1u64 << i;
            break;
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
                b'd' | b'f' | b'b' | b'c' => {
                    let val: &[u8];
                    if j + 1 < a.len() {
                        val = &a[j + 1..];
                    } else if i + 1 < cmd.argc {
                        i += 1;
                        mask |= 1u64 << i;
                        val = cmd.argv[i];
                    } else {
                        puts(out, "cut: option requires an argument -- '");
                        out.write(&[ch]);
                        puts(out, "'\n");
                        out.write(CUT_USAGE);
                        return 2;
                    }
                    if ch == b'd' {
                        if val.len() != 1 {
                            puts(out, "cut: the delimiter must be a single character\n");
                            return 1;
                        }
                        o.delim = val[0];
                        o.delim_set = true;
                    } else {
                        if o.mode != 0 {
                            puts(out, "cut: only one type of list may be specified\n");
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
                    out.write(CUT_USAGE);
                    return 2;
                }
            }
        }
        mask |= 1u64 << i;
        i += 1;
    }

    if o.mode == 0 {
        puts(out, "cut: you must specify a list of bytes, characters, or fields\n");
        out.write(CUT_USAGE);
        return 1;
    }
    if o.delim_set && o.mode != b'f' {
        puts(out, "cut: an input delimiter may be specified only when operating on fields\n");
        return 1;
    }
    if o.suppress && o.mode != b'f' {
        puts(out, "cut: suppressing non-delimited lines makes sense only when operating on fields\n");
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
