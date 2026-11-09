//! 日志出口：组件名进 hilog 的 tag。
//!
//! 每一条日志都是拼好的文本，格式串固定为 "%{public}s"。

use std::ffi::CString;
use std::os::raw::c_char;

use crate::napi::ndk;

/// 日志属于哪一块。取值决定 hilog 的 tag。
#[derive(Clone, Copy)]
pub enum Component {
    Init,
    Shim,
    Glue,
    Backend,
    Surface,
    Frame,
    Input,
    Host,
    Env,
}

impl Component {
    fn tag(self) -> &'static [u8] {
        match self {
            Component::Init => b"gpui_ohos.init\0",
            Component::Shim => b"gpui_ohos.shim\0",
            Component::Glue => b"gpui_ohos.glue\0",
            Component::Backend => b"gpui_ohos.backend\0",
            Component::Surface => b"gpui_ohos.surface\0",
            Component::Frame => b"gpui_ohos.frame\0",
            Component::Input => b"gpui_ohos.input\0",
            Component::Host => b"gpui_ohos.host\0",
            Component::Env => b"gpui_ohos.env\0",
        }
    }
}

/// 一行日志的严重程度。
#[derive(Clone, Copy)]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    fn hilog(self) -> u32 {
        match self {
            Level::Info => ndk::LOG_INFO,
            Level::Warn => ndk::LOG_WARN,
            Level::Error => ndk::LOG_ERROR,
        }
    }
}

const DOMAIN: u32 = 0x0A00;

/// 一行日志。文本里有 NUL 时整行丢掉：hilog 收的是 C 字符串，截断比丢掉更难查。
pub fn line(component: Component, level: Level, text: &str) {
    let Ok(c_text) = CString::new(text) else {
        return;
    };
    // SAFETY: tag 与格式串都是静态存储期的 C 字符串，文本是刚建好的那块，
    // 调用期间一直活着；%{public}s 只读它。
    unsafe {
        ndk::OH_LOG_Print(
            ndk::LOG_APP,
            level.hilog(),
            DOMAIN,
            component.tag().as_ptr().cast::<c_char>(),
            c"%{public}s".as_ptr(),
            c_text.as_ptr(),
        )
    };
}

pub fn info(component: Component, text: &str) {
    line(component, Level::Info, text);
}

pub fn warn(component: Component, text: &str) {
    line(component, Level::Warn, text);
}

pub fn error(component: Component, text: &str) {
    line(component, Level::Error, text);
}
