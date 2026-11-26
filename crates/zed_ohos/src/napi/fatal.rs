//! 不可恢复的失败：就地终止进程，并且只在这一处终止。
//!
//! 判据是继续跑下去还有没有意义：模块没能登记、应答编码自检不过、引擎拒绝造一个值，
//! 这三种情况下进程活着但做不了任何事，而只剩一半功能的进程比起不来的进程难查得多。
//! 其余失败都可恢复，走 log 加返回，调用方拿到哨兵值继续。

use crate::napi::log;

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

/// 记下原因，然后就地终止。两行日志是有意的：第一行说出了什么事，第二行说为什么不再
/// 往下跑，只看其中一行都不足以判断。
pub fn stop(where_: Where, reason: &str) -> ! {
    log::line(component(where_), log::Level::Error, reason);
    log::line(
        component(where_),
        log::Level::Error,
        "stopping the process: a half-working host is worse than one that never started",
    );
    crate::napi::ffi::abort_now()
}
