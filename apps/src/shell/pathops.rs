//! `basename` and `dirname`: strip or split pathname components.
//!
//! Scripts use these for filenames, extensions and parent directories.  Both
//! are pure string operations: unlike the shell's own path folding they never
//! touch the file system, so they also work on paths that do not exist.
//!
//! `basename` follows GNU/POSIX rules: trailing slashes are ignored (a name
//! made only of slashes yields "/"), a suffix equal to the whole result is
//! not removed, and `-a`/`-s`/`--suffix` handle multiple names.  `dirname`
//! returns "." when there is no directory component and "/" for root/all
//! slashes.  Both support `-z`/`--zero`, `--` and `--help`/`--version`.

use super::{Cmd, Sink, Stdin, Shell};

fn puts(out: &mut dyn Sink, s: &str) {
    out.write(s.as_bytes());
}

fn putb(out: &mut dyn Sink, b: &[u8]) {
    out.write(b);
}

fn term(out: &mut dyn Sink, zero: bool) {
    out.write(&[if zero { 0 } else { b'\n' }]);
}

fn try_help(out: &mut dyn Sink, name: &str) {
    puts(out, "Try '");
    puts(out, name);
    puts(out, " --help' for more information.\n");
}

/// Byte slice of NAME with trailing slashes removed, keeping a lone "/".
fn strip_trailing_slashes(name: &[u8]) -> &[u8] {
    let mut end = name.len();
    while end > 1 && name[end - 1] == b'/' {
        end -= 1;
    }
    &name[..end]
}

fn basename_of(name: &[u8]) -> &[u8] {
    let s = strip_trailing_slashes(name);
    if s == b"/" {
        return b"/";
    }
    let mut start = 0usize;
    let mut i = 0usize;
    while i < s.len() {
        if s[i] == b'/' {
            start = i + 1;
        }
        i += 1;
    }
    &s[start..]
}

fn dirname_of(name: &[u8]) -> &[u8] {
    let s = strip_trailing_slashes(name);
    if s == b"/" {
        return b"/";
    }
    let mut i = s.len();
    while i > 0 && s[i - 1] != b'/' {
        i -= 1;
    }
    if i == 0 {
        return b".";
    }
    /* Exclude the separator that ended the final component, then trim any
       extra slashes between it and the directory component. */
    let mut end = i - 1;
    while end > 1 && s[end - 1] == b'/' {
        end -= 1;
    }
    if end == 0 || (end == 1 && s[0] == b'/') {
        return b"/";
    }
    &s[..end]
}

fn emit_name(out: &mut dyn Sink, name: &[u8], suffix: Option<&[u8]>, zero: bool) {
    let mut base = basename_of(name);
    if let Some(suf) = suffix {
        if base.len() > suf.len() && base.ends_with(suf) {
            base = &base[..base.len() - suf.len()];
        }
    }
    putb(out, base);
    term(out, zero);
}

const BASENAME_HELP: &str = "Usage: basename NAME [SUFFIX]
  or:  basename OPTION... NAME...
Print NAME with any leading directory components removed.
If specified, also remove a trailing SUFFIX.

  -a, --multiple       support multiple arguments and treat each as a NAME
  -s, --suffix=SUFFIX  remove a trailing SUFFIX; implies -a
  -z, --zero           end each output line with NUL, not newline
      --help           display this help and exit
      --version        output version information and exit
";

const DIRNAME_HELP: &str = "Usage: dirname [OPTION] NAME...
Output each NAME with its last non-slash component and trailing slashes
removed; if NAME contains no /'s, output '.' (meaning the current directory).

  -z, --zero  end each output line with NUL, not newline
      --help  display this help and exit
      --version  output version information and exit
";

fn long_match<'a>(body: &'a [u8], names: &[&'static [u8]]) -> Option<(&'static [u8], Option<&'a [u8]>)> {
    let mut eq = None;
    let mut i = 0usize;
    while i < body.len() {
        if body[i] == b'=' {
            eq = Some(i);
            break;
        }
        i += 1;
    }
    let key = match eq {
        Some(k) => &body[..k],
        None => body,
    };
    let val = eq.map(|k| &body[k + 1..]);
    if key.is_empty() {
        return None;
    }
    let mut found: Option<&'static [u8]> = None;
    for &cand in names {
        if cand.starts_with(key) {
            if found.is_some() {
                return None;
            }
            found = Some(cand);
        }
    }
    found.map(|n| (n, val))
}

pub(super) fn cmd_basename(
    _shell: &mut Shell,
    cmd: &Cmd,
    _stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> i32 {
    const LONGS: [&[u8]; 5] = [b"multiple", b"suffix", b"zero", b"help", b"version"];
    let mut multiple = false;
    let mut suffix: Option<&[u8]> = None;
    let mut zero = false;
    let mut help = false;
    let mut version = false;
    let mut ops = [0usize; super::MAX_ARGS];
    let mut nops = 0usize;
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
            match long_match(body, &LONGS) {
                Some((b"suffix", None)) => {
                    if i + 1 >= cmd.argc {
                        puts(out, "basename: option '--suffix' requires an argument\n");
                        try_help(out, "basename");
                        return 1;
                    }
                    i += 1;
                    suffix = Some(cmd.argv[i]);
                    multiple = true;
                }
                Some((b"suffix", Some(v))) => {
                    suffix = Some(v);
                    multiple = true;
                }
                Some((b"multiple", None)) => multiple = true,
                Some((b"zero", None)) => zero = true,
                Some((b"help", None)) => help = true,
                Some((b"version", None)) => version = true,
                Some((name, Some(_))) => {
                    puts(out, "basename: option '--");
                    putb(out, name);
                    puts(out, "' doesn't allow an argument\n");
                    try_help(out, "basename");
                    return 1;
                }
                _ => {
                    puts(out, "basename: unrecognized option '--");
                    putb(out, body);
                    puts(out, "'\n");
                    try_help(out, "basename");
                    return 1;
                }
            }
            i += 1;
            continue;
        }
        if !only_operands && a.len() >= 2 && a[0] == b'-' {
            let mut j = 1usize;
            while j < a.len() {
                match a[j] {
                    b'a' => multiple = true,
                    b'z' => zero = true,
                    b's' => {
                        if j + 1 < a.len() {
                            suffix = Some(&a[j + 1..]);
                            j = a.len();
                        } else if i + 1 < cmd.argc {
                            i += 1;
                            suffix = Some(cmd.argv[i]);
                            j += 1;
                        } else {
                            puts(out, "basename: option requires an argument -- 's'\n");
                            try_help(out, "basename");
                            return 1;
                        }
                        multiple = true;
                    }
                    ch => {
                        puts(out, "basename: invalid option -- '");
                        out.write(&[ch]);
                        puts(out, "'\n");
                        try_help(out, "basename");
                        return 1;
                    }
                }
                j += 1;
            }
            i += 1;
            continue;
        }
        if nops >= ops.len() {
            puts(out, "basename: too many operands\n");
            return 2;
        }
        ops[nops] = i;
        nops += 1;
        /* GNU basename stops option parsing at the first operand (so a
           trailing SUFFIX such as `-z` is kept literally), unlike dirname. */
        only_operands = true;
        i += 1;
    }
    if help {
        puts(out, BASENAME_HELP);
        return 0;
    }
    if version {
        puts(out, "basename (Novus OS nsh) 1.0\n");
        return 0;
    }
    if nops == 0 {
        puts(out, "basename: missing operand\n");
        try_help(out, "basename");
        return 1;
    }
    if !multiple && nops > 2 {
        puts(out, "basename: extra operand '");
        putb(out, cmd.argv[ops[2]]);
        puts(out, "'\n");
        try_help(out, "basename");
        return 1;
    }
    if !multiple {
        if nops == 2 {
            emit_name(out, cmd.argv[ops[0]], Some(cmd.argv[ops[1]]), zero);
        } else {
            emit_name(out, cmd.argv[ops[0]], None, zero);
        }
        return 0;
    }
    let mut k = 0usize;
    while k < nops {
        emit_name(out, cmd.argv[ops[k]], suffix, zero);
        k += 1;
    }
    0
}

pub(super) fn cmd_dirname(
    _shell: &mut Shell,
    cmd: &Cmd,
    _stdin: &mut Stdin,
    out: &mut dyn Sink,
) -> i32 {
    const LONGS: [&[u8]; 3] = [b"zero", b"help", b"version"];
    let mut zero = false;
    let mut help = false;
    let mut version = false;
    let mut ops = [0usize; super::MAX_ARGS];
    let mut nops = 0usize;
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
            match long_match(body, &LONGS) {
                Some((b"zero", None)) => zero = true,
                Some((b"help", None)) => help = true,
                Some((b"version", None)) => version = true,
                Some((name, Some(_))) => {
                    puts(out, "dirname: option '--");
                    putb(out, name);
                    puts(out, "' doesn't allow an argument\n");
                    try_help(out, "dirname");
                    return 1;
                }
                _ => {
                    puts(out, "dirname: unrecognized option '--");
                    putb(out, body);
                    puts(out, "'\n");
                    try_help(out, "dirname");
                    return 1;
                }
            }
            i += 1;
            continue;
        }
        if !only_operands && a.len() >= 2 && a[0] == b'-' {
            let mut j = 1usize;
            while j < a.len() {
                match a[j] {
                    b'z' => zero = true,
                    ch => {
                        puts(out, "dirname: invalid option -- '");
                        out.write(&[ch]);
                        puts(out, "'\n");
                        try_help(out, "dirname");
                        return 1;
                    }
                }
                j += 1;
            }
            i += 1;
            continue;
        }
        if nops >= ops.len() {
            puts(out, "dirname: too many operands\n");
            return 2;
        }
        ops[nops] = i;
        nops += 1;
        i += 1;
    }
    if help {
        puts(out, DIRNAME_HELP);
        return 0;
    }
    if version {
        puts(out, "dirname (Novus OS nsh) 1.0\n");
        return 0;
    }
    if nops == 0 {
        puts(out, "dirname: missing operand\n");
        try_help(out, "dirname");
        return 1;
    }
    let mut k = 0usize;
    while k < nops {
        putb(out, dirname_of(cmd.argv[ops[k]]));
        term(out, zero);
        k += 1;
    }
    0
}
