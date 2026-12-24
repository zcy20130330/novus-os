//! `shuf`: print a random permutation of input lines.
//!
//! Scripts use `shuf` to pick random entries (`shuf -n 1 -e a b c`), shuffle
//! files, or sample a numeric range (`shuf -i 1-10 -n 3`). This implementation
//! buffers input in a fixed 64 KiB arena (up to 4096 lines, no heap) and
//! performs a Fisher-Yates shuffle with a xorshift64* generator. It supports
//! `-e/--echo`, `-i/--input-range=LO-HI`, `-n/--head-count=COUNT`,
//! `-z/--zero-terminated`, `--random-source=FILE`, `--help` and `--version`.

use core::cell::UnsafeCell;
use super::{to_str, Cmd, Sink, Shell, Stdin, MAX_ARGS, PATH_MAX};
use crate::fs;
use crate::sys;

const SHUF_HELP: &str =
    "Usage: shuf [OPTION]... [FILE]\n  or:  shuf -e [OPTION]... [ARG]...\n  or:  shuf -i LO-HI [OPTION]...\nWrite a random permutation of the input lines to standard output.\n\n  -e, --echo                treat each ARG as an input line\n  -i, --input-range=LO-HI   treat each number LO through HI as an input line\n  -n, --head-count=COUNT    output at most COUNT lines\n  -z, --zero-terminated     line delimiter is NUL, not newline\n      --random-source=FILE  get random bytes from FILE\n      --help                display this help and exit\n      --version             output version information and exit\n";

const DATA_CAP: usize = 64 * 1024;
const LINES_CAP: usize = 4096;

struct Arena {
    data: UnsafeCell<[u8; DATA_CAP]>,
    starts: UnsafeCell<[u32; LINES_CAP]>,
    lens: UnsafeCell<[u32; LINES_CAP]>,
}

unsafe impl Sync for Arena {}

static ARENA: Arena = Arena {
    data: UnsafeCell::new([0u8; DATA_CAP]),
    starts: UnsafeCell::new([0u32; LINES_CAP]),
    lens: UnsafeCell::new([0u32; LINES_CAP]),
};

fn puts(out: &mut dyn Sink, s: &str) {
    out.write(s.as_bytes());
}

fn putb(out: &mut dyn Sink, b: &[u8]) {
    out.write(b);
}

fn diag(out: &mut dyn Sink, name: &[u8], msg: &str) {
    puts(out, "shuf: ");
    putb(out, name);
    puts(out, ": ");
    puts(out, msg);
    puts(out, "\n");
}

fn try_help(out: &mut dyn Sink) {
    puts(out, "Try 'shuf --help' for more information.\n");
}

struct Buf {
    data: *mut [u8; DATA_CAP],
    starts: *mut [u32; LINES_CAP],
    lens: *mut [u32; LINES_CAP],
    used: usize,
    n: usize,
}

impl Buf {
    fn new() -> Buf {
        Buf {
            data: ARENA.data.get(),
            starts: ARENA.starts.get(),
            lens: ARENA.lens.get(),
            used: 0,
            n: 0,
        }
    }

    fn push_line(&mut self, bytes: &[u8]) -> bool {
        if self.n >= LINES_CAP || self.used + bytes.len() > DATA_CAP {
            return false;
        }
        unsafe {
            let d = &mut *self.data;
            let s = &mut *self.starts;
            let l = &mut *self.lens;
            let mut i = 0usize;
            while i < bytes.len() {
                d[self.used + i] = bytes[i];
                i += 1;
            }
            s[self.n] = self.used as u32;
            l[self.n] = bytes.len() as u32;
        }
        self.used += bytes.len();
        self.n += 1;
        true
    }

    /* Append raw bytes into the arena as a partial line; caller finalizes on
     * the delimiter. Returns false when the arena is full. */
    fn feed(&mut self, bytes: &[u8], cur_start: &mut usize) -> bool {
        if self.used + bytes.len() > DATA_CAP {
            return false;
        }
        unsafe {
            let d = &mut *self.data;
            let mut i = 0usize;
            while i < bytes.len() {
                d[self.used + i] = bytes[i];
                i += 1;
            }
        }
        self.used += bytes.len();
        let _ = cur_start;
        true
    }

    fn finish_line(&mut self, cur_start: &mut usize) -> bool {
        if self.n >= LINES_CAP {
            return false;
        }
        unsafe {
            let s = &mut *self.starts;
            let l = &mut *self.lens;
            s[self.n] = *cur_start as u32;
            l[self.n] = (self.used - *cur_start) as u32;
        }
        self.n += 1;
        *cur_start = self.used;
        true
    }

    fn line(&self, idx: usize) -> &[u8] {
        unsafe {
            let d = &*self.data;
            let s = &*self.starts;
            let l = &*self.lens;
            &d[s[idx] as usize..(s[idx] as usize + l[idx] as usize)]
        }
    }

    fn swap(&mut self, a: usize, b: usize) {
        unsafe {
            let s = &mut *self.starts;
            let l = &mut *self.lens;
            let ts = s[a]; s[a] = s[b]; s[b] = ts;
            let tl = l[a]; l[a] = l[b]; l[b] = tl;
        }
    }
}

fn parse_u64(s: &[u8]) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &c in s {
        if c < b'0' || c > b'9' {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((c - b'0') as u64)?;
    }
    Some(v)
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

fn read_stream(mut feed_byte: impl FnMut(u8) -> bool, fd: Option<u64>, stdin: &mut Stdin) -> bool {
    let mut buf = [0u8; fs::IO_MAX];
    loop {
        let r = match fd {
            Some(f) => {
                let x = fs::read(f, &mut buf);
                if x < 0 { return false; }
                x as usize
            }
            None => stdin.read(&mut buf),
        };
        if r == 0 {
            return true;
        }
        let mut i = 0usize;
        while i < r {
            if !feed_byte(buf[i]) {
                return false;
            }
            i += 1;
        }
    }
}

fn feed_delim(b: &mut Buf, delim: u8, cur_start: &mut usize, c: u8) -> bool {
    if c == delim {
        if !b.finish_line(cur_start) {
            return false;
        }
    } else if !b.feed(&[c], cur_start) {
        return false;
    }
    true
}

fn next_rand(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    *state = x;
    x.wrapping_mul(0x2545_f491_4f6c_dd1d)
}

fn load_seed_file(shell: &Shell, name: &[u8], out: &mut dyn Sink, state: &mut u64) -> bool {
    let fd = match open_input(shell, name, out) {
        Some(f) => f,
        None => return false,
    };
    let mut buf = [0u8; 64];
    let mut got = 0usize;
    loop {
        let r = fs::read(fd, &mut buf[got..]);
        if r <= 0 {
            break;
        }
        got += r as usize;
        if got >= buf.len() {
            break;
        }
    }
    fs::close(fd);
    if got == 0 {
        return true;
    }
    let mut s = *state;
    let mut i = 0usize;
    while i < got {
        s ^= (buf[i] as u64).wrapping_add(0x9e37_79b9_7f4a_7c15);
        s = s.rotate_left(7).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        i += 1;
    }
    *state = s;
    true
}

pub(super) fn cmd_shuf(
    shell: &mut Shell,
    cmd: &Cmd,
    stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> i32 {
    let mut echo = false;
    let mut range: Option<(u64, u64)> = None;
    let mut count: Option<u64> = None;
    let mut zero = false;
    let mut seed_name: Option<&[u8]> = None;
    let mut ops = [0usize; MAX_ARGS];
    let mut nops = 0usize;
    let mut repeat = false;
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
            if body == b"help" {
                puts(out, SHUF_HELP);
                return 0;
            }
            if body == b"version" {
                puts(out, "shuf (Novus OS nsh) 1.0\n");
                return 0;
            }
            if body == b"echo" {
                echo = true;
            } else if body == b"zero-terminated" {
                zero = true;
            } else if body == b"repeat" {
                repeat = true;
            } else if body == b"head-count" {
                if i + 1 >= cmd.argc {
                    puts(out, "shuf: option '--head-count' requires an argument\n");
                    try_help(out);
                    return 1;
                }
                i += 1;
                match parse_u64(cmd.argv[i]) {
                    Some(v) => count = Some(v),
                    None => {
                        puts(out, "shuf: invalid line count: '");
                        putb(out, cmd.argv[i]);
                        puts(out, "'\n");
                        return 1;
                    }
                }
            } else if body.starts_with(b"head-count=") {
                match parse_u64(&body[11..]) {
                    Some(v) => count = Some(v),
                    None => {
                        puts(out, "shuf: invalid line count: '");
                        putb(out, &body[11..]);
                        puts(out, "'\n");
                        return 1;
                    }
                }
            } else if body == b"input-range" {
                if i + 1 >= cmd.argc {
                    puts(out, "shuf: option '--input-range' requires an argument\n");
                    try_help(out);
                    return 1;
                }
                i += 1;
                match parse_range(cmd.argv[i]) {
                    Some(r) => range = Some(r),
                    None => {
                        puts(out, "shuf: invalid input range: '");
                        putb(out, cmd.argv[i]);
                        puts(out, "'\n");
                        return 1;
                    }
                }
            } else if body.starts_with(b"input-range=") {
                match parse_range(&body[12..]) {
                    Some(r) => range = Some(r),
                    None => {
                        puts(out, "shuf: invalid input range: '");
                        putb(out, &body[12..]);
                        puts(out, "'\n");
                        return 1;
                    }
                }
            } else if body == b"random-source" {
                if i + 1 >= cmd.argc {
                    puts(out, "shuf: option '--random-source' requires an argument\n");
                    try_help(out);
                    return 1;
                }
                i += 1;
                seed_name = Some(cmd.argv[i]);
            } else if body.starts_with(b"random-source=") {
                seed_name = Some(&body[14..]);
            } else {
                puts(out, "shuf: unrecognized option '");
                putb(out, a);
                puts(out, "'\n");
                try_help(out);
                return 1;
            }
            i += 1;
            continue;
        }
        if !only_operands && a.len() >= 2 && a[0] == b'-' {
            let mut k = 1usize;
            let mut consumed = false;
            while k < a.len() {
                let c = a[k];
                match c {
                    b'e' => echo = true,
                    b'z' => zero = true,
                    b'r' => repeat = true,
                    b'n' | b'i' => {
                        let val: &[u8] = if k + 1 < a.len() {
                            &a[k + 1..]
                        } else if i + 1 < cmd.argc {
                            consumed = true;
                            cmd.argv[i + 1]
                        } else {
                            puts(out, "shuf: option requires an argument -- '");
                            out.write(&[c]);
                            puts(out, "'\n");
                            try_help(out);
                            return 1;
                        };
                        if c == b'n' {
                            match parse_u64(val) {
                                Some(v) => count = Some(v),
                                None => {
                                    puts(out, "shuf: invalid line count: '");
                                    putb(out, val);
                                    puts(out, "'\n");
                                    return 1;
                                }
                            }
                        } else {
                            match parse_range(val) {
                                Some(r) => range = Some(r),
                                None => {
                                    puts(out, "shuf: invalid input range: '");
                                    putb(out, val);
                                    puts(out, "'\n");
                                    return 1;
                                }
                            }
                        }
                        break;
                    }
                    _ => {
                        puts(out, "shuf: invalid option -- '");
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

    if repeat {
        if count.is_none() {
            puts(out, "shuf: --repeat requires --head-count on Novus nsh\n");
            return 1;
        }
    }
    if echo && range.is_some() {
        puts(out, "shuf: cannot combine -e with -i\n");
        return 1;
    }
    if range.is_some() && nops > 0 {
        puts(out, "shuf: cannot combine -i with file operands\n");
        return 1;
    }
    if !echo && nops > 1 {
        puts(out, "shuf: extra operand '");
        putb(out, cmd.argv[ops[1]]);
        puts(out, "'\n");
        try_help(out);
        return 1;
    }

    let delim: u8 = if zero { 0 } else { b'\n' };
    let mut b = Buf::new();

    if echo {
        let mut k = 0usize;
        while k < nops {
            if !b.push_line(cmd.argv[ops[k]]) {
                puts(out, "shuf: too much input\n");
                return 1;
            }
            k += 1;
        }
        if nops == 0 {
            return 0;
        }
    } else if let Some((lo, hi)) = range {
        let mut v = lo;
        loop {
            let mut tmp = [0u8; 20];
            let mut x = v;
            let mut p = tmp.len();
            if x == 0 {
                p -= 1;
                tmp[p] = b'0';
            }
            while x > 0 {
                p -= 1;
                tmp[p] = b'0' + (x % 10) as u8;
                x /= 10;
            }
            if !b.push_line(&tmp[p..]) {
                puts(out, "shuf: input range too large\n");
                return 1;
            }
            if v == hi {
                break;
            }
            v += 1;
        }
    } else if nops == 1 {
        let name = cmd.argv[ops[0]];
        let mut cur = 0usize;
        if name == b"-" {
            let ok = read_stream(|c| feed_delim(&mut b, delim, &mut cur, c), None, stdin);
            if !ok {
                puts(out, "shuf: read error\n");
                return 1;
            }
        } else {
            let fd = match open_input(shell, name, out) {
                Some(f) => f,
                None => return 1,
            };
            let ok = read_stream(|c| feed_delim(&mut b, delim, &mut cur, c), Some(fd), stdin);
            fs::close(fd);
            if !ok {
                diag(out, name, "read error");
                return 1;
            }
        }
        if cur < b.used {
            if !b.finish_line(&mut cur) {
                puts(out, "shuf: too much input\n");
                return 1;
            }
        }
    } else {
        let mut cur = 0usize;
        let ok = read_stream(|c| feed_delim(&mut b, delim, &mut cur, c), None, stdin);
        if !ok {
            puts(out, "shuf: too much input\n");
            return 1;
        }
        if cur < b.used {
            if !b.finish_line(&mut cur) {
                puts(out, "shuf: too much input\n");
                return 1;
            }
        }
    }

    let mut state = 0x9e37_79b9_7f4a_7c15u64 ^ sys::getpid();
    if let Some(t) = sys::localtime() {
        state ^= ((t.year as u64) << 40)
            ^ ((t.month as u64) << 32)
            ^ ((t.day as u64) << 24)
            ^ ((t.hour as u64) << 16)
            ^ ((t.minute as u64) << 8)
            ^ (t.second as u64);
    }
    if state == 0 {
        state = 0x2545_f491_4f6c_dd1d;
    }
    if let Some(name) = seed_name {
        /* A named random source fixes the starting state so the same seed
         * always yields the same permutation, independent of pid/time. */
        state = 0x9e37_79b9_7f4a_7c15;
        if !load_seed_file(shell, name, out, &mut state) {
            return 1;
        }
    }
    if state == 0 {
        state = 0x2545_f491_4f6c_dd1d;
    }

    if b.n == 0 {
        return 0;
    }
    let want = if repeat {
        match count {
            Some(c) => c as usize,
            None => b.n,
        }
    } else {
        match count {
            Some(c) => {
                if c < b.n as u64 { c as usize } else { b.n }
            }
            None => b.n,
        }
    };
    if want == 0 {
        return 0;
    }

    if repeat {
        /* With-replacement sampling: each of the COUNT outputs is an
         * independent pick, matching GNU `shuf -r -n COUNT`. */
        let mut k = 0u64;
        while k < want as u64 {
            let idx = (next_rand(&mut state) % b.n as u64) as usize;
            out.write(b.line(idx));
            out.write(&[delim]);
            k += 1;
        }
        return 0;
    }

    let mut idx = b.n - 1;
    while idx > 0 {
        let j = (next_rand(&mut state) % (idx as u64 + 1)) as usize;
        b.swap(idx, j);
        idx -= 1;
    }
    let limit = if want < b.n { want } else { b.n };
    let mut k = 0usize;
    while k < limit {
        out.write(b.line(k));
        out.write(&[delim]);
        k += 1;
    }
    0
}

fn parse_range(s: &[u8]) -> Option<(u64, u64)> {
    let mut dash = None;
    let mut i = 0usize;
    while i < s.len() {
        if s[i] == b'-' {
            if dash.is_some() {
                return None;
            }
            dash = Some(i);
        }
        i += 1;
    }
    let at = dash?;
    if at == 0 || at + 1 >= s.len() {
        return None;
    }
    let lo = parse_u64(&s[..at])?;
    let hi = parse_u64(&s[at + 1..])?;
    if lo > hi {
        return None;
    }
    Some((lo, hi))
}
