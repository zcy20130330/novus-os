//! GB2312/GBK 正文解码。
//!
//! 中文 PHP 站至今大量按 GB2312/GBK 输出（Discuz、phpBB、老 CMS，以及
//! `header('Content-Type: text/html; charset=gb2312')` 这种最普通的写法）。
//! 这些页面的正文是 0x81..0xFE 的字节对，在浏览器里每一段都不是合法 UTF-8：
//! 排版按宽度量出来是 0，绘制时 `from_utf8` 又整段丢掉，于是整页只剩空白，
//! 连中文 `<title>` 都取不到、标题栏退化成主机名。
//!
//! 这里做两件事：
//!   * `declared()` 判断这份正文是不是 GB 系编码：先看响应头的 charset，
//!     头里没有再看正文开头几个 `<meta>` 标签（`<meta charset=gbk>` 和
//!     `<meta http-equiv=Content-Type content="…charset=gb2312">` 两种写法）；
//!   * `to_utf8()` 按 GB2312 码表把字节流转成 UTF-8。
//!
//! 码表是 `gbk_table.rs`（tools/gbk_table.py 生成），与
//! `tools/fontgen/fallback.py` 挑字形的来源一致：GB2312 一级 + 二级汉字与
//! 全角符号。GBK 扩展区（0x81..0xA0 行、0x40..0x7E 尾字节）不在表内——那要
//! 多 46 KB，而在普通网页上它只影响个别生僻字，这里统一答 '?'，不静默丢字。
//!
//! 纯字节逻辑，宿主机用例 scripts/browser-charset-selftest.rs 编译的就是这份。

/* The table is included by path so the host test can compile this file on its
 * own, without the rest of the no_std runtime: `cargo` builds the module under
 * the crate root, the test builds it as its own crate root. */
#[path = "gbk_table.rs"]
mod gbk_table;

use self::gbk_table::{FIRST_ROW, LAST_ROW, TABLE};

const COLS: usize = 94;

fn lower(c: u8) -> u8 {
    if c.is_ascii_uppercase() {
        c + 32
    } else {
        c
    }
}

fn is_ws(b: u8) -> bool {
    b == b' ' || b == b'\t' || b == b'\r' || b == b'\n'
}

fn trim(s: &[u8]) -> &[u8] {
    let mut a = 0usize;
    let mut b = s.len();
    while a < b && is_ws(s[a]) {
        a += 1;
    }
    while b > a && is_ws(s[b - 1]) {
        b -= 1;
    }
    &s[a..b]
}

fn ends_with_ci(s: &[u8], tail: &[u8]) -> bool {
    s.len() >= tail.len()
        && s[s.len() - tail.len()..]
            .iter()
            .zip(tail.iter())
            .all(|(a, b)| lower(*a) == lower(*b))
}

/// "gb2312" / "gbk" / "gb18030" / "x-gbk" / "csgb2312" / "cp936"：都按 GB2312
/// 码表读。GB18030 的超集部分解不出来（见文件头），但常见汉字一致。
pub fn is_gb_name(value: &[u8]) -> bool {
    let v = trim(value);
    let v = if v.len() >= 2 && (v[0] == b'"' || v[0] == b'\'') {
        trim(&v[1..v.len() - 1])
    } else {
        v
    };

    ends_with_ci(v, b"gb2312")
        || ends_with_ci(v, b"gbk")
        || ends_with_ci(v, b"gb18030")
        || ends_with_ci(v, b"cp936")
}

/// The value of the first `charset=` in `seg`, quoted or bare.
///
/// A bare value stops at `;`, `,`, whitespace, a quote or `>` - the characters
/// that separate it from the rest of a Content-Type value or a `<meta>` tag.
fn charset_value(seg: &[u8]) -> Option<&[u8]> {
    let mut i = 0usize;
    while i + 7 <= seg.len() {
        let hit = seg[i..i + 7]
            .iter()
            .zip(b"charset".iter())
            .all(|(a, b)| lower(*a) == *b);
        if !hit {
            i += 1;
            continue;
        }
        /* `accept-charset`, `data-charset`, `xcharset` are other names: the
         * word only declares an encoding when it stands alone. `<form
         * accept-charset="gbk">` on a UTF-8 page is about form submission, and
         * taking it as a page declaration turned every such page into mojibake. */
        if i > 0 {
            let p = seg[i - 1];
            if p.is_ascii_alphanumeric() || p == b'-' || p == b'_' {
                i += 7;
                continue;
            }
        }
        /* "charset" is only a parameter when an '=' follows it. Without one
         * ("charsets" in prose) the word is not a declaration at all. */
        let mut j = i + 7;
        while j < seg.len() && is_ws(seg[j]) {
            j += 1;
        }
        if j >= seg.len() || seg[j] != b'=' {
            i += 7;
            continue;
        }
        j += 1;
        while j < seg.len() && is_ws(seg[j]) {
            j += 1;
        }
        let quote = if j < seg.len() && (seg[j] == b'"' || seg[j] == b'\'') {
            let q = seg[j];
            j += 1;
            Some(q)
        } else {
            None
        };
        let value_start = j;
        while j < seg.len() {
            let c = seg[j];
            if let Some(q) = quote {
                if c == q {
                    break;
                }
            } else if is_ws(c) || c == b';' || c == b',' || c == b'>' || c == b'"' {
                break;
            }
            j += 1;
        }
        if j > value_start {
            return Some(&seg[value_start..j]);
        }
        i += 7;
    }
    None
}

fn eq_ci(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| lower(*x) == lower(*y))
}

/// First position of `needle` in `hay` at or after `from`, ASCII case-insensitive.
fn find_ci(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let last = hay.len() - needle.len();
    let mut i = from;
    while i <= last {
        if eq_ci(&hay[i..i + needle.len()], needle) {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Element name of `tag` (which starts at `<` and ends before `>`), and whether
/// it is an end tag.
fn tag_name(tag: &[u8]) -> (&[u8], bool) {
    let mut j = 1usize;
    let mut close = false;
    if j < tag.len() && tag[j] == b'/' {
        close = true;
        j += 1;
    }
    let s = j;
    while j < tag.len() && (tag[j].is_ascii_alphanumeric() || tag[j] == b'-' || tag[j] == b':') {
        j += 1;
    }
    (&tag[s..j], close)
}

/// Index of the `'>'` that closes the tag starting at `at`, or `None` when the
/// body is cut off inside the tag.
///
/// A quoted attribute value may contain `'>'` (`content="1 > 0"` is valid HTML).
/// Finding the nearest `'>'` cuts such a tag in the middle of the value, so
/// attributes after it - including `charset=` - were never seen: `<meta
/// name="x" content="a > b" charset=gbk>` was left undecoded and rendered as
/// mojibake. Track single and double quotes; only an unquoted `'>'` ends a tag.
fn tag_end(src: &[u8], at: usize) -> Option<usize> {
    if src.get(at) != Some(&b'<') {
        return None;
    }
    let mut quote = 0u8;
    let mut j = at + 1;
    while j < src.len() {
        let c = src[j];
        if quote != 0 {
            if c == quote {
                quote = 0;
            }
        } else if c == b'"' || c == b'\'' {
            quote = c;
        } else if c == b'>' {
            return Some(j);
        }
        j += 1;
    }
    None
}

/// Where the raw-text element named `name` closes, starting at `from` (just
/// past its start tag). Returns the index after the closing tag's `'>'`.
///
/// The old scan matched only the first four lowercase bytes of the name
/// (`<scri`, `<styl`, `<text`, `<titl`) and accepted any suffix, so `<title>x
/// </titlex><meta charset=gbk></title>` left title raw text early and treated
/// the `<meta>` text as a real declaration. Require the full element name and a
/// tag boundary (`>`, whitespace, or end of body) after it.
fn raw_text_end(src: &[u8], from: usize, name: &[u8]) -> Option<usize> {
    if name.is_empty() || from >= src.len() {
        return None;
    }
    let mut j = from;
    while j + 2 + name.len() <= src.len() {
        if src[j] == b'<'
            && src[j + 1] == b'/'
            && eq_ci(&src[j + 2..j + 2 + name.len()], name)
        {
            let boundary = j + 2 + name.len();
            let is_end = match src.get(boundary) {
                Some(&c) => c == b'>' || is_ws(c),
                None => true,
            };
            if is_end {
                let mut k = boundary;
                while k < src.len() && src[k] != b'>' {
                    k += 1;
                }
                return Some(if k < src.len() { k + 1 } else { src.len() });
            }
        }
        j += 1;
    }
    None
}

/// Attributes of a `<meta …>` tag that can carry an encoding declaration.
struct MetaAttrs<'a> {
    charset: Option<&'a [u8]>,
    http_equiv: Option<&'a [u8]>,
    content: Option<&'a [u8]>,
}

/// Parse the attributes of a start tag (the slice starts at `<` and ends before
/// `>`), keeping the first of the three attributes relevant to `<meta>`.
///
/// Scanning the whole tag for `charset=` is wrong: prose in another attribute
/// (`<meta name="description" content="charset=gbk 示例">`) or a refresh URL
/// (`<meta http-equiv="refresh" content="0;url=?charset=gbk">`) is not a page
/// encoding declaration and used to turn UTF-8 pages into mojibake. Attribute
/// names, quotes and unquoted values are parsed the way the HTML tokenizer
/// does; the encoding is then only taken from a real `charset` attribute or
/// from `content` of an `http-equiv="Content-Type"` pair.
fn meta_attrs(tag: &[u8]) -> MetaAttrs<'_> {
    let mut out = MetaAttrs { charset: None, http_equiv: None, content: None };
    let mut j = 1usize;
    while j < tag.len()
        && (tag[j].is_ascii_alphanumeric() || tag[j] == b'-' || tag[j] == b':')
    {
        j += 1;
    }
    while j < tag.len() {
        while j < tag.len() && (is_ws(tag[j]) || tag[j] == b'/') {
            j += 1;
        }
        if j >= tag.len() {
            break;
        }
        let name_start = j;
        while j < tag.len()
            && !is_ws(tag[j])
            && tag[j] != b'='
            && tag[j] != b'/'
            && tag[j] != b'>'
        {
            j += 1;
        }
        let name = &tag[name_start..j];
        if name.is_empty() {
            j += 1;
            continue;
        }
        while j < tag.len() && is_ws(tag[j]) {
            j += 1;
        }
        let mut value: &[u8] = b"";
        if j < tag.len() && tag[j] == b'=' {
            j += 1;
            while j < tag.len() && is_ws(tag[j]) {
                j += 1;
            }
            if j < tag.len() && (tag[j] == b'"' || tag[j] == b'\'') {
                let q = tag[j];
                j += 1;
                let value_start = j;
                while j < tag.len() && tag[j] != q {
                    j += 1;
                }
                value = &tag[value_start..j];
                if j < tag.len() {
                    j += 1;
                }
            } else {
                let value_start = j;
                while j < tag.len() && !is_ws(tag[j]) && tag[j] != b'>' {
                    j += 1;
                }
                value = &tag[value_start..j];
                /* `<meta charset=gbk/>`: the final slash is self-closing
                 * syntax, not part of the charset name. */
                if j == tag.len() && value.last() == Some(&b'/') && value.len() > 1 {
                    value = &value[..value.len() - 1];
                }
            }
        }
        if eq_ci(name, b"charset") {
            if out.charset.is_none() {
                out.charset = Some(value);
            }
        } else if eq_ci(name, b"http-equiv") {
            if out.http_equiv.is_none() {
                out.http_equiv = Some(value);
            }
        } else if eq_ci(name, b"content") {
            if out.content.is_none() {
                out.content = Some(value);
            }
        }
    }
    out
}

/// Page encoding declared by a real `<meta …>` start tag, if any.
fn meta_charset(tag: &[u8]) -> Option<&[u8]> {
    let attrs = meta_attrs(tag);
    if let Some(v) = attrs.charset {
        if !trim(v).is_empty() {
            return Some(v);
        }
    }
    if let Some(h) = attrs.http_equiv {
        if eq_ci(trim(h), b"content-type") {
            if let Some(c) = attrs.content {
                return charset_value(c);
            }
        }
    }
    None
}

/// Value of the first `Content-Type` header line in `head`, trimmed.
///
/// The header half of the decision must not search the whole response head for
/// `charset=`: any header field can contain that word. A `Link: <…?charset=gbk>`
/// or `X-Note: charset=utf-8` above `Content-Type: text/html` used to be read as
/// the page's encoding, either falsely turning a UTF-8 page into GBK or, worse,
/// stopping the `<meta>` fallback before a real `<meta charset=gb2312>` was
/// seen. Only the value of `Content-Type` declares a page encoding.
fn content_type(head: &[u8]) -> Option<&[u8]> {
    let mut at = 0usize;
    while at < head.len() {
        let rest = &head[at..];
        let len = rest.iter().position(|&c| c == b'\n').unwrap_or(rest.len());
        let mut line = &rest[..len];
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        if line.is_empty() {
            break; /* end of the response head */
        }
        if let Some(colon) = line.iter().position(|&c| c == b':') {
            if eq_ci(&line[..colon], b"content-type") {
                return Some(trim(&line[colon + 1..]));
            }
        }
        at += len + 1;
    }
    None
}

/// Does this response say it is GB2312/GBK?
///
/// The `Content-Type` header wins when it names a charset at all: a server that
/// says `charset=utf-8` and then sends GBK bytes is a server bug, and guessing
/// past the declaration would mis-read every UTF-8 page that merely *mentions*
/// a charset in its body. Only when the header is silent is the body's own
/// `<meta>` consulted.
///
/// Inside the body only a real `<meta …>` start tag counts, and the scan skips
/// comments and the raw text of `<script>`/`<style>`/`<textarea>`/`<title>`.
/// Anything looser reads attributes and source text as declarations: a UTF-8
/// page carrying `<form accept-charset="gbk">`, `<div data-charset=gbk>`,
/// `<!-- … charset=gbk -->` or a `"<meta charset=gbk>"` string in a script was
/// decoded as GBK, which turns the whole page into mojibake.
pub fn declared(head: &[u8], body: &[u8]) -> bool {
    if let Some(ct) = content_type(head) {
        if let Some(v) = charset_value(ct) {
            return is_gb_name(v);
        }
    }

    let end = body.len().min(4096);
    let body = &body[..end];
    let mut i = 0usize;
    while i < end {
        if body[i] != b'<' {
            i += 1;
            continue;
        }
        /* Comment: prose until `-->`, even if it is shaped like a tag. */
        if body[i..].starts_with(b"<!--") {
            match find_ci(body, b"-->", i + 4) {
                Some(p) => {
                    i = p + 3;
                    continue;
                }
                None => break,
            }
        }
        let Some(gt) = tag_end(body, i) else {
            break;
        };
        let tag = &body[i..gt];
        let (name, close) = tag_name(tag);
        /* Raw text elements: their content is text, not markup. */
        if !close
            && (eq_ci(name, b"script")
                || eq_ci(name, b"style")
                || eq_ci(name, b"textarea")
                || eq_ci(name, b"title"))
        {
            match raw_text_end(body, gt + 1, name) {
                Some(next) => {
                    i = next;
                    continue;
                }
                None => break,
            }
        }
        if !close && eq_ci(name, b"meta") {
            if let Some(v) = meta_charset(tag) {
                return is_gb_name(v);
            }
        }
        i = gt + 1;
    }
    false
}

fn push_byte(out: &mut [u8], n: &mut usize, b: u8) {
    if *n < out.len() {
        out[*n] = b;
        *n += 1;
    }
}

fn push_char(out: &mut [u8], n: &mut usize, cp: u32) {
    let Some(ch) = char::from_u32(cp) else {
        push_byte(out, n, b'?');
        return;
    };
    let mut enc = [0u8; 4];
    for b in ch.encode_utf8(&mut enc).as_bytes() {
        push_byte(out, n, *b);
    }
}

/// One GB2312 point, or 0 when the code space has no character there.
fn lookup(hi: u8, lo: u8) -> u32 {
    if hi < FIRST_ROW || hi > LAST_ROW || lo < 0xA1 {
        return 0;
    }
    let idx = (hi - FIRST_ROW) as usize * COLS + (lo - 0xA1) as usize;
    if idx >= TABLE.len() {
        return 0;
    }
    TABLE[idx] as u32
}

/// Transcode GB2312/GBK bytes to UTF-8 in `out`, returning the bytes written.
///
/// ASCII passes through untouched. A byte pair GB2312 does not define (a GBK
/// extension character, or a broken pair on the wire) becomes '?' rather than
/// disappearing: a missing character should look missing, not silently shorten
/// the sentence. A lead byte with no trail byte - the body was cut, or the
/// server sent half a character - is dropped.
pub fn to_utf8(src: &[u8], out: &mut [u8]) -> usize {
    let mut n = 0usize;
    let mut i = 0usize;

    while i < src.len() {
        /* A character is at most three bytes here (the table is BMP), so this
         * is what keeps a short output buffer from ending on half a character:
         * a cut sequence would be invalid UTF-8 and vanish in the painter. */
        if n + 3 > out.len() {
            break;
        }
        let hi = src[i];
        if hi < 0x80 {
            push_byte(out, &mut n, hi);
            i += 1;
            continue;
        }
        if hi == 0x80 {
            /* CP936's single-byte Euro. */
            push_char(out, &mut n, 0x20AC);
            i += 1;
            continue;
        }
        if hi > 0xFE {
            /* Not a lead byte in any GB encoding. */
            push_byte(out, &mut n, b'?');
            i += 1;
            continue;
        }
        if i + 1 >= src.len() {
            break;
        }
        let lo = src[i + 1];
        if !(0x40..=0xFE).contains(&lo) || lo == 0x7F {
            /* Not a two-byte character: drop the lead byte, keep reading. */
            push_byte(out, &mut n, b'?');
            i += 1;
            continue;
        }
        let cp = lookup(hi, lo);
        if cp == 0 {
            push_byte(out, &mut n, b'?');
        } else {
            push_char(out, &mut n, cp);
        }
        i += 2;
    }
    n
}
