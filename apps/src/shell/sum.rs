//! `sum`: checksum and block count for files (BSD or System V algorithm).
//!
//! Matches GNU coreutils `sum` 8.32: the default BSD algorithm rotates a
//! 16-bit checksum right by one bit and adds each byte, while `-s/--sysv`
//! sums bytes in a 32-bit accumulator and folds the carry into a 16-bit
//! checksum.  Block counts are ceiling(length / 1024) for BSD and
//! ceiling(length / 512) for System V.  BSD prints the file name only when
//! more than one operand was supplied; System V always prints the name for
//! explicit operands (including `-`).  All storage is stack/local (no heap).

use super::{to_str, Cmd, Sink, Shell, Stdin, MAX_ARGS, PATH_MAX};
use crate::fs;

const SUM_TRY: &[u8] = b"Try 'sum --help' for more information.\n";
const SUM_HELP: &[u8] =
    b"Usage: sum [OPTION]... [FILE]...\nPrint checksum and block counts for each FILE.\n\nWith no FILE, or when FILE is -, read standard input.\n\n  -r              use BSD sum algorithm, use 1K blocks\n  -s, --sysv      use System V sum algorithm, use 512 bytes blocks\n      --help      display this help and exit\n      --version   output version information and exit\n";

fn puts(out: &mut dyn Sink, s: &str) {
    out.write(s.as_bytes());
}

fn putb(out: &mut dyn Sink, b: &[u8]) {
    out.write(b);
}

fn diag(out: &mut dyn Sink, name: &[u8], msg: &str) {
    puts(out, "sum: ");
    putb(out, name);
    puts(out, ": ");
    puts(out, msg);
    puts(out, "\n");
}

fn write_uint(out: &mut dyn Sink, mut v: u64, width: usize, zero_pad: bool) {
    let mut digits = [0u8; 20];
    let mut n = 0usize;
    if v == 0 {
        digits[0] = b'0';
        n = 1;
    } else {
        while v > 0 && n < digits.len() {
            digits[n] = b'0' + (v % 10) as u8;
            v /= 10;
            n += 1;
        }
    }
    let pad = if width > n { width - n } else { 0 };
    let pad_byte = if zero_pad { b'0' } else { b' ' };
    let mut k = 0usize;
    while k < pad {
        out.write(&[pad_byte]);
        k += 1;
    }
    let mut k = n;
    while k > 0 {
        k -= 1;
        out.write(&[digits[k]]);
    }
}

fn blocks_for(bytes: u64, block: u64) -> u64 {
    if bytes == 0 {
        0
    } else {
        (bytes - 1) / block + 1
    }
}

struct SumState {
    bsd: u16,
    sysv: u32,
    bytes: u64,
}

impl SumState {
    fn new() -> SumState {
        SumState { bsd: 0, sysv: 0, bytes: 0 }
    }

    fn feed(&mut self, buf: &[u8], sysv: bool) {
        self.bytes = self.bytes.wrapping_add(buf.len() as u64);
        if sysv {
            let mut s = self.sysv;
            for &b in buf {
                s = s.wrapping_add(b as u32);
            }
            self.sysv = s;
        } else {
            let mut c = self.bsd as u32;
            for &b in buf {
                c = (c >> 1) + ((c & 1) << 15);
                c = (c + b as u32) & 0xffff;
            }
            self.bsd = c as u16;
        }
    }

    fn sysv_folded(&self) -> u32 {
        let s = self.sysv;
        let r = (s & 0xffff) + (s >> 16);
        ((r & 0xffff) + (r >> 16)) & 0xffff
    }

    fn print(&self, name: &[u8], print_name: bool, sysv: bool, out: &mut dyn Sink) {
        if sysv {
            write_uint(out, self.sysv_folded() as u64, 0, false);
            out.write(b" ");
            write_uint(out, blocks_for(self.bytes, 512), 0, false);
            if print_name {
                out.write(b" ");
                putb(out, name);
            }
            out.write(b"\n");
        } else {
            write_uint(out, self.bsd as u64, 5, true);
            out.write(b" ");
            write_uint(out, blocks_for(self.bytes, 1024), 5, false);
            if print_name {
                out.write(b" ");
                putb(out, name);
            }
            out.write(b"\n");
        }
    }
}

fn sum_stdin(st: &mut SumState, sysv: bool, stdin: &mut Stdin) -> bool {
    let mut buf = [0u8; 4096];
    loop {
        let n = stdin.read(&mut buf);
        if n == 0 {
            return true;
        }
        st.feed(&buf[..n], sysv);
    }
}

fn sum_file(
    shell: &Shell,
    name: &[u8],
    st: &mut SumState,
    sysv: bool,
    out: &mut dyn Sink,
    stdin: &mut Stdin,
) -> bool {
    if name == b"-" {
        return sum_stdin(st, sysv, stdin);
    }
    let mut abs = [0u8; PATH_MAX];
    let n = shell.abs_path(name, &mut abs);
    if n == 0 {
        diag(out, name, "No such file or directory");
        return false;
    }
    let ap = to_str(&abs[..n]);
    match fs::stat(ap) {
        None => {
            diag(out, name, "No such file or directory");
            return false;
        }
        Some(s) if s.mode == fs::MODE_DIR => {
            diag(out, name, "Is a directory");
            return false;
        }
        Some(_) => {}
    }
    let fd = match fs::open(ap, false) {
        Some(f) => f,
        None => {
            diag(out, name, "Permission denied");
            return false;
        }
    };
    let mut buf = [0u8; 4096];
    let mut ok = true;
    loop {
        let r = fs::read(fd, &mut buf);
        if r < 0 {
            diag(out, name, "Input/output error");
            ok = false;
            break;
        }
        if r == 0 {
            break;
        }
        st.feed(&buf[..r as usize], sysv);
    }
    fs::close(fd);
    ok
}

/* Match GNU getopt_long's unique-prefix handling for sum's three long
   options.  Returns: 1 sysv, 2 help, 3 version, 0 no match, -1 ambiguous. */
fn long_option(arg: &[u8]) -> i32 {
    let name = if arg.starts_with(b"--") { &arg[2..] } else { arg };
    if name.is_empty() {
        return 0;
    }
    let opts: [(&[u8], i32); 3] = [
        (b"sysv", 1),
        (b"help", 2),
        (b"version", 3),
    ];
    let mut found = 0i32;
    let mut matches = 0usize;
    for &(opt, id) in opts.iter() {
        if opt.starts_with(name) {
            found = id;
            matches += 1;
        }
    }
    if matches == 1 {
        found
    } else if matches > 1 {
        -1
    } else {
        0
    }
}

pub(super) fn cmd_sum(
    shell: &mut Shell,
    cmd: &Cmd,
    stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> i32 {
    let mut sysv = false;
    let mut operands: [&[u8]; MAX_ARGS] = [b""; MAX_ARGS];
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
            match long_option(a) {
                1 => sysv = true,
                2 => {
                    out.write(SUM_HELP);
                    return 0;
                }
                3 => {
                    puts(out, "sum (Novus OS nsh) 1.0\n");
                    return 0;
                }
                -1 => {
                    puts(out, "sum: option '");
                    putb(out, a);
                    puts(out, "' is ambiguous\n");
                    out.write(SUM_TRY);
                    return 1;
                }
                _ => {
                    puts(out, "sum: unrecognized option '");
                    putb(out, a);
                    puts(out, "'\n");
                    out.write(SUM_TRY);
                    return 1;
                }
            }
            i += 1;
            continue;
        }
        if !only && a.len() > 1 && a[0] == b'-' {
            let mut k = 1usize;
            while k < a.len() {
                match a[k] {
                    b'r' => sysv = false,
                    b's' => sysv = true,
                    c => {
                        puts(out, "sum: invalid option -- '");
                        out.write(&[c]);
                        puts(out, "'\n");
                        out.write(SUM_TRY);
                        return 1;
                    }
                }
                k += 1;
            }
            i += 1;
            continue;
        }
        if nops < MAX_ARGS {
            operands[nops] = a;
            nops += 1;
        }
        i += 1;
    }

    let mut rc = 0i32;
    if nops == 0 {
        let mut st = SumState::new();
        if !sum_stdin(&mut st, sysv, stdin) {
            rc = 1;
        } else {
            st.print(b"-", false, sysv, out);
        }
        return rc;
    }
    let print_name_bsd = nops > 1;
    for k in 0..nops {
        let name = operands[k];
        let mut st = SumState::new();
        let ok = sum_file(shell, name, &mut st, sysv, out, stdin);
        if ok {
            let print_name = if sysv { true } else { print_name_bsd };
            st.print(name, print_name, sysv, out);
        } else {
            rc = 1;
        }
    }
    rc
}
