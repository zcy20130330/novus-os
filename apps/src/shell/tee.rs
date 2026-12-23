//! `tee`: copy standard input to standard output and to files.
//!
//! nsh could redirect a command's output to one file (`> f`) or into one pipe
//! (`| next`), but not both at once. `cmd | tee log` and `cmd | tee a b` failed
//! with "tee: command not found". This builtin copies the input in 4 KiB
//! chunks (fs::IO_MAX) to stdout and to every named file, opening all files
//! first so a bad operand is reported once and the other operands still get
//! their copy. `-a` appends instead of truncating.

use super::{to_str, Cmd, Sink, Shell, Stdin, MAX_ARGS, PATH_MAX};
use crate::fs;

const TEE_USAGE: &[u8] = b"usage: tee [-a] [-i] [-p] [FILE...]\n";
const MAX_OUTS: usize = MAX_ARGS;

/* GNU tee's `--output-error[=MODE]` accepts four modes and unique prefixes.
 * nsh keeps warn-and-continue write handling (there is no SIGPIPE delivery
 * policy for shell pipes), but rejects unknown/ambiguous mode names exactly
 * like GNU instead of silently accepting any string. */
fn check_output_mode(v: &[u8], out: &mut dyn Sink) -> bool {
    const MODES: [&[u8]; 4] = [b"warn", b"warn-nopipe", b"exit", b"exit-nopipe"];
    let mut exact = false;
    let mut matches = 0usize;
    let mut k = 0usize;
    while k < MODES.len() {
        let m = MODES[k];
        if v == m {
            exact = true;
            matches = 1;
            break;
        }
        if v.len() <= m.len() && &m[..v.len()] == v {
            matches += 1;
        }
        k += 1;
    }
    if exact || matches == 1 {
        return true;
    }
    if matches > 1 {
        puts(out, "tee: ambiguous argument '");
    } else {
        puts(out, "tee: invalid argument '");
    }
    putb(out, v);
    puts(out, "' for '--output-error'\nValid arguments are:\n  - 'warn'\n  - 'warn-nopipe'\n  - 'exit'\n  - 'exit-nopipe'\nTry 'tee --help' for more information.\n");
    false
}
const CHUNK: usize = 4096;

fn puts(out: &mut dyn Sink, s: &str) {
    out.write(s.as_bytes());
}

fn putb(out: &mut dyn Sink, b: &[u8]) {
    out.write(b);
}

/* Per-operand output state. A failed open or a failed write deactivates only
 * that file; stdout and the remaining files keep receiving the stream. */
struct OutFile {
    fd: Option<u64>,
    path: [u8; PATH_MAX],
    plen: usize,
}

impl OutFile {
    fn new() -> OutFile {
        OutFile { fd: None, path: [0u8; PATH_MAX], plen: 0 }
    }

    fn close(&mut self) {
        if let Some(fd) = self.fd.take() {
            fs::close(fd);
        }
    }
}

/* Open every operand before reading the first byte, like GNU tee. If one
 * operand cannot be opened the diagnostic names it; the others are still
 * usable and the command ends with status 1. */
fn tee_open(shell: &mut Shell, arg: &[u8], append: bool, out: &mut dyn Sink,
            slot: &mut OutFile) -> bool {
    let mut abs = [0u8; PATH_MAX];
    let n = shell.abs_path(arg, &mut abs);
    if n == 0 {
        puts(out, "tee: bad path\n");
        return false;
    }
    let ap = to_str(&abs[..n]);
    match fs::stat(ap) {
        Some(st) if st.mode == fs::MODE_DIR => {
            puts(out, "tee: ");
            putb(out, arg);
            puts(out, ": is a directory\n");
            return false;
        }
        None => {
            /* Missing is expected for the usual create case; openat decides. */
        }
        Some(_) => {}
    }
    let mut flags = fs::O_WRONLY | fs::O_CREAT;
    if append {
        flags |= fs::O_APPEND;
    } else {
        flags |= fs::O_TRUNC;
    }
    let fd = match fs::openat(fs::AT_FDCWD, ap, flags) {
        Ok(fd) => fd,
        Err(_) => {
            puts(out, "tee: ");
            putb(out, arg);
            puts(out, ": cannot open\n");
            return false;
        }
    };
    if n <= slot.path.len() {
        slot.path[..n].copy_from_slice(&abs[..n]);
        slot.plen = n;
    }
    slot.fd = Some(fd);
    true
}

pub(super) fn cmd_tee(
    shell: &mut Shell,
    cmd: &Cmd,
    stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> i32 {
    let mut append = false;
    let mut files: [&[u8]; MAX_OUTS] = [b""; MAX_OUTS];
    let mut nfiles = 0usize;
    let mut i = 1usize;
    let mut only_operands = false;

    while i < cmd.argc {
        let a = cmd.argv[i];
        if !only_operands && a == b"--" {
            only_operands = true;
            i += 1;
            continue;
        }
        if !only_operands && a.len() > 2 && a[0] == b'-' && a[1] == b'-' {
            let body = &a[2..];
            let mut eq_at = None;
            let mut k = 0usize;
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
            if name == b"append" || name == b"ignore-interrupts" {
                if eq.is_some() {
                    puts(out, "tee: option '--");
                    putb(out, name);
                    puts(out, "' doesn't allow an argument\n");
                    out.write(TEE_USAGE);
                    return 2;
                }
                if name == b"append" {
                    append = true;
                }
            } else if name == b"output-error" {
                if let Some(v) = eq {
                    if !check_output_mode(v, out) {
                        return 1;
                    }
                }
            } else {
                puts(out, "tee: unrecognized option '");
                putb(out, a);
                puts(out, "'\n");
                out.write(TEE_USAGE);
                return 2;
            }
            i += 1;
            continue;
        }
        if !only_operands && a.len() >= 2 && a[0] == b'-' {
            let mut j = 1usize;
            while j < a.len() {
                match a[j] {
                    b'a' => append = true,
                    b'i' | b'p' => {}
                    ch => {
                        puts(out, "tee: invalid option -- '");
                        out.write(&[ch]);
                        puts(out, "'\n");
                        out.write(TEE_USAGE);
                        return 2;
                    }
                }
                j += 1;
            }
            i += 1;
            continue;
        }
        if nfiles >= files.len() {
            puts(out, "tee: too many files\n");
            return 1;
        }
        files[nfiles] = a;
        nfiles += 1;
        i += 1;
    }

    let mut slots: [OutFile; MAX_OUTS] = core::array::from_fn(|_| OutFile::new());
    let mut status = 0;
    let mut k = 0usize;
    while k < nfiles {
        if !tee_open(shell, files[k], append, out, &mut slots[k]) {
            status = 1;
        }
        k += 1;
    }

    let mut buf = [0u8; CHUNK];
    loop {
        let n = stdin.read(&mut buf);
        if n == 0 {
            break;
        }
        let data = &buf[..n];
        out.write(data);
        let mut w = 0usize;
        while w < nfiles {
            if let Some(fd) = slots[w].fd {
                if !fs::write_all(fd, data) {
                    puts(out, "tee: ");
                    putb(out, &slots[w].path[..slots[w].plen]);
                    puts(out, ": write error\n");
                    status = 1;
                    slots[w].close();
                }
            }
            w += 1;
        }
    }

    let mut k = 0usize;
    while k < nfiles {
        slots[k].close();
        k += 1;
    }
    status
}
