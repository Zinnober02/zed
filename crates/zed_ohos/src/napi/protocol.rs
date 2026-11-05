//! 跨边界的编号、载荷形状，以及这一侧唯一的 JSON 编码。
//!
//! 查询应答这一个宿主事件由这一侧发出，它的编号与 protocol/host_codes.h 的 HostEvent
//! 逐条相同：两份写法由 inkstone-docs/scripts/tools/check-host-abis.py 比对，漂移在
//! 构建期就报出来。
//! 后端真正使用的 op 与 query 编号在 zed 的 crates/gpui_ohos/src/ohos/host.rs，那一侧
//! 由同一个脚本比对，这里不重复。
//!
//! 查询应答的形状是三段："<请求号>\t<状态码>\t<JSON 文档>"。前两段是十进制数，不含
//! 制表符，所以对面可以在前两个制表符处切开，剩下的整段都是答案；第三段是答案本身，
//! 按原样贴上去，不再包成 JSON 字符串。
//!
//! 编码规则只有这一份实现：引号写成 \"，反斜杠写成 \\，0x00-0x1F 写成 \u00XX，其余
//! 字节原样通过（JSON 允许 UTF-8 与 0x7F 直接出现）。两个自证也在这里——编译期一次
//! （换编译器或优化等级也不会静默变形），加载时再跑一次同一张用例表（那一次检查的是
//! 真正编进库的这份代码）。

/// 宿主事件的种类，只写这一侧会发的那一个。
///
/// 焦点与悬停的事件编号在 gpui_ohos 的 host::event 里，由 check-host-abis.py 与那张表
/// 逐条比对。每个编号因此只有一处权威。
pub mod event {
    /// 宿主对一次查询的应答："<请求号>\t<状态码>\t<JSON 文档>"。
    pub const QUERY_ANSWER: i32 = 10;
}

/// 跨边界的状态码：窗口操作的返回值，也是查询应答里那一段状态。
pub mod status {
    /// 受理了，并且有结果。
    pub const OK: i32 = 0;
    /// 没有窗口能接这件事：表里没有这个 id，也没有主窗口。
    pub const NO_WINDOW: i32 = -1;
    /// 页面已经离开，没有回调可叫。
    pub const PAGE_GONE: i32 = -2;
    /// 回调取不到，这次调用没有发生。
    ///
    /// 它与 PAGE_GONE 共用一个数字：对调用方两者是同一件事——不会有答案，也不必再等；
    /// 线上只认这个数，两个名字各说清自己这条路。
    pub const CALL_MISSING: i32 = -2;
    /// 没有拿到可以交回去的结果：窗口操作没能投进页面的队列，或者回调没有交出能读的文本。
    pub const NO_RESULT: i32 = -3;
    /// 请求号不可用：没有给出请求号，或者这个号已经有一个在等答案。
    pub const BAD_REQUEST: i32 = -5;
    /// 查询没能投进页面的队列，不会有答案。
    pub const DROPPED: i32 = -8;
    /// 后端没有宿主事件的出口，答案无处可送。
    pub const NO_CHANNEL: i32 = -10;
}

/// 没有答案可交时贴上去的那一段：载荷的第三段是一份 JSON 文档，null 就是"没有答案"。
pub const NULL_ANSWER: &[u8] = b"null";

/// 一份查询应答的载荷：三段，两个制表符隔开。
///
/// 第三段原样贴上，空答案写 null——空串会被对面当成一份合法的 JSON 文档读失败，
/// 而 null 是"没有答案"这个事实本身。
pub fn answer_payload(request: i32, code: i32, text: &[u8]) -> Vec<u8> {
    let mut payload = request.to_string().into_bytes();
    payload.push(b'\t');
    payload.extend_from_slice(code.to_string().as_bytes());
    payload.push(b'\t');
    if text.is_empty() {
        payload.extend_from_slice(NULL_ANSWER);
    } else {
        payload.extend_from_slice(text);
    }
    payload
}

/// 十六进制数字表：\u00XX 里那两个字符从它取。
const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// 编码后的长度：首尾引号占 2，其余每个字节最多占 6（\u00XX）。
pub const fn quoted_size(text: &[u8]) -> usize {
    let mut size = 2;
    let mut index = 0;
    while index < text.len() {
        let byte = text[index];
        if byte == b'"' || byte == b'\\' {
            size += 2;
        } else if byte < 0x20 {
            size += 6;
        } else {
            size += 1;
        }
        index += 1;
    }
    size
}

/// 把文本编码进 out（容量至少 quoted_size(text)），返回写进去的字节数。
///
/// 这是唯一一处编码规则；quote 只是给它一块刚好大的缓冲区。
pub const fn quote_into(text: &[u8], out: &mut [u8]) -> usize {
    let mut at = 0;
    out[at] = b'"';
    at += 1;
    let mut index = 0;
    while index < text.len() {
        let byte = text[index];
        if byte == b'"' {
            out[at] = b'\\';
            out[at + 1] = b'"';
            at += 2;
        } else if byte == b'\\' {
            out[at] = b'\\';
            out[at + 1] = b'\\';
            at += 2;
        } else if byte < 0x20 {
            out[at] = b'\\';
            out[at + 1] = b'u';
            out[at + 2] = b'0';
            out[at + 3] = b'0';
            out[at + 4] = HEX[((byte >> 4) & 0x0F) as usize];
            out[at + 5] = HEX[(byte & 0x0F) as usize];
            at += 6;
        } else {
            out[at] = byte;
            at += 1;
        }
        index += 1;
    }
    out[at] = b'"';
    at + 1
}

/// 把一段文本编码成 JSON 字符串字面量，引号包含在内。
pub fn quote(text: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; quoted_size(text)];
    let written = quote_into(text, &mut out);
    out.truncate(written);
    out
}

/// 一条用例：名字进日志，其余两项就是这两侧的约定。
struct Case {
    name: &'static str,
    text: &'static [u8],
    expected: &'static [u8],
}

/// 用例表：构造与解析两边的约定就是这几行，加一条等于改约定。
const CASES: &[Case] = &[
    Case {
        name: "empty",
        text: b"",
        expected: b"\"\"",
    },
    Case {
        name: "plain",
        text: b"abc",
        expected: b"\"abc\"",
    },
    Case {
        name: "quote",
        text: b"a\"b",
        expected: b"\"a\\\"b\"",
    },
    Case {
        name: "backslash",
        text: b"a\\b",
        expected: b"\"a\\\\b\"",
    },
    Case {
        name: "tab",
        text: b"a\tb",
        expected: b"\"a\\u0009b\"",
    },
    Case {
        name: "newline",
        text: b"a\nb",
        expected: b"\"a\\u000Ab\"",
    },
    Case {
        name: "carriage-return",
        text: b"a\rb",
        expected: b"\"a\\u000Db\"",
    },
    Case {
        name: "control",
        text: b"a\x01b",
        expected: b"\"a\\u0001b\"",
    },
    Case {
        name: "utf8",
        text: "\u{4e2d}\u{6587}".as_bytes(),
        expected: "\"\u{4e2d}\u{6587}\"".as_bytes(),
    },
    Case {
        name: "delete",
        text: b"a\x7Fb",
        expected: b"\"a\x7Fb\"",
    },
];

/// 自证用的缓冲区：最长的那条用例也远小于它，超了就当失败。
const SELF_TEST_BUFFER: usize = 128;

/// 一条用例在编译期求值一次：常量求值里没有堆，只能在定长缓冲上比。
const fn same_quoted(text: &[u8], expected: &[u8]) -> bool {
    if quoted_size(text) > SELF_TEST_BUFFER {
        return false;
    }
    let mut buffer = [0u8; SELF_TEST_BUFFER];
    let written = quote_into(text, &mut buffer);
    if written != expected.len() {
        return false;
    }
    let mut index = 0;
    while index < written {
        if buffer[index] != expected[index] {
            return false;
        }
        index += 1;
    }
    true
}

// 编译期自证：每次构建都会检查，失败就编不过。
const _: () = {
    let mut index = 0;
    while index < CASES.len() {
        assert!(
            same_quoted(CASES[index].text, CASES[index].expected),
            "the query answer encoder does not match its own cases"
        );
        index += 1;
    }
};

/// 加载时再跑一遍：静态断言过的是编译期的常量求值，这里过的是真正编进库的那份代码。
///
/// 全部通过时返回 None，否则返回失败的那个用例名。
pub fn self_test() -> Option<&'static str> {
    for case in CASES {
        if quote(case.text).as_slice() != case.expected {
            return Some(case.name);
        }
    }
    None
}



#[cfg(test)]
mod checks {
    use super::*;

    #[test]
    fn the_case_table_passes() {
        assert_eq!(self_test(), None);
    }

    #[test]
    fn the_answer_keeps_its_three_fields() {
        assert_eq!(answer_payload(7, 0, b"[1]").as_slice(), b"7\t0\t[1]");
        assert_eq!(answer_payload(7, -2, b"").as_slice(), b"7\t-2\tnull");
    }
}
