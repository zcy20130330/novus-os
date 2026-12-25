//! `pr`: paginate or columnate files for printing (GNU coreutils 8.32 subset).
//!
//! Implemented: file/stdin input, `-t/--omit-header`, `-T/--omit-pagination`,
//! `-d/--double-space`, `-l/--length`, `-o/--indent`, `-w/--width`,
//! `-W/--page-width`, `-h/--header`, `-D/--date-format` (strftime subset),
//! `-n/--number-lines[=SEP[DIGITS]]`, `-N/--first-line-number`, `-COLUMN`
//! column layout (down or `-a` across), `-m/--merge` parallel files,
//! `-s/--separator[=CHAR]`, `-S/--sep-string[=STRING]`, `-J/--join-lines`,
//! `-F/-f/--form-feed`, `-r/--no-file-warnings`, `+FIRST[:LAST]` /
//! `--pages=`, `--help` and `--version`.
//!
//! GNU pr's page geometry is reproduced exactly: a normal page is PAGE_LENGTH
//! lines (5 header lines, PAGE_LENGTH-10 body rows padded with blank lines,
//! 5 trailer lines); `-t` omits headers/trailers and uses the full PAGE_LENGTH
//! rows per page; `-F` uses the 5-line header, no body padding and a trailing
//! form feed; columns compute `col_width = (width - (cols-1)*sep_len) / cols`
//! and tab-compress their padding at 8-column stops. Input lines are buffered
//! in a static 64 KiB arena (no heap), like `column`; inputs larger than the
//! arena are rejected with a clear diagnostic. Tab expansion/compression
//! controls (`-e`, `-i`) and control-character display (`-c`, `-v`) are
//! accepted but do not transform bytes.

use core::cell::UnsafeCell;
use super::{to_str, Cmd, Sink, Shell, Stdin, MAX_ARGS, PATH_MAX};
use crate::fs;

const PR_TRY: &[u8] = b"Try 'pr --help' for more information.\n";
const PR_HELP: &[u8] = b"Usage: pr [OPTION]... [FILE]...\nPaginate or columnate FILE(s) for printing.\n\n  +FIRST_PAGE[:LAST_PAGE], --pages=FIRST_PAGE[:LAST_PAGE]\n                    begin [stop] printing with page FIRST_[LAST_]PAGE\n  -COLUMN, --columns=COLUMN\n                    output COLUMN columns and print columns down\n  -a, --across      print columns across rather than down\n  -d, --double-space\n                    double space the output\n  -D, --date-format=FORMAT\n                    use FORMAT for the header date\n  -F, -f, --form-feed\n                    use form feeds instead of newlines to separate pages\n  -h, --header=HEADER\n                    use a centered HEADER instead of filename in page header\n  -J, --join-lines  merge full lines, turns off -W line truncation\n  -l, --length=PAGE_LENGTH\n                    set the page length to PAGE_LENGTH (66) lines\n  -m, --merge       print all files in parallel, one in each column\n  -n[SEP[DIGITS]], --number-lines[=SEP[DIGITS]]\n                    number lines, use DIGITS (5) digits, then SEP (TAB)\n  -N, --first-line-number=NUMBER\n                    start counting with NUMBER at 1st line of first page\n  -o, --indent=MARGIN\n                    offset each line with MARGIN (zero) spaces\n  -r, --no-file-warnings\n                    omit warning when a file cannot be opened\n  -s[CHAR], --separator[=CHAR]\n                    separate columns by a single character\n  -S[STRING], --sep-string[=STRING]\n                    separate columns by STRING\n  -t, --omit-header omit page headers and trailers\n  -T, --omit-pagination\n                    omit page headers and trailers, eliminate pagination\n  -w, --width=PAGE_WIDTH\n                    set page width to PAGE_WIDTH (72) characters\n  -W, --page-width=PAGE_WIDTH\n                    set page width to PAGE_WIDTH (72) characters always\n      --help     display this help and exit\n      --version  output version information and exit\n";

const ARENA_CAP: usize = 65536;
const MAX_LINES: usize = 8192;
const MAX_COLS: usize = 64;

#[derive(Clone, Copy)]
struct Line {
    off: u32,
    len: u32,
}

struct State {
    arena: [u8; ARENA_CAP],
    alen: usize,
    lines: [Line; MAX_LINES],
    nlines: usize,
    file_first: [usize; MAX_ARGS],
    file_cnt: [usize; MAX_ARGS],
}

struct StateCell(UnsafeCell<State>);
unsafe impl Sync for StateCell {}

static PR_STATE: StateCell = StateCell(UnsafeCell::new(State {
    arena: [0u8; ARENA_CAP],
    alen: 0,
    lines: [Line { off: 0, len: 0 }; MAX_LINES],
    nlines: 0,
    file_first: [0usize; MAX_ARGS],
    file_cnt: [0usize; MAX_ARGS],
}));

fn st() -> &'static mut State {
    unsafe { &mut *PR_STATE.0.get() }
}

fn line_bytes(i: usize) -> &'static [u8] {
    unsafe {
        let s = &*PR_STATE.0.get();
        let l = s.lines[i];
        &s.arena[l.off as usize..l.off as usize + l.len as usize]
    }
}

fn reset_lines() {
    let s = st();
    s.alen = 0;
    s.nlines = 0;
}

fn puts(out: &mut dyn Sink, s: &str) {
    out.write(s.as_bytes());
}

fn putb(out: &mut dyn Sink, b: &[u8]) {
    out.write(b);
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

fn name_safe(c: u8) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(c, b'+' | b',' | b'-' | b'.' | b'/' | b'@' | b'_' | b'=' | b'%')
}

fn put_quoted_name(out: &mut dyn Sink, n: &[u8]) {
    if n.iter().all(|&c| name_safe(c)) {
        putb(out, n);
        return;
    }
    let has_sq = n.contains(&b'\'');
    let has_dq = n.contains(&b'"');
    let has_meta = n.iter().any(|&c| matches!(c, b'\\' | b'$' | b'`' | b'!'));
    if has_sq && !has_dq && !has_meta {
        out.write(b"\"");
        putb(out, n);
        out.write(b"\"");
    } else {
        out.write(b"'");
        for &c in n {
            if c == b'\'' {
                out.write(b"'\\''");
            } else {
                out.write(&[c]);
            }
        }
        out.write(b"'");
    }
}

fn errno_text(code: i64) -> &'static str {
    match code {
        crate::sys::SVC_EINVAL => "Invalid argument",
        crate::sys::SVC_EACCES => "Permission denied",
        crate::sys::SVC_EPERM => "Operation not permitted",
        crate::sys::SVC_ENOSPC => "No space left on device",
        crate::sys::SVC_EEXIST => "File exists",
        crate::sys::SVC_ENOENT => "No such file or directory",
        crate::sys::SVC_EFBIG => "File too large",
        crate::sys::SVC_ENAMETOOLONG => "File name too long",
        crate::sys::SVC_ENOTDIR => "Not a directory",
        crate::sys::SVC_EISDIR => "Is a directory",
        crate::sys::SVC_EIO => "Input/output error",
        crate::sys::SVC_EMFILE => "Too many open files",
        crate::sys::SVC_EROFS => "Read-only file system",
        _ => "Input/output error",
    }
}

fn parse_u64(s: &[u8]) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &c in s {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((c - b'0') as u64)?;
    }
    Some(v)
}

#[derive(Clone, Copy, PartialEq)]
enum SepMode {
    Default,
    Char,
    String,
}

struct Opts<'a> {
    cols: usize,
    cols_explicit: bool,
    across: bool,
    merge: bool,
    join: bool,
    omit_header: bool,
    form_feed: bool,
    double_space: bool,
    no_file_warnings: bool,
    page_len: usize,
    width: usize,
    width_kind: u8, /* 0 default, 1 -w, 2 -W */
    indent: usize,
    header: Option<&'a [u8]>,
    date_fmt: Option<&'a [u8]>,
    numbering: bool,
    num_sep: u8,
    num_digits: usize,
    first_line: u64,
    sep_mode: SepMode,
    sep_char: u8,
    sep_str: &'a [u8],
    first_page: u64,
    last_page: u64,
}

impl<'a> Opts<'a> {
    fn new() -> Opts<'a> {
        Opts {
            cols: 1,
            cols_explicit: false,
            across: false,
            merge: false,
            join: false,
            omit_header: false,
            form_feed: false,
            double_space: false,
            no_file_warnings: false,
            page_len: 66,
            width: 72,
            width_kind: 0,
            indent: 0,
            header: None,
            date_fmt: None,
            numbering: false,
            num_sep: b'\t',
            num_digits: 5,
            first_line: 1,
            sep_mode: SepMode::Default,
            sep_char: b'\t',
            sep_str: b" ",
            first_page: 1,
            last_page: u64::MAX,
        }
    }
}

fn cols_error(val: &[u8], out: &mut dyn Sink) -> i32 {
    puts(out, "pr: invalid number of columns: '");
    putb(out, val);
    puts(out, "'");
    if parse_u64(val) == Some(0) {
        puts(out, ": Numerical result out of range");
    }
    puts(out, "\n");
    1
}

fn invalid_arg(opt: &str, val: &[u8], out: &mut dyn Sink) -> i32 {
    puts(out, "pr: '");
    puts(out, opt);
    puts(out, "' extra characters or invalid number in the argument: '");
    putb(out, val);
    puts(out, "'\n");
    out.write(PR_TRY);
    1
}

fn set_numbering_arg(rest: &[u8], o: &mut Opts, out: &mut dyn Sink) -> Option<i32> {
    o.numbering = true;
    if rest.is_empty() {
        o.num_sep = b'\t';
        o.num_digits = 5;
        return None;
    }
    if rest[0].is_ascii_digit() {
        match parse_u64(rest) {
            Some(0) | None => return Some(invalid_arg("-n", rest, out)),
            Some(v) => {
                if v > 1000 {
                    return Some(invalid_arg("-n", rest, out));
                }
                o.num_sep = b'\t';
                o.num_digits = v as usize;
                return None;
            }
        }
    }
    let sep = rest[0];
    let ds = &rest[1..];
    if ds.is_empty() {
        o.num_sep = sep;
        o.num_digits = 5;
        return None;
    }
    match parse_u64(ds) {
        Some(0) | None => Some(invalid_arg("-n", ds, out)),
        Some(v) => {
            if v > 1000 {
                return Some(invalid_arg("-n", ds, out));
            }
            o.num_sep = sep;
            o.num_digits = v as usize;
            None
        }
    }
}

fn required_value<'a>(c: u8, val: &'a [u8], o: &mut Opts<'a>, out: &mut dyn Sink) -> Option<i32> {
    match c {
        b'D' => o.date_fmt = Some(val),
        b'h' => o.header = Some(val),
        b'l' => match parse_u64(val) {
            Some(v) if v >= 1 => {
                if v > 1000000 {
                    puts(out, "pr: '-l PAGE_LENGTH' invalid number of lines: '");
                    putb(out, val);
                    puts(out, "': Numerical result out of range\n");
                    return Some(1);
                }
                o.page_len = v as usize;
                if o.page_len <= 10 {
                    o.omit_header = true;
                }
            }
            _ => {
                puts(out, "pr: '-l PAGE_LENGTH' invalid number of lines: '");
                putb(out, val);
                puts(out, "': Numerical result out of range\n");
                return Some(1);
            }
        },
        b'N' => match parse_u64(val) {
            Some(v) => o.first_line = v,
            None => {
                puts(out, "pr: '-N' extra characters or invalid number in the argument: '");
                putb(out, val);
                puts(out, "'\n");
                out.write(PR_TRY);
                return Some(1);
            }
        },
        b'o' => match parse_u64(val) {
            Some(v) if v <= 1_000_000 => o.indent = v as usize,
            _ => {
                puts(out, "pr: '-o' extra characters or invalid number in the argument: '");
                putb(out, val);
                puts(out, "'\n");
                out.write(PR_TRY);
                return Some(1);
            }
        },
        b'w' => match parse_u64(val) {
            Some(v) if v >= 1 => {
                o.width = v as usize;
                o.width_kind = 1;
            }
            _ => {
                puts(out, "pr: invalid width '");
                putb(out, val);
                puts(out, "'\n");
                return Some(1);
            }
        },
        b'W' => match parse_u64(val) {
            Some(v) if v >= 1 => {
                o.width = v as usize;
                o.width_kind = 2;
            }
            _ => {
                puts(out, "pr: invalid width '");
                putb(out, val);
                puts(out, "'\n");
                return Some(1);
            }
        },
        _ => {}
    }
    None
}

enum Parsed {
    Ok,
    Exit(i32),
}

fn short_opt<'a>(c: u8, arg: &'a [u8], o: &mut Opts<'a>, out: &mut dyn Sink) -> Option<Parsed> {
    match c {
        b't' => o.omit_header = true,
        b'T' => o.omit_header = true,
        b'd' => o.double_space = true,
        b'a' => o.across = true,
        b'm' => o.merge = true,
        b'J' => o.join = true,
        b'F' | b'f' => o.form_feed = true,
        b'r' => o.no_file_warnings = true,
        b'c' | b'v' => {}
        b'D' | b'h' | b'l' | b'N' | b'o' | b'w' | b'W' => {
            if let Some(rc) = required_value(c, arg, o, out) {
                return Some(Parsed::Exit(rc));
            }
        }
        b'n' => {
            if let Some(rc) = set_numbering_arg(arg, o, out) {
                return Some(Parsed::Exit(rc));
            }
        }
        b's' => {
            o.sep_mode = SepMode::Char;
            o.sep_str = if arg.is_empty() { b"\t" } else { arg };
            o.sep_char = o.sep_str[0];
        }
        b'S' => {
            o.sep_mode = SepMode::String;
            o.sep_str = arg;
        }
        b'e' | b'i' => { /* accepted, byte output unchanged */ }
        _ => {
            puts(out, "pr: invalid option -- '");
            out.write(&[c]);
            puts(out, "'\n");
            out.write(PR_TRY);
            return Some(Parsed::Exit(1));
        }
    }
    None
}

fn parse_pages(s: &[u8]) -> Option<(u64, u64)> {
    let mut colon = None;
    let mut i = 0usize;
    while i < s.len() {
        if s[i] == b':' {
            colon = Some(i);
            break;
        }
        i += 1;
    }
    let (a, b) = match colon {
        Some(k) => (&s[..k], Some(&s[k + 1..])),
        None => (s, None),
    };
    let first = parse_u64(a)?;
    if first == 0 {
        return None;
    }
    let last = match b {
        Some(x) => {
            let v = parse_u64(x)?;
            if v < first {
                return None;
            }
            v
        }
        None => u64::MAX,
    };
    Some((first, last))
}

fn long_opt<'a>(arg: &'a [u8], o: &mut Opts<'a>, out: &mut dyn Sink) -> Parsed {
    let body = &arg[2..];
    let mut eq = None;
    let mut k = 0usize;
    while k < body.len() {
        if body[k] == b'=' {
            eq = Some(k);
            break;
        }
        k += 1;
    }
    let (name, val_opt) = match eq {
        Some(k) => (&body[..k], Some(&body[k + 1..])),
        None => (body, None),
    };
    let is_flag = matches!(name, b"across" | b"double-space" | b"form-feed" | b"join-lines" | b"merge" | b"no-file-warnings" | b"omit-header" | b"omit-pagination" | b"show-control-chars" | b"show-nonprinting");
    let _ = is_flag;
    match name {
        b"pages" | b"columns" | b"date-format" | b"header" | b"length"
        | b"first-line-number" | b"indent" | b"width" | b"page-width" => {
            let val: &[u8];
            if let Some(v) = val_opt {
                val = v;
            } else {
                /* Long required argument is the next argv token: signal via
                 * a sentinel handled by the caller is awkward here, so return
                 * Exit(-2) with out untouched; caller retries after peeking. */
                let _ = val_opt;
                return Parsed::Exit(-2);
            }
            let c = match name {
                b"pages" => {
                    match parse_pages(val) {
                        Some((a, b)) => {
                            o.first_page = a;
                            o.last_page = b;
                        }
                        None => {
                            puts(out, "pr: invalid --pages argument '");
                            putb(out, val);
                            puts(out, "'\n");
                            return Parsed::Exit(1);
                        }
                    }
                    return Parsed::Ok;
                }
                b"columns" => {
                    match parse_u64(val) {
                        Some(v) if v >= 1 && v as usize <= MAX_COLS => {
                            o.cols = v as usize;
                            o.cols_explicit = true;
                            return Parsed::Ok;
                        }
                        _ => return Parsed::Exit(cols_error(val, out)),
                    }
                }
                b"date-format" => b'D',
                b"header" => b'h',
                b"length" => b'l',
                b"first-line-number" => b'N',
                b"indent" => b'o',
                b"width" => b'w',
                _ => b'W',
            };
            if let Some(rc) = required_value(c, val, o, out) {
                return Parsed::Exit(rc);
            }
            Parsed::Ok
        }
        b"number-lines" => match set_numbering_arg(val_opt.unwrap_or(b""), o, out) {
            Some(rc) => Parsed::Exit(rc),
            None => Parsed::Ok,
        },
        b"separator" => {
            o.sep_mode = SepMode::Char;
            let v = val_opt.unwrap_or(b"");
            o.sep_str = if v.is_empty() { b"\t" } else { v };
            o.sep_char = o.sep_str[0];
            Parsed::Ok
        }
        b"sep-string" => {
            o.sep_mode = SepMode::String;
            o.sep_str = val_opt.unwrap_or(b" ");
            Parsed::Ok
        }
        b"expand-tabs" | b"output-tabs" => Parsed::Ok,
        _ => {
            let known = matches!(name, b"across" | b"double-space" | b"form-feed"
                | b"join-lines" | b"merge" | b"no-file-warnings" | b"omit-header"
                | b"omit-pagination" | b"show-control-chars" | b"show-nonprinting"
                | b"help" | b"version");
            if !known {
                puts(out, "pr: unrecognized option '");
                putb(out, arg);
                puts(out, "'\n");
                out.write(PR_TRY);
                return Parsed::Exit(1);
            }
            if val_opt.is_some() {
                puts(out, "pr: option '--");
                putb(out, name);
                puts(out, "' doesn't allow an argument\n");
                out.write(PR_TRY);
                return Parsed::Exit(1);
            }
            match name {
                b"help" => { out.write(PR_HELP); return Parsed::Exit(0); }
                b"version" => { puts(out, "pr (Novus OS nsh) 1.0\n"); return Parsed::Exit(0); }
                b"across" => o.across = true,
                b"double-space" => o.double_space = true,
                b"form-feed" => o.form_feed = true,
                b"join-lines" => o.join = true,
                b"merge" => o.merge = true,
                b"no-file-warnings" => o.no_file_warnings = true,
                b"omit-header" | b"omit-pagination" => o.omit_header = true,
                _ => {}
            }
            Parsed::Ok
        }
    }
}

/* ---------------------------------------------------------------------- */
/* Input loading                                                           */

enum Loaded {
    Ok,
    Err(i32),
}

fn load_stream(shell: &Shell, name: Option<&[u8]>, stdin: &mut Stdin, out: &mut dyn Sink, warn: bool) -> Loaded {
    let mut fd: Option<u64> = None;
    let mut use_stdin = name.is_none();
    if let Some(n) = name {
        if n == b"-" {
            use_stdin = true;
        } else {
            if n.is_empty() {
                if warn { puts(out, "pr: '': No such file or directory\n"); }
                return Loaded::Err(1);
            }
            let mut abs = [0u8; PATH_MAX];
            let an = shell.abs_path(n, &mut abs);
            if an == 0 {
                if warn {
                    puts(out, "pr: ");
                    put_quoted_name(out, n);
                    puts(out, ": File name too long\n");
                }
                return Loaded::Err(1);
            }
            let ap = to_str(&abs[..an]);
            match fs::stat(ap) {
                None => {
                    if warn {
                        puts(out, "pr: ");
                        put_quoted_name(out, n);
                        puts(out, ": No such file or directory\n");
                    }
                    return Loaded::Err(1);
                }
                Some(s) if s.mode == fs::MODE_DIR => {
                    if warn {
                        puts(out, "pr: ");
                        put_quoted_name(out, n);
                        puts(out, ": Is a directory\n");
                    }
                    return Loaded::Err(1);
                }
                Some(_) => match fs::openat(fs::AT_FDCWD, ap, fs::O_RDONLY) {
                    Ok(f) => fd = Some(f),
                    Err(e) => {
                        if warn {
                            puts(out, "pr: ");
                            put_quoted_name(out, n);
                            puts(out, ": ");
                            puts(out, errno_text(e));
                            puts(out, "\n");
                        }
                        return Loaded::Err(1);
                    }
                },
            }
        }
    }

    let s = st();
    let mut line_start = s.alen;
    let mut pending = false;
    let mut buf = [0u8; 4096];
    let mut read_err = 0i64;
    loop {
        let n = if use_stdin {
            stdin.read(&mut buf)
        } else {
            let r = fs::read(fd.unwrap(), &mut buf);
            if r < 0 {
                read_err = r;
                break;
            }
            r as usize
        };
        if n == 0 {
            break;
        }
        let s = st();
        let mut i = 0usize;
        while i < n {
            let b = buf[i];
            if b == b'\n' {
                if s.nlines >= MAX_LINES {
                    if let Some(f) = fd {
                        fs::close(f);
                    }
                    puts(out, "pr: input too large for nsh buffer\n");
                    return Loaded::Err(1);
                }
                let len = s.alen - line_start;
                s.lines[s.nlines] = Line { off: line_start as u32, len: len as u32 };
                s.nlines += 1;
                line_start = s.alen;
                pending = false;
            } else {
                if s.alen >= ARENA_CAP {
                    if let Some(f) = fd {
                        fs::close(f);
                    }
                    puts(out, "pr: input too large for nsh buffer\n");
                    return Loaded::Err(1);
                }
                s.arena[s.alen] = b;
                s.alen += 1;
                pending = true;
            }
            i += 1;
        }
    }
    if read_err < 0 {
        if let Some(f) = fd {
            fs::close(f);
        }
        if warn {
            let label: &[u8] = name.unwrap_or(b"-");
            puts(out, "pr: ");
            put_quoted_name(out, label);
            puts(out, ": ");
            puts(out, errno_text(read_err));
            puts(out, "\n");
        }
        return Loaded::Err(1);
    }
    let s = st();
    if pending {
        if s.nlines >= MAX_LINES {
            if let Some(f) = fd {
                fs::close(f);
            }
            puts(out, "pr: input too large for nsh buffer\n");
            return Loaded::Err(1);
        }
        let len = s.alen - line_start;
        s.lines[s.nlines] = Line { off: line_start as u32, len: len as u32 };
        s.nlines += 1;
    }
    if let Some(f) = fd {
        fs::close(f);
    }
    Loaded::Ok
}

/* ---------------------------------------------------------------------- */
/* Header date formatting (subset of strftime)                             */

fn two(out: &mut dyn Sink, v: u32) {
    out.write(&[b'0' + ((v / 10) % 10) as u8, b'0' + (v % 10) as u8]);
}

fn format_date(fmt: &[u8], out: &mut dyn Sink) {
    let now = crate::sys::localtime();
    let (year, month, day, hour, minute, second, weekday) = match now {
        Some(t) => (t.year as u32, t.month as u32, t.day as u32,
                    t.hour as u32, t.minute as u32, t.second as u32, t.weekday as u32),
        None => (1970, 1, 1, 0, 0, 0, 4),
    };
    const MON_S: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun",
                               "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    const MON_L: [&str; 12] = ["January", "February", "March", "April", "May", "June",
                               "July", "August", "September", "October", "November", "December"];
    const DAY_S: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let mi = if month >= 1 && month <= 12 { (month - 1) as usize } else { 0 };
    let wi = (weekday % 7) as usize;
    let mut i = 0usize;
    while i < fmt.len() {
        if fmt[i] != b'%' || i + 1 >= fmt.len() {
            out.write(&[fmt[i]]);
            i += 1;
            continue;
        }
        i += 1;
        let c = fmt[i];
        i += 1;
        match c {
            b'%' => out.write(b"%"),
            b'n' => out.write(b"\n"),
            b't' => out.write(b"\t"),
            b'Y' => {
                let mut b = [0u8; 4];
                b[0] = b'0' + ((year / 1000) % 10) as u8;
                b[1] = b'0' + ((year / 100) % 10) as u8;
                b[2] = b'0' + ((year / 10) % 10) as u8;
                b[3] = b'0' + (year % 10) as u8;
                out.write(&b);
            }
            b'y' => two(out, year % 100),
            b'm' => two(out, month),
            b'd' => two(out, day),
            b'e' => {
                out.write(&[if day < 10 { b' ' } else { b'0' + (day / 10) as u8 }]);
                out.write(&[b'0' + (day % 10) as u8]);
            }
            b'H' => two(out, hour),
            b'M' => two(out, minute),
            b'S' => two(out, second),
            b'R' => {
                two(out, hour);
                out.write(b":");
                two(out, minute);
            }
            b'T' => {
                two(out, hour);
                out.write(b":");
                two(out, minute);
                out.write(b":");
                two(out, second);
            }
            b'F' => {
                let mut b = [0u8; 4];
                b[0] = b'0' + ((year / 1000) % 10) as u8;
                b[1] = b'0' + ((year / 100) % 10) as u8;
                b[2] = b'0' + ((year / 10) % 10) as u8;
                b[3] = b'0' + (year % 10) as u8;
                out.write(&b);
                out.write(b"-");
                two(out, month);
                out.write(b"-");
                two(out, day);
            }
            b'b' | b'h' => puts(out, MON_S[mi]),
            b'B' => puts(out, MON_L[mi]),
            b'a' => puts(out, DAY_S[wi]),
            b'I' => {
                let h12 = match hour % 12 { 0 => 12, x => x };
                two(out, h12);
            }
            b'p' => puts(out, if hour < 12 { "AM" } else { "PM" }),
            b'j' => {
                const CUM: [u32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
                let mut doy = CUM[mi] + day;
                let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
                if leap && month > 2 {
                    doy += 1;
                }
                let b = [b'0' + ((doy / 100) % 10) as u8,
                         b'0' + ((doy / 10) % 10) as u8,
                         b'0' + (doy % 10) as u8];
                out.write(&b);
            }
            b'Z' => puts(out, "UTC"),
            b'z' => puts(out, "+0000"),
            _ => {
                out.write(b"%");
                out.write(&[c]);
            }
        }
    }
}

fn emit_header_line(o: &Opts, title: &[u8], page: u64, out: &mut dyn Sink) {
    let mut date = [0u8; 512];
    let dfmt: &[u8] = o.date_fmt.unwrap_or(b"%Y-%m-%d %H:%M");
    /* Format into a temporary sink to keep format_date reusable. */
    struct ArrSink<'a> { buf: &'a mut [u8], n: usize }
    impl<'a> Sink for ArrSink<'a> {
        fn write(&mut self, data: &[u8]) {
            let take = (self.buf.len() - self.n).min(data.len());
            self.buf[self.n..self.n + take].copy_from_slice(&data[..take]);
            self.n += take;
        }
    }
    let mut asink = ArrSink { buf: &mut date, n: 0 };
    format_date(dfmt, &mut asink);
    let date_len = asink.n;
    let hdr = title;
    let mut pbuf = [0u8; 40];
    let page_len = {
        let p = &mut pbuf[..];
        let mut n = 0usize;
        for &c in b"Page " {
            p[n] = c;
            n += 1;
        }
        let mut digits = [0u8; 20];
        let mut dn = 0usize;
        let mut v = page;
        if v == 0 {
            digits[0] = b'0';
            dn = 1;
        } else {
            while v > 0 {
                digits[dn] = b'0' + (v % 10) as u8;
                v /= 10;
                dn += 1;
            }
        }
        while dn > 0 {
            dn -= 1;
            p[n] = digits[dn];
            n += 1;
        }
        n
    };
    let w = o.width;
    for _ in 0..o.indent {
        out.write(b" ");
    }
    out.write(&date[..date_len]);
    let mut cursor = date_len;
    let page_start = if w >= page_len { w - page_len } else { 0 };
    if !hdr.is_empty() {
        let sum = date_len + page_start;
        let desired = if sum > hdr.len() { (sum - hdr.len()) / 2 } else { 0 };
        let pos = if cursor > 0 && desired <= cursor { cursor + 1 } else { desired };
        let mut sp = cursor;
        while sp < pos {
            out.write(b" ");
            sp += 1;
        }
        out.write(hdr);
        cursor = pos + hdr.len();
    }
    let desired_p = page_start;
    let mut ppos = desired_p;
    if cursor > 0 && ppos <= cursor {
        ppos = cursor + 1;
    }
    let mut sp = cursor;
    while sp < ppos {
        out.write(b" ");
        sp += 1;
    }
    out.write(&pbuf[..page_len]);
}

/* ---------------------------------------------------------------------- */
/* Row writer with tab-compressed column padding                           */

struct Row<'a> {
    out: &'a mut dyn Sink,
    indent: usize,
    pos: usize,
    started: bool,
}

impl<'a> Row<'a> {
    fn new(out: &'a mut dyn Sink, indent: usize) -> Row<'a> {
        Row { out, indent, pos: 0, started: false }
    }

    fn start(&mut self) {
        if !self.started {
            for _ in 0..self.indent {
                self.out.write(b" ");
            }
            self.pos = self.indent;
            self.started = true;
        }
    }

    fn write_raw(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.start();
        self.out.write(data);
        for &b in data {
            if b == b'\t' {
                self.pos = (self.pos / 8 + 1) * 8;
            } else {
                self.pos += 1;
            }
        }
    }

    fn pad_abs(&mut self, target: usize) {
        if target <= self.pos {
            return;
        }
        self.start();
        loop {
            let next = (self.pos / 8 + 1) * 8;
            if next <= target {
                self.out.write(b"\t");
                self.pos = next;
            } else {
                break;
            }
        }
        while self.pos < target {
            self.out.write(b" ");
            self.pos += 1;
        }
    }

    fn eol(&mut self) {
        self.out.write(b"\n");
    }
}

fn number_digits_tail(num: u64, digits: usize, tail: &mut [u8; 24]) -> (usize, usize) {
    let mut tmp = [0u8; 24];
    let mut dn = 0usize;
    let mut v = num;
    if v == 0 {
        tmp[0] = b'0';
        dn = 1;
    } else {
        while v > 0 {
            tmp[dn] = b'0' + (v % 10) as u8;
            v /= 10;
            dn += 1;
        }
    }
    let used = if dn > digits { digits } else { dn };
    /* Return the last `used` digits, most-significant first. */
    let mut i = 0usize;
    while i < used {
        tail[i] = tmp[used - 1 - i];
        i += 1;
    }
    (used, dn)
}

/* Single-column numbering: GNU prints literal leading spaces and a literal
 * separator (a tab stays a raw tab). */
fn write_number_single(r: &mut Row, num: u64, digits: usize, sep: u8) {
    let mut tail = [0u8; 24];
    let (used, _) = number_digits_tail(num, digits, &mut tail);
    let mut lead = digits - used;
    while lead > 0 {
        r.write_raw(b" ");
        lead -= 1;
    }
    r.write_raw(&tail[..used]);
    if sep == b'\t' {
        r.write_raw(b"\t");
    } else {
        r.write_raw(&[sep]);
    }
}

/* Columnar numbering: aligns the digit field at `base + digits`; whitespace
 * before it (including previous column padding) is tab-compressed, and a TAB
 * separator advances to the next 8-column stop relative to the column base. */
fn write_number_cols(r: &mut Row, num: u64, digits: usize, sep: u8, base: usize) {
    let mut tail = [0u8; 24];
    let (used, _) = number_digits_tail(num, digits, &mut tail);
    let lead = digits - used;
    r.pad_abs(base + lead);
    r.write_raw(&tail[..used]);
    if sep == b'\t' {
        let target = base + (digits / 8 + 1) * 8;
        r.pad_abs(target);
    } else {
        r.write_raw(&[sep]);
    }
}

/* ---------------------------------------------------------------------- */
/* Page rendering                                                          */

fn render_single_page_rows(
    start: usize,
    cnt: usize,
    total: usize,
    cols: usize,
    across: bool,
    o: &Opts,
    col_width: usize,
    out: &mut dyn Sink,
) -> (usize, usize) {
    /* Renders the rows of one page; returns (input_rows, body_lines_emitted). */
    let _ = total;
    let (rows, base, rem) = if across {
        let r = if cnt == 0 { 0 } else { (cnt + cols - 1) / cols };
        (r, 0usize, 0usize)
    } else {
        let b = cnt / cols;
        let m = cnt % cols;
        (b + if m > 0 { 1 } else { 0 }, b, m)
    };
    let mut emitted = 0usize;
    let sep: &[u8];
    let padded: bool;
    let join: bool;
    if o.join {
        sep = match o.sep_mode { SepMode::String => o.sep_str, _ => b"\t" };
        padded = false;
        join = true;
    } else {
        match o.sep_mode {
            SepMode::Default => { sep = b" "; padded = true; join = false; }
            SepMode::String => { sep = o.sep_str; padded = true; join = false; }
            SepMode::Char => {
                sep = o.sep_str;
                padded = o.width_kind != 0;
                join = false;
            }
        }
    }
    let trunc_cols = if join {
        false
    } else if cols == 1 {
        o.width_kind == 2
    } else {
        !(o.sep_mode == SepMode::Char && o.width_kind == 0)
    };
    let sep_all_spaces = !sep.is_empty() && sep.iter().all(|&c| c == b' ');
    let mut cells: [usize; MAX_COLS] = [usize::MAX; MAX_COLS];
    for r in 0..rows {
        let mut last: isize = -1;
        for j in 0..cols {
            let idx = if across {
                start + r * cols + j
            } else {
                let len_j = base + if j < rem { 1 } else { 0 };
                if r < len_j {
                    let minjr = if j < rem { j } else { rem };
                    start + j * base + minjr + r
                } else {
                    start + cnt
                }
            };
            if idx < start + cnt && idx < total {
                cells[j] = idx;
                last = j as isize;
            } else {
                cells[j] = usize::MAX;
            }
        }
        if last < 0 {
            out.write(b"\n");
            emitted += 1;
            if o.double_space {
                out.write(b"\n");
                emitted += 1;
            }
            continue;
        }
        let lastu = last as usize;
        let mut row = Row::new(&mut *out, o.indent);
        let mut base = o.indent;
        for j in 0..=lastu {
            let idx = cells[j];
            let present = idx != usize::MAX;
            if present {
                if o.numbering {
                    let num = o.first_line.wrapping_add(idx as u64);
                    if cols == 1 {
                        write_number_single(&mut row, num, o.num_digits, o.num_sep);
                    } else {
                        let nb = if padded { base } else if row.started { row.pos } else { o.indent };
                        write_number_cols(&mut row, num, o.num_digits, o.num_sep, nb);
                    }
                }
                let raw = line_bytes(idx);
                let take = if trunc_cols && raw.len() > col_width { col_width } else { raw.len() };
                row.write_raw(&raw[..take]);
            } else {
                row.start();
            }
            if j < lastu {
                if padded {
                    if sep_all_spaces {
                        row.pad_abs(base + col_width + sep.len());
                    } else {
                        row.pad_abs(base + col_width);
                        row.write_raw(sep);
                    }
                    base += col_width + sep.len();
                } else {
                    row.write_raw(sep);
                }
            }
        }
        row.eol();
        emitted += 1;
        if o.double_space && (cols == 1 || r + 1 < rows) {
            out.write(b"\n");
            emitted += 1;
        }
    }
    (rows, emitted)
}

fn render_single_stream(
    n: usize,
    title: &[u8],
    o: &Opts,
    col_width: usize,
    input_rows_cap: usize,
    rows_cap: usize,
    cols: usize,
    out: &mut dyn Sink,
) -> i32 {
    if n == 0 {
        return 0;
    }
    let capacity = input_rows_cap * cols;
    if capacity == 0 {
        return 0;
    }
    let page_count = ((n + capacity - 1) / capacity) as u64;
    if o.first_page > page_count {
        puts(out, "pr: starting page number ");
        put_u64(out, o.first_page);
        puts(out, " exceeds page count ");
        put_u64(out, page_count);
        puts(out, "\n");
        return 0;
    }
    let mut p = 1u64;
    while p <= page_count {
        if p >= o.first_page && p <= o.last_page {
            let start = ((p - 1) as usize) * capacity;
            let cnt = if n - start > capacity { capacity } else { n - start };
            if !o.omit_header {
                for _ in 0..o.indent {
                    out.write(b" ");
                }
                out.write(b"\n\n");
                emit_header_line(o, title, p, out);
                out.write(b"\n\n\n");
            }
            let (_, emitted) = render_single_page_rows(start, cnt, n, cols, o.across, o, col_width, out);
            if !o.omit_header {
                if o.form_feed {
                    out.write(b"\x0c");
                } else {
                    let mut e = emitted;
                    while e < rows_cap {
                        out.write(b"\n");
                        e += 1;
                    }
                    out.write(b"\n\n\n\n\n");
                }
            }
        }
        p += 1;
    }
    0
}

fn render_merge(
    nfiles: usize,
    o: &Opts,
    col_width: usize,
    input_rows_cap: usize,
    rows_cap: usize,
    out: &mut dyn Sink,
) -> i32 {
    let mut max_lines = 0usize;
    {
        let s = st();
        for j in 0..nfiles {
            if s.file_cnt[j] > max_lines {
                max_lines = s.file_cnt[j];
            }
        }
    }
    if max_lines == 0 {
        return 0;
    }
    let page_count = ((max_lines + input_rows_cap - 1) / input_rows_cap) as u64;
    if o.first_page > page_count {
        puts(out, "pr: starting page number ");
        put_u64(out, o.first_page);
        puts(out, " exceeds page count ");
        put_u64(out, page_count);
        puts(out, "\n");
        return 0;
    }
    let sep: &[u8];
    let padded: bool;
    let join: bool;
    if o.join {
        sep = match o.sep_mode { SepMode::String => o.sep_str, _ => b"\t" };
        padded = false;
        join = true;
    } else {
        match o.sep_mode {
            SepMode::Default => { sep = b" "; padded = true; join = false; }
            SepMode::String => { sep = o.sep_str; padded = true; join = false; }
            SepMode::Char => {
                sep = o.sep_str;
                padded = o.width_kind != 0;
                join = false;
            }
        }
    }
    let sep_all_spaces = !sep.is_empty() && sep.iter().all(|&c| c == b' ');
    let trunc_cols = if join {
        false
    } else if nfiles == 1 {
        o.width_kind == 2
    } else {
        !(o.sep_mode == SepMode::Char && o.width_kind == 0)
    };
    let mut p = 1u64;
    while p <= page_count {
        if p >= o.first_page && p <= o.last_page {
            let mut rows = input_rows_cap;
            let base_local = ((p - 1) as usize) * input_rows_cap;
            {
                let s = st();
                let mut max_rem = 0usize;
                for j in 0..nfiles {
                    let rem = s.file_cnt[j].saturating_sub(base_local);
                    if rem > max_rem {
                        max_rem = rem;
                    }
                }
                if max_rem < rows {
                    rows = max_rem;
                }
            }
            if !o.omit_header {
                for _ in 0..o.indent {
                    out.write(b" ");
                }
                out.write(b"\n\n");
                let title: &[u8] = match o.header {
                    Some(h) => h,
                    None => b"",
                };
                emit_header_line(o, title, p, out);
                out.write(b"\n\n\n");
            }
            let mut emitted = 0usize;
            let mut r = 0usize;
            while r < rows {
                let mut row = Row::new(&mut *out, o.indent);
                let mut base = o.indent;
                for j in 0..nfiles {
                    let (present, idx) = {
                        let s = st();
                        let local = base_local + r;
                        if local < s.file_cnt[j] {
                            (true, s.file_first[j] + local)
                        } else {
                            (false, 0usize)
                        }
                    };
                    if present {
                        if o.numbering && j == 0 {
                            let num = o.first_line.wrapping_add(r as u64);
                            if nfiles == 1 {
                                write_number_single(&mut row, num, o.num_digits, o.num_sep);
                            } else {
                                let nb = if padded { base } else if row.started { row.pos } else { o.indent };
                                write_number_cols(&mut row, num, o.num_digits, o.num_sep, nb);
                            }
                        }
                        let raw = line_bytes(idx);
                        let take = if trunc_cols && raw.len() > col_width { col_width } else { raw.len() };
                        row.write_raw(&raw[..take]);
                    } else {
                        row.start();
                    }
                    if j + 1 < nfiles {
                        if padded {
                            if sep_all_spaces {
                                row.pad_abs(base + col_width + sep.len());
                            } else {
                                row.pad_abs(base + col_width);
                                row.write_raw(sep);
                            }
                            base += col_width + sep.len();
                        } else {
                            row.write_raw(sep);
                        }
                    }
                }
                row.eol();
                emitted += 1;
                if o.double_space {
                    out.write(b"\n");
                    emitted += 1;
                }
                r += 1;
            }
            if !o.omit_header {
                if o.form_feed {
                    out.write(b"\x0c");
                } else {
                    let mut e = emitted;
                    while e < rows_cap {
                        out.write(b"\n");
                        e += 1;
                    }
                    out.write(b"\n\n\n\n\n");
                }
            }
        }
        p += 1;
    }
    0
}

/* ---------------------------------------------------------------------- */

pub(super) fn cmd_pr(
    shell: &mut Shell,
    cmd: &Cmd,
    stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> i32 {
    let mut o = Opts::new();
    let mut files: [&[u8]; MAX_ARGS] = [b""; MAX_ARGS];
    let mut nfiles = 0usize;
    let mut stop = false;
    let mut i = 1usize;
    while i < cmd.argc {
        let a = cmd.argv[i];
        if !stop {
            if a == b"--" {
                stop = true;
                i += 1;
                continue;
            }
            if a.len() > 1 && a[0] == b'+' && a[1] != b'-' {
                let mut d_end = 1usize;
                while d_end < a.len() && a[d_end].is_ascii_digit() {
                    d_end += 1;
                }
                if d_end == 1 {
                    puts(out, "pr: invalid + argument '");
                    putb(out, &a[1..]);
                    puts(out, "'\n");
                    return 1;
                }
                let first_v = parse_u64(&a[1..d_end]).unwrap_or(0);
                let mut is_pages = false;
                let fp = first_v;
                let mut lp = u64::MAX;
                if d_end == a.len() {
                    if first_v >= 1 {
                        is_pages = true;
                    }
                } else if a[d_end] == b':' {
                    let rest = &a[d_end + 1..];
                    if rest.is_empty() || !rest.iter().all(|c| c.is_ascii_digit()) {
                        puts(out, "pr: invalid + argument '");
                        putb(out, &a[1..]);
                        puts(out, "'\n");
                        return 1;
                    }
                    let last_v = parse_u64(rest).unwrap_or(0);
                    if first_v >= 1 && last_v >= first_v {
                        is_pages = true;
                        lp = last_v;
                    }
                }
                if is_pages {
                    o.first_page = fp;
                    o.last_page = lp;
                } else {
                    /* Not a page range: GNU treats it as a file operand. */
                    if nfiles < MAX_ARGS {
                        files[nfiles] = a;
                        nfiles += 1;
                    }
                }
                i += 1;
                continue;
            }
            if a.len() > 2 && a[0] == b'-' && a[1] == b'-' {
                /* --option: required args without '=' consume next token. */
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
                let name = match eq { Some(k) => &body[..k], None => body };
                let needs_next = eq.is_none()
                    && matches!(name, b"pages" | b"columns" | b"date-format" | b"header"
                        | b"length" | b"first-line-number" | b"indent" | b"width" | b"page-width");
                if needs_next {
                    if i + 1 >= cmd.argc {
                        puts(out, "pr: option '--");
                        putb(out, name);
                        puts(out, "' requires an argument\n");
                        out.write(PR_TRY);
                        return 1;
                    }
                    let val = cmd.argv[i + 1];
                    match name {
                        b"pages" => match parse_pages(val) {
                            Some((fp, lp)) => { o.first_page = fp; o.last_page = lp; }
                            None => {
                                puts(out, "pr: invalid --pages argument '");
                                putb(out, val);
                                puts(out, "'\n");
                                return 1;
                            }
                        },
                        b"columns" => match parse_u64(val) {
                            Some(v) if v >= 1 && v as usize <= MAX_COLS => {
                                o.cols = v as usize;
                                o.cols_explicit = true;
                            }
                            _ => return cols_error(val, out),
                        },
                        b"date-format" => o.date_fmt = Some(val),
                        b"header" => o.header = Some(val),
                        b"length" => if let Some(rc) = required_value(b'l', val, &mut o, out) { return rc; },
                        b"first-line-number" => if let Some(rc) = required_value(b'N', val, &mut o, out) { return rc; },
                        b"indent" => if let Some(rc) = required_value(b'o', val, &mut o, out) { return rc; },
                        b"width" => if let Some(rc) = required_value(b'w', val, &mut o, out) { return rc; },
                        b"page-width" => if let Some(rc) = required_value(b'W', val, &mut o, out) { return rc; },
                        _ => {}
                    }
                    i += 2;
                    continue;
                }
                match long_opt(a, &mut o, out) {
                    Parsed::Ok => {}
                    Parsed::Exit(rc) => return rc,
                }
                i += 1;
                continue;
            }
            if a.len() > 1 && a[0] == b'-' && a != b"-" {
                /* Numeric -COLUMN option when the whole token is digits. */
                let mut all_digits = true;
                let mut k = 1usize;
                while k < a.len() {
                    if !a[k].is_ascii_digit() {
                        all_digits = false;
                        break;
                    }
                    k += 1;
                }
                if all_digits {
                    match parse_u64(&a[1..]) {
                        Some(v) if v >= 1 && v as usize <= MAX_COLS => {
                            o.cols = v as usize;
                            o.cols_explicit = true;
                        }
                        _ => return cols_error(&a[1..], out),
                    }
                    i += 1;
                    continue;
                }
                let mut j = 1usize;
                while j < a.len() {
                    let c = a[j];
                    j += 1;
                    let takes_req = matches!(c, b'D' | b'h' | b'l' | b'N' | b'o' | b'w' | b'W');
                    let takes_opt = matches!(c, b'n' | b's' | b'S' | b'e' | b'i');
                    let arg: &[u8];
                    if takes_req || takes_opt {
                        if j < a.len() {
                            arg = &a[j..];
                            j = a.len();
                        } else if takes_req {
                            if i + 1 >= cmd.argc {
                                puts(out, "pr: option requires an argument -- '");
                                out.write(&[c]);
                                puts(out, "'\n");
                                out.write(PR_TRY);
                                return 1;
                            }
                            i += 1;
                            arg = cmd.argv[i];
                        } else {
                            arg = b"";
                        }
                    } else {
                        arg = b"";
                    }
                    match short_opt(c, arg, &mut o, out) {
                        None => {}
                        Some(Parsed::Exit(rc)) => return rc,
                        Some(Parsed::Ok) => {}
                    }
                }
                i += 1;
                continue;
            }
        }
        if nfiles < MAX_ARGS {
            files[nfiles] = a;
            nfiles += 1;
        }
        i += 1;
    }

    if o.merge {
        if o.cols_explicit {
            puts(out, "pr: cannot specify number of columns when printing in parallel\n");
            return 1;
        }
        o.cols = if nfiles > 0 { nfiles } else { 1 };
        if o.cols > MAX_COLS {
            puts(out, "pr: too many files for parallel printing\n");
            return 1;
        }
    }
    if o.page_len <= 10 {
        o.omit_header = true;
    }

    /* Validate computed column width before reading any file, like GNU. */
    let cols = o.cols;
    let sep_len: usize = if o.join {
        0
    } else {
        match o.sep_mode {
            SepMode::Default => 1,
            SepMode::Char => o.sep_str.len(),
            SepMode::String => o.sep_str.len(),
        }
    };
    let col_width: usize = if cols <= 1 {
        o.width
    } else if o.join {
        o.width
    } else if o.sep_mode == SepMode::Char && o.width_kind == 0 {
        /* -s without an explicit width: no padding and no truncation. */
        o.width
    } else {
        let need = (cols - 1).saturating_mul(sep_len);
        if o.width < need + cols {
            puts(out, "pr: page width too narrow\n");
            return 1;
        }
        (o.width - need) / cols
    };

    let rows_cap = if o.omit_header { o.page_len } else { o.page_len - 10 };
    let input_rows_cap = if o.double_space {
        let r = rows_cap / 2;
        if r == 0 { 1 } else { r }
    } else {
        rows_cap
    };

    let mut rc = 0i32;
    if o.merge {
        reset_lines();
        let count = if nfiles == 0 { 1 } else { nfiles };
        let mut loaded = 0usize;
        let mut k = 0usize;
        while k < count {
            let name: Option<&[u8]> = if nfiles == 0 { None } else { Some(files[k]) };
            let before = st().nlines;
            match load_stream(shell, name, stdin, out, !o.no_file_warnings) {
                Loaded::Ok => {
                    let after = st().nlines;
                    st().file_first[loaded] = before;
                    st().file_cnt[loaded] = after - before;
                    loaded += 1;
                }
                Loaded::Err(e) => {
                    rc = e;
                    if o.no_file_warnings {
                        /* still continue with remaining files */
                    }
                }
            }
            k += 1;
        }
        if loaded > 0 {
            render_merge(loaded, &o, col_width, input_rows_cap, rows_cap, out);
        }
        return rc;
    }

    let count = if nfiles == 0 { 1 } else { nfiles };
    let mut k = 0usize;
    while k < count {
        reset_lines();
        let name: Option<&[u8]> = if nfiles == 0 { None } else { Some(files[k]) };
        match load_stream(shell, name, stdin, out, !o.no_file_warnings) {
            Loaded::Ok => {
                let n = st().nlines;
                let title: &[u8] = match o.header {
                    Some(h) => h,
                    None => match name {
                        Some(x) if x != b"-" => x,
                        _ => b"",
                    },
                };
                let r = render_single_stream(n, title, &o, col_width, input_rows_cap, rows_cap, cols, out);
                if r != 0 {
                    rc = r;
                }
            }
            Loaded::Err(e) => {
                rc = e;
            }
        }
        k += 1;
    }
    rc
}