//! Tokeniser for a single pipeline stage.
//!
//! Turns a byte slice (one `|`-separated segment) into a [`Cmd`] whose
//! argument vector and redirection paths point into the caller-supplied
//! scratch buffer. Handles single/double quotes, backslash escapes, the
//! `$VAR` and `$(...)` expansions, `*`/`?` globbing, and the `<` `>` `>>`
//! redirection markers.

use super::path;
use super::scan;
use super::{to_str, Capture, Cmd, MAX_ARGS, Shell, PATH_MAX};
use crate::fs;

fn is_var_char(c: u8) -> bool {
    (c >= b'a' && c <= b'z')
        || (c >= b'A' && c <= b'Z')
        || (c >= b'0' && c <= b'9')
        || c == b'_'
}

/// Bytes a backslash may escape inside double quotes (POSIX 2.2.3). The shell
/// has no backtick substitution yet, but the list is kept complete so adding
/// it later does not have to touch the quoting rule as well.
fn is_dq_escape(c: u8) -> bool {
    c == b'$' || c == b'`' || c == b'"' || c == b'\\'
}

/// Append the decimal form of `v`; `$?` expands through this.
fn push_int(
    w: &mut [u8; PATH_MAX],
    q: &mut [bool; PATH_MAX],
    wlen: &mut usize,
    v: i32,
    quoted: bool,
) {
    let mut tmp = [0u8; 12];
    let mut n = 0usize;
    let mut mag = v as i64;
    if mag < 0 {
        mag = -mag;
    }
    if mag == 0 {
        tmp[0] = b'0';
        n = 1;
    }
    while mag > 0 {
        tmp[n] = b'0' + (mag % 10) as u8;
        mag /= 10;
        n += 1;
    }
    if v < 0 {
        push_char(w, q, wlen, b'-', quoted);
    }
    while n > 0 {
        n -= 1;
        push_char(w, q, wlen, tmp[n], quoted);
    }
}

/// Append the decimal form of a 64-bit value; `$((...))` arithmetic results
/// expand through this.
fn push_i64(
    w: &mut [u8; PATH_MAX],
    q: &mut [bool; PATH_MAX],
    wlen: &mut usize,
    v: i64,
    quoted: bool,
) {
    let mut buf = [0u8; 24];
    let n = super::arith::fmt_i64(v, &mut buf);
    for &b in &buf[..n] {
        push_char(w, q, wlen, b, quoted);
    }
}

fn push_bytes(scratch: &mut [u8], spos: &mut usize, b: &[u8]) -> (usize, usize) {
    let start = *spos;
    let mut k = 0;
    while k < b.len() && *spos < scratch.len() {
        scratch[*spos] = b[k];
        *spos += 1;
        k += 1;
    }
    (start, *spos)
}

/// Append one byte to the current word, remembering whether it was quoted.
///
/// The quoting mask is what lets [`add_arg_with_glob`] tell a wildcard the
/// user typed from one a `'...'`, `"..."` or `\` turned into a literal, and
/// it is kept byte-for-byte aligned with `w` so the UTF-8 tail trim in
/// [`finish_word`] needs no separate bookkeeping.
fn push_char(
    w: &mut [u8; PATH_MAX],
    q: &mut [bool; PATH_MAX],
    wlen: &mut usize,
    c: u8,
    quoted: bool,
) {
    if *wlen < PATH_MAX {
        w[*wlen] = c;
        q[*wlen] = quoted;
        *wlen += 1;
    }
}

fn add_arg_with_glob(
    shell: &mut Shell,
    word: &[u8],
    glob: bool,
    scratch: &mut [u8],
    spos: &mut usize,
    offs: &mut [(usize, usize); MAX_ARGS],
    argc: &mut usize,
) {
    /* `glob` is decided by the tokeniser from the *quoting mask*: a `*` or
     * `?` the user quoted, or escaped with a backslash, is a literal byte.
     * Matching on the finished bytes alone made `echo "*"`, `ls 'a*'` and -
     * far worse - `rm "*.txt"` expand, so a quoted name deleted every file
     * the pattern happened to match. */
    if !glob {
        if *argc < MAX_ARGS {
            offs[*argc] = push_bytes(scratch, spos, word);
            *argc += 1;
        }
        return;
    }

    let (dir, pat) = path::split(word);
    let mut base = [0u8; super::path::PATH_MAX];
    let base_len = if dir.is_empty() {
        shell.abs_path(b".", &mut base)
    } else {
        shell.abs_path(dir, &mut base)
    };
    let bstr = to_str(&base[..base_len]);

    let mut matched = 0usize;
    if let Some(fd) = fs::opendir(bstr) {
        while let Some(Some(e)) = fs::readdir(fd) {
            let nm = e.name().as_bytes();
            /* Wildcards never see the two synthetic entries, and (as in every
             * POSIX shell) a leading dot must be spelled out in the pattern:
             * "echo *" used to print ".  ..  a.txt" because the VFS walk hands
             * those names back and "*" matches any run. */
            let dot = nm.first() == Some(&b'.');
            if dot && (nm == b"." || nm == b"..") {
                continue;
            }
            if dot && pat.first() != Some(&b'.') {
                continue;
            }
            if path::glob_match(pat, nm) {
                let mut full = [0u8; super::path::PATH_MAX];
                let mut fl = 0usize;
                if !dir.is_empty() {
                    for &b in dir.iter().take(super::path::PATH_MAX - 1) {
                        full[fl] = b;
                        fl += 1;
                    }
                    if fl < super::path::PATH_MAX - 1 {
                        full[fl] = b'/';
                        fl += 1;
                    }
                }
                for &b in e.name().as_bytes().iter().take(super::path::PATH_MAX - fl - 1) {
                    full[fl] = b;
                    fl += 1;
                }
                if *argc < MAX_ARGS {
                    offs[*argc] = push_bytes(scratch, spos, &full[..fl]);
                    *argc += 1;
                }
                matched += 1;
            }
        }
        /* Every glob expansion opens the directory; the shell lives for the
         * whole session and the kernel's fd table holds 16 entries. */
        fs::close(fd);
    }
    if matched > 0 {
        return;
    }
    // No matches: keep the literal word, as POSIX shells do.
    if *argc < MAX_ARGS {
        offs[*argc] = push_bytes(scratch, spos, word);
        *argc += 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_word(
    w: &mut [u8; PATH_MAX],
    wlen: &mut usize,
    q: &mut [bool; PATH_MAX],
    saw_quote: &mut bool,
    redir_mode: &mut u8,
    shell: &mut Shell,
    scratch: &mut [u8],
    spos: &mut usize,
    offs: &mut [(usize, usize); MAX_ARGS],
    argc: &mut usize,
    in_off: &mut Option<(usize, usize)>,
    out_off: &mut Option<(usize, usize)>,
    append_flag: &mut bool,
    too_long: &mut bool,
) {
    if *wlen >= PATH_MAX {
        *too_long = true;
    }
    if *wlen > 0 {
        /* The word buffer is capped in bytes; a multi-byte character may
         * have been cut at the cap. Drop the partial tail so every argv
         * entry is valid UTF-8. */
        if let Err(e) = core::str::from_utf8(&w[..*wlen]) {
            *wlen = e.valid_up_to();
        }
        if *redir_mode == 0 {
            /* `~` and `~/...` at the head of an unquoted word expand to
             * $HOME, as in every POSIX shell: `echo ~` used to print a literal
             * tilde and `echo ~/notes` the literal path. `~name` names another
             * user's home and there is no user table to ask, so it stays
             * literal (same rule as `Shell::abs_path`). Redirection targets are
             * left alone: `abs_path` expands the tilde on them when opening.
             * The bytes coming from HOME are unquoted so `~/x*` still globs. */
            if *wlen > 0
                && w[0] == b'~'
                && !q[0]
                && (*wlen == 1 || (w[1] == b'/' && !q[1]))
            {
                if let Some(home) = shell.get_var(b"HOME") {
                    let mut nw = [0u8; PATH_MAX];
                    let mut nq = [false; PATH_MAX];
                    let mut n = 0usize;
                    let mut home_slash = false;
                    for &b in home.iter() {
                        if n < PATH_MAX {
                            nw[n] = b;
                            nq[n] = false;
                            n += 1;
                            home_slash = b == b'/';
                        }
                    }
                    /* `~/x` with HOME=/ must not come out as `//x`. */
                    let mut k = if home_slash { 2 } else { 1 };
                    while k < *wlen && n < PATH_MAX {
                        nw[n] = w[k];
                        nq[n] = q[k];
                        n += 1;
                        k += 1;
                    }
                    for k in 0..n {
                        w[k] = nw[k];
                        q[k] = nq[k];
                    }
                    *wlen = n;
                }
            }
            /* Expand only when a wildcard survived unquoted. */
            let mut glob = false;
            let mut k = 0;
            while k < *wlen {
                if !q[k] && (w[k] == b'*' || w[k] == b'?') {
                    glob = true;
                    break;
                }
                k += 1;
            }
            add_arg_with_glob(shell, &w[..*wlen], glob, scratch, spos, offs, argc);
        } else {
            let o = push_bytes(scratch, spos, &w[..*wlen]);
            match *redir_mode {
                1 => *in_off = Some(o),
                2 | 3 => {
                    *out_off = Some(o);
                    *append_flag = *redir_mode == 3;
                }
                _ => {}
            }
            *redir_mode = 0;
        }
        for b in w.iter_mut() {
            *b = 0;
        }
        *wlen = 0;
        *saw_quote = false;
    } else {
        /* `echo a "" b` must keep the middle field: an empty word that came
         * from quotes is still an argument, and dropping it silently shifted
         * every following argument one slot left. */
        if *saw_quote && *redir_mode == 0 && *argc < MAX_ARGS {
            offs[*argc] = push_bytes(scratch, spos, b"");
            *argc += 1;
        }
        *saw_quote = false;
        *redir_mode = 0;
    }
}

/// Parse one segment (no top-level `|`) into a [`Cmd`].
pub fn parse_command<'a>(shell: &mut Shell, seg: &[u8], scratch: &'a mut [u8]) -> Cmd<'a> {
    let mut cmd = Cmd::new();
    let mut w = [0u8; PATH_MAX];
    let mut q = [false; PATH_MAX];
    let mut wlen = 0usize;
    let mut saw_quote = false;
    let mut in_word = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut spos = 0usize;
    let mut redir_mode = 0u8;
    let mut too_long = false;
    let mut bad_fd = false;

    let mut offs: [(usize, usize); MAX_ARGS] = [(0, 0); MAX_ARGS];
    let mut argc = 0usize;
    let mut in_off: Option<(usize, usize)> = None;
    let mut out_off: Option<(usize, usize)> = None;
    let mut append_flag = false;

    let len = seg.len();
    let mut i = 0usize;

    while i < len {
        let c = seg[i];
        if in_single {
            if c == b'\'' {
                in_single = false;
                in_word = true;
            } else {
                push_char(&mut w, &mut q, &mut wlen, c, true);
                in_word = true;
            }
            i += 1;
            continue;
        }
        if in_double {
            if c == b'"' {
                in_double = false;
                in_word = true;
            } else if c == b'$' && i + 1 < len && seg[i + 1] == b'(' {
                finish_subst(shell, seg, &mut i, &mut w, &mut q, &mut wlen, true);
                in_word = true;
                continue;
            } else if c == b'$' {
                i = expand_var(shell, seg, i, &mut w, &mut q, &mut wlen, true);
                in_word = true;
                continue;
            } else if c == b'\\' && i + 1 < len && seg[i + 1] == b'\n' {
                /* Backslash-newline is a line continuation: both bytes go,
                 * even between double quotes (POSIX 2.2.3). */
                i += 2;
                in_word = true;
                continue;
            } else if c == b'\\' && i + 1 < len && is_dq_escape(seg[i + 1]) {
                push_char(&mut w, &mut q, &mut wlen, seg[i + 1], true);
                i += 2;
                in_word = true;
                continue;
            } else {
                /* Every other backslash between double quotes is a literal
                 * backslash. Eating it for any following byte turned
                 * `echo "C:\Users"` into `C:Users` and `echo "a\bc"` into
                 * `abc`, which is not what a POSIX shell does. */
                push_char(&mut w, &mut q, &mut wlen, c, true);
                in_word = true;
            }
            i += 1;
            continue;
        }

        // Normal (unquoted) state.
        if c == b' ' || c == b'\t' || c == b'\r' || c == b'\n' {
            if in_word {
                finish_word(
                    &mut w, &mut wlen, &mut q, &mut saw_quote, &mut redir_mode, shell, scratch,
                    &mut spos, &mut offs, &mut argc, &mut in_off, &mut out_off, &mut append_flag, &mut too_long,
                );
            }
            i += 1;
            continue;
        }
        if c == b'\'' {
            in_single = true;
            saw_quote = true;
            in_word = true;
            i += 1;
            continue;
        }
        if c == b'"' {
            in_double = true;
            saw_quote = true;
            in_word = true;
            i += 1;
            continue;
        }
        if c == b'$' {
            if i + 1 < len && seg[i + 1] == b'(' {
                finish_subst(shell, seg, &mut i, &mut w, &mut q, &mut wlen, false);
                in_word = true;
                continue;
            }
            i = expand_var(shell, seg, i, &mut w, &mut q, &mut wlen, false);
            in_word = true;
            continue;
        }
        if c == b'\\' && i + 1 < len && seg[i + 1] == b'\n' {
            /* Line continuation outside quotes: drop the pair. */
            i += 2;
            continue;
        }
        if c == b'\\' && i + 1 < len {
            push_char(&mut w, &mut q, &mut wlen, seg[i + 1], true);
            i += 2;
            in_word = true;
            continue;
        }
        if c == b'<' {
            /* `0<file`: a lone unquoted digit directly in front of the
             * operator is an fd prefix, not an operand. Before this
             * `wc -l 0</c.txt` tried to open a file named "0" and
             * `echo hi 1>/o` wrote "hi 1" into /o. nsh has stdin (0) and one
             * merged output stream (1); any other fd is flagged and refused
             * by the caller instead of being passed on as an argument. */
            if in_word && !saw_quote && wlen == 1 && w[0].is_ascii_digit() {
                if w[0] != b'0' {
                    bad_fd = true;
                }
                for b in w.iter_mut() {
                    *b = 0;
                }
                wlen = 0;
                in_word = false;
            } else if in_word {
                finish_word(
                    &mut w, &mut wlen, &mut q, &mut saw_quote, &mut redir_mode, shell, scratch,
                    &mut spos, &mut offs, &mut argc, &mut in_off, &mut out_off, &mut append_flag, &mut too_long,
                );
                /* finish_word emptied the word buffer, so the next
                 * whitespace must not run it again: the empty-word path in
                 * finish_word clears redir_mode, which silently turned
                 * "cmd < file" into "cmd file" with no input redirection. */
                in_word = false;
            }
            redir_mode = 1;
            i += 1;
            continue;
        }
        if c == b'>' {
            let mut fd = 1u8;
            if in_word && !saw_quote && wlen == 1 && w[0].is_ascii_digit() {
                fd = w[0] - b'0';
                for b in w.iter_mut() {
                    *b = 0;
                }
                wlen = 0;
                in_word = false;
            } else if in_word {
                finish_word(
                    &mut w, &mut wlen, &mut q, &mut saw_quote, &mut redir_mode, shell, scratch,
                    &mut spos, &mut offs, &mut argc, &mut in_off, &mut out_off, &mut append_flag, &mut too_long,
                );
            }
            /* Same as '<': drop in_word so the space after ">" cannot
             * re-enter finish_word with an empty buffer and wipe the
             * pending redirect ("echo hi > /a" used to print "hi /a"). */
            in_word = false;
            if i + 1 < len && seg[i + 1] == b'&' {
                /* `N>&M` and `>&-` duplicate or close a descriptor. stdout and
                 * stderr already share one sink in nsh, so the copy is a no-op
                 * - but it has to be consumed here, otherwise the `&` reached
                 * the background-job check and `cmd >f 2>&1` failed with
                 * "background jobs ('&') are not supported". `>&file` with no
                 * descriptor number is "both streams to file", which for one
                 * merged stream is an ordinary output redirect. */
                let j = i + 2;
                if j < len && (seg[j] == b'-' || seg[j].is_ascii_digit()) {
                    i = j;
                    while i < len && (seg[i] == b'-' || seg[i].is_ascii_digit()) {
                        i += 1;
                    }
                    continue;
                }
                if fd != 1 {
                    bad_fd = true;
                }
                redir_mode = 2;
                i += 2;
                continue;
            }
            if fd != 1 {
                bad_fd = true;
            }
            if i + 1 < len && seg[i + 1] == b'>' {
                redir_mode = 3;
                i += 2;
            } else {
                redir_mode = 2;
                i += 1;
            }
            continue;
        }
        push_char(&mut w, &mut q, &mut wlen, c, false);
        in_word = true;
        i += 1;
    }
    if in_word {
        finish_word(
            &mut w, &mut wlen, &mut q, &mut saw_quote, &mut redir_mode, shell, scratch, &mut spos,
            &mut offs, &mut argc, &mut in_off, &mut out_off, &mut append_flag, &mut too_long,
        );
    }

    for k in 0..argc {
        cmd.argv[k] = &scratch[offs[k].0..offs[k].1];
    }
    cmd.too_long = too_long;
    cmd.bad_fd = bad_fd;
    cmd.argc = argc;
    if let Some(o) = in_off {
        cmd.redir_in = Some(&scratch[o.0..o.1]);
    }
    if let Some(o) = out_off {
        cmd.redir_out = Some(&scratch[o.0..o.1]);
        cmd.append = append_flag;
    }
    cmd
}

/// Run `$(...)` starting at a `$` that precedes `(`; advances `i` past the
/// closing `)`. The result is appended to `w`.
///
/// The matching bracket comes from `scan::skip_subst`, the same matcher the
/// line splitter uses. This function used to count every `)` it saw, so a `)`
/// inside a quoted argument or escaped as `\)` closed the substitution early:
/// `echo $(printf '%s' 'a)b')` ran `printf %s 'a` and left the tail `b')` as
/// an argument of `echo`.
#[allow(clippy::too_many_arguments)]
fn finish_subst(
    shell: &mut Shell,
    seg: &[u8],
    i: &mut usize,
    w: &mut [u8; PATH_MAX],
    q: &mut [bool; PATH_MAX],
    wlen: &mut usize,
    quoted: bool,
) {
    let start = *i;
    /* `$(( expression ))` is integer arithmetic, not a command substitution
     * of a subshell: in bash `$((` always opens an arithmetic expansion.
     * `skip_subst` already balances the parentheses (the first `(` opens the
     * substitution, the second is the first bracket of the expression), so
     * the expansion closes at the same `)` it returns and the byte before it
     * is the second closing parenthesis. Before this, `$((1+2))` ran a
     * command named `(1+2)` and `$((a>b))` even created a file named `b)`.
     * A failed evaluation is recorded on the shell; the statement runner
     * refuses the command with status 1 (see `Shell::take_arith_err`). */
    if start + 2 < seg.len() && seg[start + 2] == b'(' {
        if let Some(j) = scan::skip_subst(seg, start) {
            if j > start + 2 && seg[j - 1] == b')' {
                let inner = &seg[start + 3..j - 1];
                match super::arith::eval(shell, inner) {
                    Ok(v) => push_i64(w, q, wlen, v, quoted),
                    Err(e) => shell.set_arith_err(e),
                }
                *i = j + 1;
                return;
            }
        }
    }
    if let Some(j) = scan::skip_subst(seg, start) {
        let inner = &seg[start + 2..j];
        let mut cap = Capture::new();
        shell.run_subst(inner, &mut cap);
        let mut dlen = cap.len;
        if dlen > 0 && cap.buf[dlen - 1] == b'\n' {
            dlen -= 1;
        }
        /* A substitution inside quotes feeds literal text; unquoted it is
         * still eligible for wildcard expansion, exactly like a POSIX shell
         * (the result is not field-split here - see the module header). */
        let mut k = 0;
        while k < dlen && *wlen < PATH_MAX {
            push_char(w, q, wlen, cap.buf[k], quoted);
            k += 1;
        }
        *i = j + 1;
    } else {
        push_char(w, q, wlen, b'$', quoted);
        *i = start + 1;
    }
}

/// Append every positional parameter, separated by one space (`$@`, `$*`,
/// `$@`). With no parameters nothing is appended.
fn push_positional_all(
    shell: &Shell,
    w: &mut [u8; PATH_MAX],
    q: &mut [bool; PATH_MAX],
    wlen: &mut usize,
    quoted: bool,
) {
    let n = shell.positional_count();
    for idx in 1..=n {
        if idx > 1 {
            push_char(w, q, wlen, b' ', quoted);
        }
        if let Some(v) = shell.positional(idx) {
            for &b in v.iter() {
                push_char(w, q, wlen, b, quoted);
            }
        }
    }
}

/// Expand `$NAME` starting at a `$`; advances `i` past the name.
#[allow(clippy::too_many_arguments)]
fn expand_var(
    shell: &mut Shell,
    seg: &[u8],
    i: usize,
    w: &mut [u8; PATH_MAX],
    q: &mut [bool; PATH_MAX],
    wlen: &mut usize,
    quoted: bool,
) -> usize {
    let mut j = i + 1;
    let len = seg.len();
    if j < len && seg[j] == b'?' {
        /* `$?` is the exit status of the last command. It used to come out
         * as a literal `$?` because `?` is not a variable-name byte, so
         * `cmd; echo $?` - the one idiom every script uses - printed `$?`. */
        push_int(w, q, wlen, shell.last, quoted);
        return j + 1;
    }
    /* Special and positional parameters. Before this `$#`, `$@` and `$*`
     * came out literally and `$1`..`$9` looked up a variable whose name was a
     * digit, so `set -- a b` / `echo $#` could not work at all. `$@` and `$*`
     * are joined with single spaces: nsh does not field-split the result of
     * an expansion, so for `echo` the text is the same as bash's. */
    if j < len {
        match seg[j] {
            b'#' => {
                push_int(w, q, wlen, shell.positional_count() as i32, quoted);
                return j + 1;
            }
            b'@' | b'*' => {
                push_positional_all(shell, w, q, wlen, quoted);
                return j + 1;
            }
            b'0' => {
                for &b in b"nsh" {
                    push_char(w, q, wlen, b, quoted);
                }
                return j + 1;
            }
            b'1'..=b'9' => {
                let idx = (seg[j] - b'0') as usize;
                if let Some(v) = shell.positional(idx) {
                    for &b in v.iter() {
                        push_char(w, q, wlen, b, quoted);
                    }
                }
                return j + 1;
            }
            _ => {}
        }
    }
    /* `${NAME}` and `${?}`: the braced form is the only way to put a
     * variable next to a name byte (`${HOME}x` is not `$HOMEx`) and the
     * usual spelling in scripts. Before this the braces were printed
     * literally: `echo ${HOME}/x` printed `${HOME}/x`. A `${` that is not
     * closed by a `}` after a valid name stays literal, byte for byte. */
    if j < len && seg[j] == b'{' {
        let ns = j + 1;
        if ns + 1 < len && seg[ns] == b'?' && seg[ns + 1] == b'}' {
            push_int(w, q, wlen, shell.last, quoted);
            return ns + 2;
        }
        if ns + 1 < len && seg[ns] == b'#' && seg[ns + 1] == b'}' {
            push_int(w, q, wlen, shell.positional_count() as i32, quoted);
            return ns + 2;
        }
        /* `${#NAME}`: the length in bytes of a variable. Only the length of
         * the substituted text is ever used, so the unit is bytes. */
        if ns < len && seg[ns] == b'#' {
            let mut k = ns + 1;
            while k < len && is_var_char(seg[k]) {
                k += 1;
            }
            if k > ns + 1 && k < len && seg[k] == b'}' {
                let n = shell.get_var(&seg[ns + 1..k]).map(|v| v.len()).unwrap_or(0);
                push_int(w, q, wlen, n as i32, quoted);
                return k + 1;
            }
        }
        if ns + 1 < len && (seg[ns] == b'@' || seg[ns] == b'*') && seg[ns + 1] == b'}' {
            push_positional_all(shell, w, q, wlen, quoted);
            return ns + 2;
        }
        /* `${1}` .. `${9}` (and multi-digit forms, which simply read as
         * "not set" past POS_MAX): a braced all-digit name is a positional
         * parameter, not a variable. `${0}` is the shell name. */
        {
            let mut d = ns;
            while d < len && seg[d].is_ascii_digit() {
                d += 1;
            }
            if d > ns && d < len && seg[d] == b'}' {
                let mut idx = 0usize;
                for &b in &seg[ns..d] {
                    idx = idx.saturating_mul(10).saturating_add((b - b'0') as usize);
                    if idx > 100000 {
                        break;
                    }
                }
                if idx == 0 {
                    for &b in b"nsh" {
                        push_char(w, q, wlen, b, quoted);
                    }
                } else if let Some(v) = shell.positional(idx) {
                    for &b in v.iter() {
                        push_char(w, q, wlen, b, quoted);
                    }
                }
                return d + 1;
            }
        }
        /* `${NAME:-word}`, `${NAME-word}`, `${NAME:+word}`, `${NAME+word}`,
         * `${NAME:=word}`, `${NAME=word}` and `${NAME:?word}` / `${NAME?word}`.
         * The braced operators POSIX scripts use to give a variable a default
         * were printed literally before: `echo ${NOPE:-def}` printed
         * `${NOPE:-def}` and `echo ${HOME:+set}` printed `${HOME:+set}`.
         * With a colon the test also counts an empty value as unset. `word`
         * is itself expanded (`${NOPE:-$HOME}`, `${NOPE:-${OTHER:-x}}`), and
         * `${NAME:=word}` stores the default back in the shell. `${NAME:?word}`
         * refuses the statement with the message (or the POSIX default text).
         * Positional parameters may be named as well (`${1:-x}`). */
        {
            let mut k = ns;
            while k < len && is_var_char(seg[k]) {
                k += 1;
            }
            if k > ns
                && k < len
                && (seg[k] == b':'
                    || seg[k] == b'-'
                    || seg[k] == b'+'
                    || seg[k] == b'='
                    || seg[k] == b'?')
            {
                let name = &seg[ns..k];
                let colon = seg[k] == b':';
                let opk = if colon { k + 1 } else { k };
                if opk < len && matches!(seg[opk], b'-' | b'+' | b'=' | b'?') {
                    let op = seg[opk];
                    let wstart = opk + 1;
                    if let Some(close) = find_brace_close(seg, wstart) {
                        let word = &seg[wstart..close];
                        let mut cur = [0u8; 64];
                        let mut cur_len = 0usize;
                        let mut exists = false;
                        let all_digits = name.iter().all(|b| b.is_ascii_digit());
                        if all_digits {
                            let mut idx = 0usize;
                            for &b in name {
                                idx = idx.saturating_mul(10).saturating_add((b - b'0') as usize);
                                if idx > 100000 {
                                    break;
                                }
                            }
                            if idx == 0 {
                                cur[..3].copy_from_slice(b"nsh");
                                cur_len = 3;
                                exists = true;
                            } else if let Some(v) = shell.positional(idx) {
                                cur_len = v.len().min(64);
                                cur[..cur_len].copy_from_slice(&v[..cur_len]);
                                exists = true;
                            }
                        } else if let Some(v) = shell.get_var(name) {
                            cur_len = v.len().min(64);
                            cur[..cur_len].copy_from_slice(&v[..cur_len]);
                            exists = true;
                        }
                        let set = exists && (!colon || cur_len > 0);
                        match op {
                            b'-' => {
                                if set {
                                    for &b in &cur[..cur_len] {
                                        push_char(w, q, wlen, b, quoted);
                                    }
                                } else {
                                    expand_word(shell, word, w, q, wlen, quoted);
                                }
                            }
                            b'+' => {
                                if set {
                                    expand_word(shell, word, w, q, wlen, quoted);
                                }
                            }
                            b'=' => {
                                if set {
                                    for &b in &cur[..cur_len] {
                                        push_char(w, q, wlen, b, quoted);
                                    }
                                } else {
                                    let before = *wlen;
                                    expand_word(shell, word, w, q, wlen, quoted);
                                    let end = *wlen;
                                    if !all_digits && name.len() <= 16 {
                                        shell.set_var(name, &w[before..end]);
                                    }
                                }
                            }
                            b'?' => {
                                if set {
                                    for &b in &cur[..cur_len] {
                                        push_char(w, q, wlen, b, quoted);
                                    }
                                } else {
                                    let before = *wlen;
                                    expand_word(shell, word, w, q, wlen, quoted);
                                    let end = *wlen;
                                    if end > before {
                                        shell.raise_xerr(name, &w[before..end]);
                                    } else if colon {
                                        shell.raise_xerr(name, b"parameter null or not set");
                                    } else {
                                        shell.raise_xerr(name, b"parameter not set");
                                    }
                                    *wlen = before;
                                }
                            }
                            _ => {}
                        }
                        return close + 1;
                    }
                }
            }
        }
        let mut k = ns;
        while k < len && is_var_char(seg[k]) {
            k += 1;
        }
        if k > ns && k < len && seg[k] == b'}' {
            let name = &seg[ns..k];
            if let Some(val) = shell.get_var(name) {
                for &b in val.iter() {
                    push_char(w, q, wlen, b, quoted);
                }
            }
            return k + 1;
        }
        push_char(w, q, wlen, b'$', quoted);
        return i + 1;
    }
    while j < len && is_var_char(seg[j]) {
        j += 1;
    }
    if j > i + 1 {
        let name = &seg[i + 1..j];
        if let Some(val) = shell.get_var(name) {
            /* "$var" must not glob; $var still may, so the flag travels
             * with the byte instead of being re-guessed later. */
            for &b in val.iter() {
                push_char(w, q, wlen, b, quoted);
            }
        }
        j
    } else {
        push_char(w, q, wlen, b'$', quoted);
        i + 1
    }
}

/// Expand the `word` of a `${NAME:-word}`-style parameter expansion: `$VAR`,
/// `${...}`, `$(...)`, `$((...))` and backslash escapes are expanded, every
/// other byte is copied. `word` is a slice of the same line buffer, so
/// [`expand_var`] can walk it with the same rules as the top level.
fn expand_word(
    shell: &mut Shell,
    word: &[u8],
    w: &mut [u8; PATH_MAX],
    q: &mut [bool; PATH_MAX],
    wlen: &mut usize,
    quoted: bool,
) {
    let mut k = 0usize;
    while k < word.len() {
        let c = word[k];
        if c == b'$' {
            if k + 1 < word.len() && word[k + 1] == b'(' {
                finish_subst(shell, word, &mut k, w, q, wlen, quoted);
            } else {
                k = expand_var(shell, word, k, w, q, wlen, quoted);
            }
        } else if c == b'\\' && k + 1 < word.len() {
            push_char(w, q, wlen, word[k + 1], true);
            k += 2;
        } else {
            push_char(w, q, wlen, c, quoted);
            k += 1;
        }
    }
}

/// Index of the `}` that closes a braced parameter expansion whose body
/// starts at `start`; nested `${...}` pairs are balanced. `None` when the
/// brace is never closed (the caller then leaves the text literal).
fn find_brace_close(seg: &[u8], start: usize) -> Option<usize> {
    let len = seg.len();
    let mut p = start;
    let mut depth = 0usize;
    while p < len {
        let c = seg[p];
        if c == b'\\' && p + 1 < len {
            p += 2;
            continue;
        }
        if c == b'$' && p + 1 < len && seg[p + 1] == b'{' {
            depth += 1;
            p += 2;
            continue;
        }
        if c == b'}' {
            if depth == 0 {
                return Some(p);
            }
            depth -= 1;
        }
        p += 1;
    }
    None
}
