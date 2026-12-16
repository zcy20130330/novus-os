//! 宿主机用例：GB2312/GBK 正文解码（`apps/src/charset.rs`，浏览器用的同一份）。
//!
//! 锁住两件事：
//!   1. `declared()` 只在响应头 / `<meta>` 里真有 charset=gb* 时才认 GB，头里
//!      声明的 charset 优先于正文，正文散文里的 "charset" 不算数；
//!   2. `to_utf8()` 把 GB2312 字节对（含符号区、一级/二级汉字、全角标点）
//!      转成正确 UTF-8，坏字节回 '?' 而不是静默消失，短缓冲不输出半个字。
//!
//! 期望值来自 Python 的 gb2312 编解码器（与码表生成脚本同一来源）。
//! 编译方式见 scripts/browser-charset-selftest.sh。

#[path = "../apps/src/charset.rs"]
mod charset;

use charset::{declared, is_gb_name, to_utf8};

struct Runner {
    checks: u32,
    fails: u32,
}

impl Runner {
    fn new() -> Runner {
        Runner { checks: 0, fails: 0 }
    }

    fn ok(&mut self, name: &str, cond: bool, detail: &str) {
        self.checks += 1;
        if !cond {
            self.fails += 1;
            println!("FAIL {name}: {detail}");
        }
    }

    fn decode(&mut self, name: &str, src: &[u8], want: &str) {
        let mut out = [0u8; 256];
        let n = to_utf8(src, &mut out);
        let got = &out[..n];
        let match_ok = got == want.as_bytes();
        let detail = format!(
            "输入 {:02X?} 得到 {:?}，期望 {:?}",
            src,
            String::from_utf8_lossy(got),
            want
        );
        self.ok(name, match_ok, &detail);
    }

    fn declare(&mut self, name: &str, head: &str, body: &str, want: bool) {
        let got = declared(head.as_bytes(), body.as_bytes());
        let detail = format!("头 {:?} 正文 {:?} 得到 {got}", head, body);
        self.ok(name, got == want, &detail);
    }
}

fn main() {
    let mut r = Runner::new();

    /* 1. ASCII 原样通过，GB2312 各段都能还原。 */
    r.decode("纯 ASCII", b"hello", "hello");
    r.decode("中文", &[0xD6, 0xD0, 0xCE, 0xC4, 0xB2, 0xE2, 0xCA, 0xD4], "中文测试");
    r.decode(
        "全角标点",
        &[0xC4, 0xE3, 0xBA, 0xC3, 0xA3, 0xAC, 0xCA, 0xC0, 0xBD, 0xE7, 0xA1, 0xA3],
        "你好，世界。",
    );
    r.decode("中英混排", &[0xD6, 0xD0, 0xCE, 0xC4, 0x20, 0x50, 0x48, 0x50], "中文 PHP");
    r.decode("两侧 ASCII", &[0x61, 0xD6, 0xD0, 0x62], "a中b");
    r.decode("二级汉字", &[0xF6, 0xCE], "鑫");
    r.decode("末行汉字", &[0xF7, 0xFE], "齄");
    r.decode("符号区空格", &[0xA1, 0xA1], "\u{3000}");
    r.decode("CP936 欧元", &[0x80], "\u{20AC}");

    /* 2. 解不出来的字节答 '?'，不吞字也不输出半个字。 */
    r.decode("GBK 扩展区", &[0x81, 0x40], "?");
    r.decode("孤立高位字节", &[0xD6], "");
    r.decode("尾字节非法", &[0xD6, 0x20], "? ");
    r.decode("0xFF 开头", &[0xFF], "?");

    /* 3. 输出缓冲不够时停在字符边界：不越界，也不输出残字节。 */
    let mut small = [0u8; 4];
    let n = to_utf8(&[0xD6, 0xD0, 0xCE, 0xC4], &mut small);
    let trimmed_ok = n <= small.len() && core::str::from_utf8(&small[..n]).is_ok();
    let detail = format!("写入 {n} 字节：{:02X?}", &small[..n]);
    r.ok("短缓冲不残字", trimmed_ok, &detail);

    /* 4. charset 名字。 */
    r.ok("gb2312", is_gb_name(b"gb2312"), "gb2312");
    r.ok("GBK 大写", is_gb_name(b"GBK"), "GBK");
    r.ok("gb18030", is_gb_name(b"gb18030"), "gb18030");
    r.ok("x-gbk", is_gb_name(b"x-gbk"), "x-gbk");
    r.ok("csgb2312", is_gb_name(b"csgb2312"), "csgb2312");
    r.ok("带引号", is_gb_name(b"\"gbk\""), "\"gbk\"");
    r.ok("utf-8 不是 GB", !is_gb_name(b"utf-8"), "utf-8");
    r.ok("big5 不是 GB", !is_gb_name(b"big5"), "big5");

    /* 5. 响应头优先，正文 <meta> 兜底。 */
    r.declare(
        "头 gb2312",
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=gb2312\r\n\r\n",
        "<html><body>x</body></html>",
        true,
    );
    r.declare(
        "头大写 GBK",
        "HTTP/1.1 200 OK\r\nCONTENT-TYPE: TEXT/HTML; CHARSET=GBK\r\n\r\n",
        "",
        true,
    );
    r.declare(
        "头 utf-8",
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\r\n",
        "",
        false,
    );
    r.declare(
        "头 utf-8 压过正文 meta",
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\r\n",
        "<meta charset=gbk>",
        false,
    );
    r.declare(
        "头没写 charset、meta 兜底",
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n",
        "<html><head><meta charset=gbk></head></html>",
        true,
    );
    /* 只有 Content-Type 能声明页面编码：别的响应头里出现 charset= 既不能
     * 抢在 Content-Type 前面，也不能挡住正文 <meta> 兜底。 */
    r.declare(
        "X 头里的 charset=utf-8 不挡 meta 兜底",
        "HTTP/1.1 200 OK\r\nX-Note: charset=utf-8\r\nContent-Type: text/html\r\n\r\n",
        "<head><meta charset=gb2312></head>",
        true,
    );
    r.declare(
        "Set-Cookie 里的 charset=gbk 不算编码",
        "HTTP/1.1 200 OK\r\nSet-Cookie: fmt=charset=gbk; Path=/\r\nContent-Type: text/html\r\n\r\n",
        "",
        false,
    );
    r.declare(
        "Link 头 URL 里的 charset=gbk 不算编码",
        "HTTP/1.1 200 OK\r\nLink: </style?charset=gbk>; rel=stylesheet\r\nContent-Type: text/html\r\n\r\n",
        "",
        false,
    );
    r.declare(
        "X 头 charset=utf-8 压不过真正的 Content-Type gbk",
        "HTTP/1.1 200 OK\r\nX-Note: charset=utf-8\r\nContent-Type: text/html; charset=gbk\r\n\r\n",
        "",
        true,
    );
    r.declare(
        "Content-Type 无空格冒号仍识别",
        "HTTP/1.1 200 OK\r\nContent-Type:text/html;charset=gb2312\r\n\r\n",
        "",
        true,
    );
    r.declare(
        "LF-only 头的 Content-Type gbk",
        "HTTP/1.1 200 OK\nContent-Type: text/html; charset=gbk\n\n",
        "",
        true,
    );
    r.declare(
        "头之后的正文行里的 charset 不算响应头",
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\nX-Note: charset=gbk\r\n",
        "<meta charset=gbk>",
        true,
    );
    r.declare(
        "meta 引号大写",
        "",
        "<HTML><HEAD><META CHARSET=\"GB2312\"></HEAD>",
        true,
    );
    r.declare(
        "http-equiv 写法",
        "",
        "<meta http-equiv=\"Content-Type\" content=\"text/html; charset=gb2312\">",
        true,
    );
    r.declare("big5 不认", "", "<meta charset=big5>", false);
    r.declare("没有声明", "", "<html><body>中文</body></html>", false);

    /* 6. 只有真的 <meta> 标签才声明编码：别的属性名、注释、脚本里的字符串
     * 都不是声明。这些以前都被当成 gb2312，把 UTF-8 页整页解码成乱码。 */
    r.declare(
        "accept-charset 不是页面编码",
        "",
        "<html><body><form accept-charset=\"gbk\"></form></body></html>",
        false,
    );
    r.declare(
        "头写 utf-8 时 accept-charset 也不改变判定",
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\r\n",
        "<form accept-charset=gbk>",
        false,
    );
    r.declare(
        "data-charset 属性不算",
        "",
        "<html><body><div data-charset=gbk>x</div></body></html>",
        false,
    );
    r.declare("注释里的 charset", "", "<!-- charset=gbk --><p>hi</p>", false);
    r.declare(
        "被注释掉的 meta",
        "",
        "<head><!-- <meta charset=gbk> --><meta charset=utf-8></head>",
        false,
    );
    r.declare(
        "script 里的 meta 字符串",
        "",
        "<head><script>var s=\"<meta charset=gbk>\";</script></head>",
        false,
    );
    r.declare(
        "style 里的 meta 字符串",
        "",
        "<head><style>/* <meta charset=gbk> */</style></head>",
        false,
    );
    r.declare(
        "textarea 里的 meta 文本",
        "",
        "<head><textarea><meta charset=gbk></textarea></head>",
        false,
    );
    /* 脚本过后仍要能认出紧跟着的真 meta。 */
    r.declare(
        "script 之后真 meta",
        "",
        "<head><script>x()</script><meta charset=gbk></head>",
        true,
    );
    /* 属性值引号里的 `>` 不是标签结束：以前按最近的 `>` 截断标签，
     * 排在它后面的 charset 整段看不到，GBK 页会被当 UTF-8 显示成乱码。 */
    r.declare(
        "meta 双引号属性里有 > 仍认 charset",
        "",
        "<meta name=\"x\" content=\"a > b\" charset=gbk>",
        true,
    );
    r.declare(
        "meta 单引号属性里有 > 仍认 charset",
        "",
        "<meta name='x' data-tip='1 > 0' charset='gb2312'>",
        true,
    );
    r.declare(
        "http-equiv 前有带 > 的属性",
        "",
        "<meta data-note=\"1 > 0\" http-equiv=\"Content-Type\" content=\"text/html; charset=gb2312\">",
        true,
    );
    r.declare(
        "带 > 属性的 utf-8 meta 不误判",
        "",
        "<meta name=\"x\" content=\"a > b\" charset=\"utf-8\">",
        false,
    );
    r.declare(
        "引号未闭合的 meta 不算声明",
        "",
        "<meta name=\"x > y charset=gbk>",
        false,
    );
    /* 只有属性名是 charset，或 http-equiv=Content-Type 的 content 才算声明。
     * 描述文本和 refresh URL 里出现 charset=gbk 不是页面编码。 */
    r.declare(
        "description 属性里的 charset 不算",
        "",
        "<meta name=\"description\" content=\"charset=gbk 示例页\">",
        false,
    );
    r.declare(
        "keywords 属性里的 charset 不算",
        "",
        "<meta name=\"keywords\" content=\"legacy charset=gb2312\">",
        false,
    );
    r.declare(
        "refresh URL 里的 charset 不算",
        "",
        "<meta http-equiv=\"refresh\" content=\"0;url=/next?charset=gbk\">",
        false,
    );
    r.declare(
        "attributes 里的伪 charset 不算",
        "",
        "<meta name=\"x\" data-note=\"charset=gbk\" data-charset=\"gbk\" content=\"a=b\">",
        false,
    );
    r.declare(
        "http-equiv 在 content 之后仍认",
        "",
        "<meta content=\"text/html; charset=gb2312\" http-equiv=\"Content-Type\">",
        true,
    );
    r.declare(
        "大小写与等号空白",
        "",
        "<META CHARSET = \" GBK \" >",
        true,
    );
    r.declare(
        "无引号自闭合 meta",
        "",
        "<meta charset=gbk/>",
        true,
    );
    r.declare(
        "refresh 的 http-equiv 不借 content",
        "",
        "<meta http-equiv=\"Content-Type\" content=\"1 > 0\">",
        false,
    );
    /* 原始文本元素的收尾必须写全名字：`</titlex>` / `</scriptx>` 不是结束，
     * 它们后面的假 meta 仍属于原始文本，不能被当成页面声明。 */
    r.declare(
        "title 里的 </titlex> 不算收尾",
        "",
        "<head><title>x</titlex><meta charset=gbk></title></head>",
        false,
    );
    r.declare(
        "script 里的 </scriptx> 不算收尾",
        "",
        "<head><script>x</scriptx><meta charset=gbk></script></head>",
        false,
    );
    r.declare(
        "textarea 里的 </textareax> 不算收尾",
        "",
        "<head><textarea>x</textareax><meta charset=gbk></textarea></head>",
        false,
    );
    r.declare(
        "script 收尾带空格后仍认 meta",
        "",
        "<head><script>x</script ><meta charset=gbk></head>",
        true,
    );
    r.declare(
        "title 收尾后仍认 meta",
        "",
        "<head><title>x</title><meta charset=gbk></head>",
        true,
    );
    r.declare(
        "属性值里的假 meta 不声明",
        "",
        "<div title=\"<meta charset=gbk>\">x</div>",
        false,
    );
    /* 头里的声明仍然压过正文里的一切（包括注释）。 */
    r.declare(
        "头 gb2312 压过正文注释",
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=gb2312\r\n\r\n",
        "<!-- charset=utf-8 --><p>x</p>",
        true,
    );
    /* 404 字节之外才出现的 meta 不参与（只扫开头）。 */
    r.declare("散文里的 charset", "", "<p>charset=gbk 是什么意思</p>", false);
    /* 404 字节之外才出现的 meta 不参与（只扫开头）。 */
    let mut far = vec![b' '; 5000];
    far.extend_from_slice(b"<meta charset=gbk>");
    let far_ok = !declared(b"", &far);
    r.ok("远处 meta 不算", far_ok, "5000 字节之后的 meta 被当成声明");

    println!("charset: {} checks, {} failures", r.checks, r.fails);
    if r.fails != 0 {
        std::process::exit(1);
    }
}
