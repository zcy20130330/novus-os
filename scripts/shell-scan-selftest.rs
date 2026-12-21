//! 宿主机用例：nsh 顶层的行切分（`scan.rs`）。
//!
//! 直接编译 `apps/src/shell/scan.rs`（`run_line_with` 切语句、`run_statement`
//! 切管道、`has_bg_amp` 判后台、`parse::finish_subst` 找配对括号，四处共用
//! 的同一份代码），把每条输入喂进去比对切出来的结果。
//!
//! 要钉住的是同一类缺陷：「引号、反斜杠转义、`$( ... )` 是一整个不可拆的
//! 单元」。旧实现里
//!   * `scan_sep` 完全不认 `$( ... )`：`echo $(echo a; echo b)` 被从中间
//!     的 `;` 切成 `echo $(echo a` 和 `echo b)` 两条语句；
//!   * 三个切分器和 `has_bg_amp` 都不认反斜杠：`echo it\'s; echo done`
//!     丢掉第二条命令，`echo a\|b`、`echo a\&b` 在字面量处被切开；
//!   * `finish_subst` 不认引号和转义：`$(printf '%s' 'a)b')` 提前收尾。
//!
//! 编译方式见 scripts/shell-scan-selftest.sh。

#[path = "../apps/src/shell/scan.rs"]
#[allow(dead_code)]
mod scan;

use scan::{has_bg_amp, scan_pipe, scan_sep, sep_kind, skip_subst, trim};

fn split_stmts(line: &[u8]) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = Vec::new();
    let len = line.len();
    let mut pos = 0usize;
    loop {
        let (sep, next) = scan_sep(line, pos);
        let st = trim(&line[pos..sep]);
        if !st.is_empty() {
            out.push(st.to_vec());
        }
        if sep == len {
            break;
        }
        pos = next;
    }
    out
}

fn split_stages(stmt: &[u8]) -> Vec<Vec<u8>> {
    let mut r = [(0usize, 0usize); 8];
    let n = scan_pipe(stmt, &mut r);
    let mut out: Vec<Vec<u8>> = Vec::new();
    for i in 0..n {
        out.push(trim(&stmt[r[i].0..r[i].1]).to_vec());
    }
    out
}

fn show(v: &[Vec<u8>]) -> String {
    let parts: Vec<String> = v
        .iter()
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    parts.join("\u{241f}")
}

fn main() {
    let mut checks = 0u32;
    let mut fails = 0u32;

    /* ---- 1. 语句切分（scan_sep）---- */
    let sep_cases: &[(&str, &str)] = &[
        // 基线：普通 `;` / `&&` / `||`
        ("echo a; echo b", "echo a\u{241f}echo b"),
        ("echo a && echo b || echo c", "echo a\u{241f}echo b\u{241f}echo c"),
        ("echo \"a;b\"; echo c", "echo \"a;b\"\u{241f}echo c"),
        ("echo 'a;b' && echo c", "echo 'a;b'\u{241f}echo c"),
        // 引号里的转义引号不能提前收尾
        ("echo \"quoted \\\" ; still\"; ls", "echo \"quoted \\\" ; still\"\u{241f}ls"),
        // 转义的分隔符是字面量
        ("echo it\\'s; echo done", "echo it\\'s\u{241f}echo done"),
        ("echo a\\;b; echo c", "echo a\\;b\u{241f}echo c"),
        // $( ... ) 里的 ; 属于替换，不属于这一行
        ("echo $(echo a; echo b)", "echo $(echo a; echo b)"),
        ("echo $(echo a; echo b); echo c", "echo $(echo a; echo b)\u{241f}echo c"),
        ("echo a$(echo b; echo c)d; e", "echo a$(echo b; echo c)d\u{241f}e"),
        ("echo $(printf '%s' 'a;b'); ls", "echo $(printf '%s' 'a;b')\u{241f}ls"),
        ("echo \"$(echo a; echo b)\" | cat", "echo \"$(echo a; echo b)\" | cat"),
        ("echo $(echo $(echo a; echo b); echo c) && ls", "echo $(echo $(echo a; echo b); echo c)\u{241f}ls"),
        ("echo $(echo \"a;b\") ; ls", "echo $(echo \"a;b\")\u{241f}ls"),
        ("echo $(echo \"x\\\";y\") ; ls", "echo $(echo \"x\\\";y\")\u{241f}ls"),
        ("echo $((1+2)); ls", "echo $((1+2))\u{241f}ls"),
    ];
    for &(input, want) in sep_cases {
        checks += 1;
        let got = show(&split_stmts(input.as_bytes()));
        if got != want {
            fails += 1;
            println!("FAIL scan_sep input={:?}\n  want={:?}\n  got ={:?}", input, want, got);
        }
    }

    /* sep_kind 对 `;` / `&&` / `||` 的分类 */
    for &(line, at, want) in &[("a;b", 1usize, 1u8), ("a&&b", 1, 2), ("a||b", 1, 3), ("ab", 0, 0)] {
        checks += 1;
        let got = sep_kind(line.as_bytes(), at);
        if got != want {
            fails += 1;
            println!("FAIL sep_kind line={:?} at={} got={} want={}", line, at, got, want);
        }
    }

    /* ---- 2. 管道切分（scan_pipe）---- */
    let pipe_cases: &[(&str, &str)] = &[
        ("echo a | cat | wc -l", "echo a\u{241f}cat\u{241f}wc -l"),
        ("echo \"a|b\" | cat", "echo \"a|b\"\u{241f}cat"),
        ("echo a\\|b", "echo a\\|b"),
        ("echo a\\|\\|b", "echo a\\|\\|b"),
        ("echo \"x\\\" | y\" | cat", "echo \"x\\\" | y\"\u{241f}cat"),
        ("echo $(cat f | head -1) | wc -l", "echo $(cat f | head -1)\u{241f}wc -l"),
        ("echo $(printf '%s' 'a|b') | cat", "echo $(printf '%s' 'a|b')\u{241f}cat"),
        ("echo $(echo \"a|b\") | cat", "echo $(echo \"a|b\")\u{241f}cat"),
        ("echo $(echo $(echo a | cat) | cat) | wc -l", "echo $(echo $(echo a | cat) | cat)\u{241f}wc -l"),
        ("cat f | grep -E 'a|b' | wc -l", "cat f\u{241f}grep -E 'a|b'\u{241f}wc -l"),
    ];
    for &(input, want) in pipe_cases {
        checks += 1;
        let got = show(&split_stages(input.as_bytes()));
        if got != want {
            fails += 1;
            println!("FAIL scan_pipe input={:?}\n  want={:?}\n  got ={:?}", input, want, got);
        }
    }

    /* ---- 3. 后台 & 判定（has_bg_amp）---- */
    let amp_cases: &[(&str, bool)] = &[
        ("echo a &", true),
        ("echo a", false),
        ("echo '&'", false),
        ("echo \"a & b\"", false),
        ("echo a\\&b", false),
        ("echo $(echo a\\&b)", false),
        ("echo $(echo '&')", false),
        ("echo \"$(echo '&')\"", false),
        ("echo $(echo a)", false),
        ("ls /", false),
    ];
    for &(input, want) in amp_cases {
        checks += 1;
        let got = has_bg_amp(input.as_bytes());
        if got != want {
            fails += 1;
            println!("FAIL has_bg_amp input={:?} got={} want={}", input, got, want);
        }
    }

    /* ---- 4. 配对括号（skip_subst）---- */
    let sub_cases: &[(&str, i32)] = &[
        ("$(echo a)", -1),          // 收在最后一个字节
        ("$(echo a) tail", 8),      // 不是最后一个字节
        ("$(echo a) ; b", 8),
        ("$(echo \"a)b\")", -1),
        ("$(printf '%s' 'a)b')", -1),
        ("$(echo ')')", -1),
        ("$(echo $(echo a)b)", -1),
        ("$(echo a\\))", -1),       // 转义的 ) 不算
        ("$(echo a; echo b)", -1),
        ("$(echo a", -2),           // 未闭合
        ("$(echo \"a", -2),         // 引号未闭合
        ("$ (echo a)", -2),         // 不是 $(
        ("(echo a)", -2),
        ("$()", -1),
    ];
    for &(input, want) in sub_cases {
        checks += 1;
        let got = match skip_subst(input.as_bytes(), 0) {
            Some(idx) => {
                if idx + 1 == input.len() {
                    -1
                } else {
                    idx as i32
                }
            }
            None => -2,
        };
        if got != want {
            fails += 1;
            println!("FAIL skip_subst input={:?} got={} want={}", input, got, want);
        }
    }

    println!("[SHELL-SCAN-TEST] {} checks, {} failures", checks, fails);
    if fails > 0 {
        std::process::exit(1);
    }
}