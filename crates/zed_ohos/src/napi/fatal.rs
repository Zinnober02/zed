//! 不可恢复的失败：就地终止进程，并且只在这一处终止。
//!
//! 判据是"继续跑下去还有没有意义"，不是"这个错误严不严重"：
//!
//! - 判据成立的是这几类：模块没能登记（ArkTS 侧 import 拿到 undefined，之后每一次调用
//!   都是 TypeError）、应答编码自检不过（对面只会解析失败，设备上表现为没反应）、
//!   引擎拒绝造一个值（调用方没有替代值可用）。这三种情况下进程活着但做不了任何事，
//!   而"一个只剩一半功能的进程"比"一个起不来的进程"难查得多。
//! - 其余失败都可恢复：一次输入无效、一个该丢的事件、一次投递失败、一个后端拒绝的调用。
//!   这些走 log 加返回，调用方拿到哨兵值继续。

use crate::napi::log;

/// 终止总发生在最靠近出错那一层，而 init 与 glue 都可能走到。
fn component(where_: Where) -> log::Component {
    match where_ {
        Where::Init => log::Component::Init,
        Where::Glue => log::Component::Glue,
    }
}

/// 谁在终止。它只影响日志的 tag，不影响行为。
#[derive(Clone, Copy)]
pub enum Where {
    Init,
    Glue,
}

/// 记下原因，然后就地终止。
///
/// 两行日志是有意的：第一行说清出了什么事，第二行说清为什么不再往下跑。查的时候只
/// 看到其中一行都不足以判断。
pub fn stop(where_: Where, reason: &str) -> ! {
    log::line(component(where_), log::Level::Error, reason);
    log::line(
        component(where_),
        log::Level::Error,
        "stopping the process: a half-working host is worse than one that never started",
    );
    crate::napi::ffi::abort_now()
}
