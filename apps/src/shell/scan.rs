//! Top-level line scanner for `nsh`: cuts a command line into statements
//! (`;`, `&&`, `||`), a statement into pipeline stages (`|`), and answers
//! whether a statement asks for a background `&`.
//!
//! Every cut shares one quoting rule, [`skip_unit`]: a `'...'` run, a `"..."`
//! run (where a backslash escapes the next byte), a backslash escape outside
//! quotes and a whole `$( ... )` substitution each count as one opaque unit.
//! [`skip_subst`] is the bracket matcher itself; `parse.rs` uses it too, so
//! the line splitter and the tokeniser agree on where a substitution ends.
//!
//! Before this module, the three cuts each knew only about quotes:
//!
//! * `scan_sep` did not skip `$( ... )` at all, so `echo $(echo a; echo b)`
//!   was split at the inner `;` into `echo $(echo a` and `echo b)`.
//! * None of them honoured a backslash, so `echo it\'s; echo done` lost the
//!   second command to a phantom quote, and `echo a\|b` / `echo a\&b` were
//!   cut at a byte the tokeniser later turns back into a literal.
//! * `parse::finish_subst` counted every `)` it saw, so a `)` inside a quoted
//!   argument or escaped as `\)` closed the substitution early.
//!
//! The module has no dependencies (it is compiled standalone by
//! `scripts/shell-scan-selftest.sh`), so `trim` lives here and `mod.rs`
//! re-exports it under its old name.

/// Trim ASCII whitespace from both ends of `b`.
pub fn trim(b: &[u8]) -> &[u8] {
    let mut s = 0;
    let mut e = b.len();
    while s < e && (b[s] == b' ' || b[s] == b'\t' || b[s] == b'\r' || b[s] == b'\n') {
        s += 1;
    }
    while e > s && (b[e - 1] == b' ' || b[e - 1] == b'\t' || b[e - 1] == b'\r' || b[e - 1] == b'\n') {
        e -= 1;
    }
    &b[s..e]
}

/// If `line[pos..]` starts with `$(`, return the index of the `)` that closes
/// it; `None` when it is not a substitution or is never closed.
///
/// Brackets inside single or double quotes do not count, a backslash-escaped
/// byte (inside double quotes or out) does not count, and nested `(` `)` are
/// balanced so `$(echo $(echo a))` closes at the outer bracket.
pub fn skip_subst(line: &[u8], pos: usize) -> Option<usize> {
    let len = line.len();
    if pos + 1 >= len || line[pos] != b'$' || line[pos + 1] != b'(' {
        return None;
    }
    let mut depth = 0usize;
    let mut q = 0u8;
    let mut p = pos + 1;
    while p < len {
        let d = line[p];
        if q == b'\'' {
            if d == b'\'' {
                q = 0;
            }
            p += 1;
            continue;
        }
        if q == b'"' {
            if d == b'\\' && p + 1 < len {
                p += 2;
                continue;
            }
            if d == b'"' {
                q = 0;
            }
            p += 1;
            continue;
        }
        match d {
            b'\\' => {
                p += 2;
                continue;
            }
            b'\'' | b'"' => q = d,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(p);
                }
            }
            _ => {}
        }
        p += 1;
    }
    None
}

/// Skip one lexical unit that starts at `pos`: a quoted run, a backslash
/// escape or a `$( ... )` substitution. Returns the index just past it, or
/// `line.len()` when an unterminated quote or substitution runs to the end.
pub fn skip_unit(line: &[u8], pos: usize) -> usize {
    let len = line.len();
    if pos >= len {
        return len;
    }
    match line[pos] {
        b'\\' => {
            if pos + 1 < len {
                pos + 2
            } else {
                len
            }
        }
        b'\'' => {
            let mut p = pos + 1;
            while p < len && line[p] != b'\'' {
                p += 1;
            }
            if p < len {
                p + 1
            } else {
                len
            }
        }
        b'"' => {
            let mut p = pos + 1;
            while p < len {
                if line[p] == b'\\' && p + 1 < len {
                    p += 2;
                    continue;
                }
                if line[p] == b'"' {
                    return p + 1;
                }
                p += 1;
            }
            len
        }
        b'$' if pos + 1 < len && line[pos + 1] == b'(' => match skip_subst(line, pos) {
            Some(close) => close + 1,
            None => len,
        },
        _ => pos + 1,
    }
}

/// Does this statement carry a top-level `&` of its own? `&&` is a separator
/// and never reaches here (scan_sep cuts the statement at it), so any single
/// ampersand outside quotes, escapes and substitutions is a request for a
/// background job. `echo a\&b` is a literal `&` and must print.
pub fn has_bg_amp(stmt: &[u8]) -> bool {
    let mut pos = 0usize;
    while pos < stmt.len() {
        let c = stmt[pos];
        if c == b'\''
            || c == b'"'
            || c == b'\\'
            || (c == b'$' && pos + 1 < stmt.len() && stmt[pos + 1] == b'(')
        {
            pos = skip_unit(stmt, pos);
            continue;
        }
        if c == b'&' {
            /* `>&` and `<&` are descriptor duplications (`2>&1`): the `&` is
             * part of the redirection operator, not a background marker. The
             * whole-line check used to flag `cmd >out 2>&1` and refuse the
             * statement with "background jobs are not supported". */
            if pos > 0 && (stmt[pos - 1] == b'>' || stmt[pos - 1] == b'<') {
                pos += 1;
                continue;
            }
            return true;
        }
        pos += 1;
    }
    false
}

/// Where a `#` comment starts on `line`, or `line.len()` when there is none.
///
/// A `#` opens a comment only at the start of a word - the first byte of the
/// line or the first byte after blank or an unquoted operator - exactly as in
/// POSIX (2.3): `echo a#b` keeps `a#b`, `echo $#` keeps `#` (it is part of
/// the same word), `echo '#x'` and `echo \#x` are literals. Quoted runs,
/// backslash escapes and `$( ... )` are skipped as opaque units, so a `#`
/// inside a substitution is left to the substitution's own line scan.
///
/// Before this, nsh had no comments at all: `echo a # note` printed the note
/// as arguments, and a script line that began with `#` ran `#` as a command
/// and exited 127 ("#: command not found") - so any commented script stopped
/// at its first comment.
pub fn comment_start(line: &[u8]) -> usize {
    let len = line.len();
    let mut pos = 0usize;
    let mut in_word = false;
    while pos < len {
        let c = line[pos];
        if c == b'\''
            || c == b'"'
            || c == b'\\'
            || (c == b'$' && pos + 1 < len && line[pos + 1] == b'(')
        {
            pos = skip_unit(line, pos);
            in_word = true;
            continue;
        }
        if c == b'#' && !in_word {
            return pos;
        }
        if c == b' '
            || c == b'\t'
            || c == b'\r'
            || c == b'\n'
            || c == b';'
            || c == b'|'
            || c == b'&'
            || c == b'<'
            || c == b'>'
            || c == b'('
            || c == b')'
        {
            in_word = false;
        } else {
            in_word = true;
        }
        pos += 1;
    }
    len
}

/// Find the next statement separator (`;`, `&&`, `||`) at the top level
/// (outside quotes, escapes and substitutions). Returns `(sep_index, next_pos)`;
/// `sep_index == len` means end of line.
pub fn scan_sep(line: &[u8], mut pos: usize) -> (usize, usize) {
    let len = line.len();
    while pos < len {
        let c = line[pos];
        if c == b'\''
            || c == b'"'
            || c == b'\\'
            || (c == b'$' && pos + 1 < len && line[pos + 1] == b'(')
        {
            pos = skip_unit(line, pos);
            continue;
        }
        if c == b';' {
            return (pos, pos + 1);
        }
        if c == b'&' && pos + 1 < len && line[pos + 1] == b'&' {
            return (pos, pos + 2);
        }
        if c == b'|' && pos + 1 < len && line[pos + 1] == b'|' {
            return (pos, pos + 2);
        }
        pos += 1;
    }
    (len, len)
}

/// Classify the separator starting at `pos` (0 none, 1 `;`, 2 `&&`, 3 `||`).
pub fn sep_kind(line: &[u8], pos: usize) -> u8 {
    if pos >= line.len() {
        return 0;
    }
    match line[pos] {
        b';' => 1,
        b'&' => 2,
        b'|' => 3,
        _ => 0,
    }
}

/// Split a statement into pipeline stages on top-level `|`. Fills `ranges`
/// (up to 8) and returns the count.
///
/// A `|` inside a quote, escaped with a backslash, or belonging to a
/// `$( ... )` substitution is not a stage boundary: the substitution one used
/// to be handled by a private loop here that ignored backslashes.
pub fn scan_pipe(stmt: &[u8], ranges: &mut [(usize, usize); 8]) -> usize {
    let len = stmt.len();
    let mut start = 0usize;
    let mut pos = 0usize;
    let mut count = 0usize;
    while pos <= len && count < ranges.len() {
        if pos < len {
            let c = stmt[pos];
            if c == b'\''
                || c == b'"'
                || c == b'\\'
                || (c == b'$' && pos + 1 < len && stmt[pos + 1] == b'(')
            {
                /* Quotes, escapes and `$( ... )` are opaque: a pipe inside
                 * `$(cat f | head -1)` belongs to the substitution, not to
                 * this statement (splitting there handed the second stage the
                 * text `head -1)` and left the substitution unterminated). */
                pos = skip_unit(stmt, pos);
                continue;
            }
            if c == b'|' {
                let seg = trim(&stmt[start..pos]);
                if !seg.is_empty() {
                    ranges[count] = (start, pos);
                    count += 1;
                }
                pos += 1;
                start = pos;
                continue;
            }
            pos += 1;
        } else {
            let seg = trim(&stmt[start..pos]);
            if !seg.is_empty() {
                ranges[count] = (start, pos);
                count += 1;
            }
            break;
        }
    }
    count
}