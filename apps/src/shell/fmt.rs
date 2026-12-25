//! `fmt`: simple paragraph reflow for text files.
//!
//! Reads lines from FILE operands (or standard input), joins consecutive
//! non-blank lines of the same indentation into paragraphs, and wraps words
//! greedily at the requested width (default 75).  Supports `-w/--width`,
//! `-s/--split-only`, `-u/--uniform-spacing`, `-p/--prefix=STRING`, the
//! abbreviated `-WIDTH` form, `--help` and `--version`.  Buffers live in a
//! fixed 64 KiB paragraph arena and a 4 KiB line buffer (no heap).

use core::cell::UnsafeCell;
use super::{to_str, Cmd, Sink, Shell, Stdin, MAX_ARGS, PATH_MAX};
use crate::fs;

const FMT_HELP: &str =
    "Usage: fmt [-WIDTH] [OPTION]... [FILE]...\nReformat each paragraph in the FILE(s), writing to standard output.\nThe option -WIDTH is an abbreviated form of --width=DIGITS.\n\nWith no FILE, or when FILE is -, read standard input.\n\n  -s, --split-only          split long lines, but do not refill\n  -u, --uniform-spacing     one space between words, two after sentences\n  -w, --width=WIDTH         maximum line width (default of 75 columns)\n  -p, --prefix=STRING       reformat only lines beginning with STRING,\n                              reattaching the prefix to reformatted lines\n      --help                display this help and exit\n      --version             output version information and exit\n";

const PARA_CAP: usize = 64 * 1024;
const LINE_CAP: usize = 4096;
const INDENT_CAP: usize = 64;

struct Buffers {
    para: [u8; PARA_CAP],
    line: [u8; LINE_CAP],
    line2: [u8; LINE_CAP],
    indent: [u8; INDENT_CAP],
    pindent: [u8; INDENT_CAP],
}

unsafe impl Sync for Buffers {}

struct BuffersCell(UnsafeCell<Buffers>);
unsafe impl Sync for BuffersCell {}

static BUFS: BuffersCell = BuffersCell(UnsafeCell::new(Buffers {
    para: [0u8; PARA_CAP],
    line: [0u8; LINE_CAP],
    line2: [0u8; LINE_CAP],
    indent: [0u8; INDENT_CAP],
    pindent: [0u8; INDENT_CAP],
}));

struct State {
    para_len: usize,
    para_indent_len: usize,
    have_para: bool,
    line_len: usize,
    indent_len: usize,
}

struct StateCell(UnsafeCell<State>);
unsafe impl Sync for StateCell {}

static ST: StateCell = StateCell(UnsafeCell::new(State {
    para_len: 0,
    para_indent_len: 0,
    have_para: false,
    line_len: 0,
    indent_len: 0,
}));

fn st() -> &'static mut State {
    unsafe { &mut *ST.0.get() }
}

fn bufs() -> &'static mut Buffers {
    unsafe { &mut *BUFS.0.get() }
}

fn puts(out: &mut dyn Sink, s: &str) {
    out.write(s.as_bytes());
}

fn putb(out: &mut dyn Sink, b: &[u8]) {
    out.write(b);
}

fn diag(out: &mut dyn Sink, name: &[u8], msg: &str) {
    puts(out, "fmt: ");
    putb(out, name);
    puts(out, ": ");
    puts(out, msg);
    puts(out, "\n");
}

fn try_help(out: &mut dyn Sink) {
    puts(out, "Try 'fmt --help' for more information.\n");
}

struct Cfg<'a> {
    width: usize,
    split_only: bool,
    uniform: bool,
    prefix: Option<&'a [u8]>,
}

fn is_ws(b: u8) -> bool {
    b == b' ' || b == b'\t' || b == b'\r' || b == 0x0b || b == 0x0c
}

/* Write `text` wrapped with a fixed indent and optional prefix.  Words longer
 * than the available width stay on a line by themselves (GNU fmt does not
 * hyphenate or break words by default). */
fn emit_wrapped(
    text: &[u8],
    indent: &[u8],
    prefix: &[u8],
    width: usize,
    out: &mut dyn Sink,
) {
    let base = indent.len() + prefix.len();
    let mut col = 0usize;
    let mut started = false;
    let mut i = 0usize;
    while i < text.len() {
        while i < text.len() && is_ws(text[i]) {
            i += 1;
        }
        if i >= text.len() {
            break;
        }
        let s = i;
        while i < text.len() && !is_ws(text[i]) {
            i += 1;
        }
        let word = &text[s..i];
        if !started {
            out.write(prefix);
            out.write(indent);
            out.write(word);
            col = base + word.len();
            started = true;
        } else if col + 1 + word.len() <= width {
            out.write(b" ");
            out.write(word);
            col += 1 + word.len();
        } else {
            out.write(b"\n");
            out.write(prefix);
            out.write(indent);
            out.write(word);
            col = base + word.len();
        }
    }
    if started {
        out.write(b"\n");
    }
}

fn flush_para(cfg: &Cfg, out: &mut dyn Sink) {
    let state = st();
    if !state.have_para {
        return;
    }
    let b = bufs();
    let indent_len = state.para_indent_len;
    /* Copy paragraph indent to a small local slice before touching the sink. */
    let mut ind = [0u8; INDENT_CAP];
    let mut k = 0usize;
    while k < indent_len {
        ind[k] = b.pindent[k];
        k += 1;
    }
    let prefix: &[u8] = cfg.prefix.unwrap_or(b"");
    emit_wrapped(&b.para[..state.para_len], &ind[..indent_len], prefix, cfg.width, out);
    state.have_para = false;
    state.para_len = 0;
    state.para_indent_len = 0;
}

fn para_append(content: &[u8], state: &mut State) -> bool {
    let b = bufs();
    if state.para_len > 0 {
        if state.para_len + 1 >= PARA_CAP {
            return false;
        }
        b.para[state.para_len] = b' ';
        state.para_len += 1;
    }
    if state.para_len + content.len() >= PARA_CAP {
        return false;
    }
    let mut k = 0usize;
    while k < content.len() {
        b.para[state.para_len + k] = content[k];
        k += 1;
    }
    state.para_len += content.len();
    true
}

fn handle_line(line: &[u8], cfg: &Cfg, out: &mut dyn Sink) -> bool {
    let state = st();
    /* Prefix mode: only matching lines are reflowed; everything else passes
     * through unchanged and terminates the current paragraph. */
    if let Some(pfx) = cfg.prefix {
        if line.len() >= pfx.len() && &line[..pfx.len()] == pfx {
            let rest = &line[pfx.len()..];
            let mut all = true;
            let mut i = 0usize;
            while i < rest.len() {
                if !is_ws(rest[i]) {
                    all = false;
                    break;
                }
                i += 1;
            }
            if all {
                flush_para(cfg, out);
                out.write(line);
                out.write(b"\n");
                return true;
            }
            let mut n = 0usize;
            while n < rest.len() && (rest[n] == b' ' || rest[n] == b'\t') {
                n += 1;
            }
            let keep = if n > INDENT_CAP { INDENT_CAP } else { n };
            let mut ind = [0u8; INDENT_CAP];
            let mut k = 0usize;
            while k < keep {
                ind[k] = rest[k];
                k += 1;
            }
            if state.have_para {
                let mut same = state.para_indent_len == keep;
                if same {
                    let b = bufs();
                    let mut j = 0usize;
                    while j < keep {
                        if b.pindent[j] != ind[j] { same = false; break; }
                        j += 1;
                    }
                }
                if !same {
                    flush_para(cfg, out);
                }
            }
            if !state.have_para {
                let b = bufs();
                let mut k2 = 0usize;
                while k2 < keep {
                    b.pindent[k2] = ind[k2];
                    k2 += 1;
                }
                state.para_indent_len = keep;
                state.have_para = true;
            }
            if !para_append(&rest[n..], state) {
                return false;
            }
            return true;
        }
        flush_para(cfg, out);
        out.write(line);
        out.write(b"\n");
        return true;
    }

    /* Blank line (empty or whitespace only): end paragraph, emit the line. */
    let mut blank = true;
    let mut i = 0usize;
    while i < line.len() {
        if !is_ws(line[i]) {
            blank = false;
            break;
        }
        i += 1;
    }
    if blank {
        flush_para(cfg, out);
        out.write(b"\n");
        return true;
    }

    let mut n = 0usize;
    while n < line.len() && (line[n] == b' ' || line[n] == b'\t') {
        n += 1;
    }
    let keep = if n > INDENT_CAP { INDENT_CAP } else { n };
    let mut ind = [0u8; INDENT_CAP];
    let mut k = 0usize;
    while k < keep {
        ind[k] = line[k];
        k += 1;
    }
    let content = &line[n..];
    if cfg.split_only {
        emit_wrapped(content, &ind[..keep], b"", cfg.width, out);
        return true;
    }
    if state.have_para {
        let b = bufs();
        let mut same = state.para_indent_len == keep;
        if same {
            let mut j = 0usize;
            while j < keep {
                if b.pindent[j] != ind[j] { same = false; break; }
                j += 1;
            }
        }
        if !same {
            flush_para(cfg, out);
        }
    }
    if !state.have_para {
        let b = bufs();
        let mut k2 = 0usize;
        while k2 < keep {
            b.pindent[k2] = ind[k2];
            k2 += 1;
        }
        state.para_indent_len = keep;
        state.have_para = true;
    }
    if !para_append(content, state) {
        return false;
    }
    true
}

fn feed_byte(b: u8, cfg: &Cfg, out: &mut dyn Sink) -> bool {
    let state = st();
    if b == b'\n' {
        let n = state.line_len;
        state.line_len = 0;
        let bufs = bufs();
        let mut k = 0usize;
        while k < n {
            bufs.line2[k] = bufs.line[k];
            k += 1;
        }
        return handle_line(&bufs.line2[..n], cfg, out);
    }
    if state.line_len + 1 >= LINE_CAP {
        return false;
    }
    bufs().line[state.line_len] = b;
    state.line_len += 1;
    true
}

fn process_stream(fd: Option<u64>, stdin: &mut Stdin, cfg: &Cfg, out: &mut dyn Sink) -> Result<(), &'static str> {
    let mut buf = [0u8; 4096];
    loop {
        let r = match fd {
            Some(f) => {
                let x = fs::read(f, &mut buf);
                if x < 0 {
                    return Err("read error");
                }
                x as usize
            }
            None => stdin.read(&mut buf),
        };
        if r == 0 {
            break;
        }
        let mut i = 0usize;
        while i < r {
            if !feed_byte(buf[i], cfg, out) {
                return Err("paragraph too long");
            }
            i += 1;
        }
    }
    let state = st();
    if state.line_len > 0 {
        let n = state.line_len;
        state.line_len = 0;
        let bufs = bufs();
        let mut k = 0usize;
        while k < n {
            bufs.line2[k] = bufs.line[k];
            k += 1;
        }
        if !handle_line(&bufs.line2[..n], cfg, out) {
            return Err("paragraph too long");
        }
    }
    flush_para(cfg, out);
    Ok(())
}

fn open_input(shell: &Shell, name: &[u8], out: &mut dyn Sink) -> Option<u64> {
    let mut abs = [0u8; PATH_MAX];
    let n = shell.abs_path(name, &mut abs);
    if n == 0 {
        diag(out, name, "No such file or directory");
        return None;
    }
    let ap = to_str(&abs[..n]);
    match fs::stat(ap) {
        None => { diag(out, name, "No such file or directory"); None }
        Some(st) if st.mode == fs::MODE_DIR => { diag(out, name, "Is a directory"); None }
        Some(_) => match fs::open(ap, false) {
            Some(fd) => Some(fd),
            None => { diag(out, name, "Permission denied"); None }
        },
    }
}

fn parse_num(s: &[u8]) -> Option<usize> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0usize;
    for &c in s {
        if c < b'0' || c > b'9' {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((c - b'0') as usize)?;
        if v > 1_000_000 {
            return None;
        }
    }
    Some(v)
}

pub(super) fn cmd_fmt(
    shell: &mut Shell,
    cmd: &Cmd,
    stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> i32 {
    let mut width: usize = 75;
    let mut split_only = false;
    let mut uniform = false;
    let mut prefix: Option<&[u8]> = None;
    let mut ops = [0usize; MAX_ARGS];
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
        if !only && a.len() > 1 && a[0] == b'-' {
            if a == b"--help" {
                puts(out, FMT_HELP);
                return 0;
            }
            if a == b"--version" {
                puts(out, "fmt (Novus OS nsh) 1.0\n");
                return 0;
            }
            if a.len() > 2 && a[0] == b'-' && a[1] == b'-' {
                if a == b"--split-only" {
                    split_only = true;
                } else if a == b"--uniform-spacing" {
                    uniform = true;
                } else if a.starts_with(b"--width=") {
                    match parse_num(&a[8..]) {
                        Some(v) => width = v,
                        None => {
                            puts(out, "fmt: invalid width: '");
                            putb(out, &a[8..]);
                            puts(out, "'\n");
                            return 1;
                        }
                    }
                } else if a == b"--width" {
                    if i + 1 >= cmd.argc {
                        puts(out, "fmt: option '--width' requires an argument\n");
                        try_help(out);
                        return 1;
                    }
                    i += 1;
                    match parse_num(cmd.argv[i]) {
                        Some(v) => width = v,
                        None => {
                            puts(out, "fmt: invalid width: '");
                            putb(out, cmd.argv[i]);
                            puts(out, "'\n");
                            return 1;
                        }
                    }
                } else if a.starts_with(b"--prefix=") {
                    prefix = Some(&a[9..]);
                } else if a == b"--prefix" {
                    if i + 1 >= cmd.argc {
                        puts(out, "fmt: option '--prefix' requires an argument\n");
                        try_help(out);
                        return 1;
                    }
                    i += 1;
                    prefix = Some(cmd.argv[i]);
                } else if a.starts_with(b"--goal=") {
                    if parse_num(&a[7..]).is_none() {
                        puts(out, "fmt: invalid goal: '");
                        putb(out, &a[7..]);
                        puts(out, "'\n");
                        return 1;
                    }
                } else {
                    puts(out, "fmt: unrecognized option '");
                    putb(out, a);
                    puts(out, "'\n");
                    try_help(out);
                    return 1;
                }
                i += 1;
                continue;
            }
            /* Abbreviated -WIDTH form. */
            if a.len() > 1 && a[1] >= b'0' && a[1] <= b'9' {
                match parse_num(&a[1..]) {
                    Some(v) => width = v,
                    None => {
                        puts(out, "fmt: invalid width: '");
                        putb(out, &a[1..]);
                        puts(out, "'\n");
                        return 1;
                    }
                }
                i += 1;
                continue;
            }
            let mut k = 1usize;
            let mut consumed = false;
            while k < a.len() {
                let c = a[k];
                match c {
                    b's' => split_only = true,
                    b'u' => uniform = true,
                    b'w' | b'g' | b'p' => {
                        let val: &[u8] = if k + 1 < a.len() {
                            &a[k + 1..]
                        } else if i + 1 < cmd.argc {
                            consumed = true;
                            cmd.argv[i + 1]
                        } else {
                            puts(out, "fmt: option requires an argument -- '");
                            out.write(&[c]);
                            puts(out, "'\n");
                            try_help(out);
                            return 1;
                        };
                        if c == b'p' {
                            prefix = Some(val);
                        } else {
                            match parse_num(val) {
                                Some(v) => {
                                    if c == b'w' {
                                        width = v;
                                    }
                                }
                                None => {
                                    puts(out, if c == b'w' { "fmt: invalid width: '" } else { "fmt: invalid goal: '" });
                                    putb(out, val);
                                    puts(out, "'\n");
                                    return 1;
                                }
                            }
                        }
                        break;
                    }
                    _ => {
                        puts(out, "fmt: invalid option -- '");
                        out.write(&[c]);
                        puts(out, "'\n");
                        try_help(out);
                        return 1;
                    }
                }
                k += 1;
            }
            i += 1;
            if consumed {
                i += 1;
            }
            continue;
        }
        ops[nops] = i;
        nops += 1;
        i += 1;
    }
    let _ = uniform;
    let cfg = Cfg { width, split_only, uniform, prefix };
    let state = st();
    state.para_len = 0;
    state.para_indent_len = 0;
    state.have_para = false;
    state.line_len = 0;
    state.indent_len = 0;
    /* Initialize the indent buffer lazily through the shared buffer pointer.
     * Avoid holding the mutable buffer reference across shell.abs_path(). */

    if nops == 0 {
        if let Err(msg) = process_stream(None, stdin, &cfg, out) {
            diag(out, b"-", msg);
            return 1;
        }
        return 0;
    }
    let mut rc = 0i32;
    let mut n = 0usize;
    while n < nops {
        let name = cmd.argv[ops[n]];
        if name == b"-" {
            if let Err(msg) = process_stream(None, stdin, &cfg, out) {
                diag(out, b"-", msg);
                return 1;
            }
        } else {
            let fd = match open_input(shell, name, out) {
                Some(f) => f,
                None => { rc = 1; n += 1; continue; }
            };
            let res = process_stream(Some(fd), stdin, &cfg, out);
            fs::close(fd);
            if let Err(msg) = res {
                diag(out, name, msg);
                return 1;
            }
        }
        n += 1;
    }
    rc
}
