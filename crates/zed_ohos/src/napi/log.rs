//! 日志出口：组件名进 hilog 的 tag。
//!
//! 每一条日志都是拼好的文本，格式串固定为 "%{public}s"，隐私标记的语义与原来一致。

use std::ffi::CString;
use std::os::raw::c_char;

use crate::napi::ndk;

pub const INIT: i32 = 0;
pub const SHIM: i32 = 1;
pub const GLUE: i32 = 2;
pub const BACKEND: i32 = 3;
pub const SURFACE: i32 = 4;
pub const FRAME: i32 = 5;
pub const INPUT: i32 = 6;
pub const HOST: i32 = 7;
pub const ENV: i32 = 8;

pub const INFO: i32 = 0;
pub const WARN: i32 = 1;
pub const ERROR: i32 = 2;

const DOMAIN: u32 = 0x0A00;

/// 组件编号到 hilog 的 tag。认不出来的取 glue：日志不该因为这一层写错就消失。
fn tag(component: i32) -> &'static [u8] {
    match component {
        INIT => b"gpui_ohos.init\0",
        SHIM => b"gpui_ohos.shim\0",
        BACKEND => b"gpui_ohos.backend\0",
        SURFACE => b"gpui_ohos.surface\0",
        FRAME => b"gpui_ohos.frame\0",
        INPUT => b"gpui_ohos.input\0",
        HOST => b"gpui_ohos.host\0",
        ENV => b"gpui_ohos.env\0",
        _ => b"gpui_ohos.glue\0",
    }
}

/// 一行日志。文本里有 NUL 时整行丢掉：hilog 收的是 C 字符串，截断比丢掉更难查。
pub fn line(component: i32, level: i32, text: &str) {
    let Ok(c_text) = CString::new(text) else {
        return;
    };
    let level = match level {
        WARN => ndk::LOG_WARN,
        ERROR => ndk::LOG_ERROR,
        _ => ndk::LOG_INFO,
    };
    // SAFETY: tag 与格式串都是静态存储期的 C 字符串，文本是刚建好的那块，
    // 调用期间一直活着；%{public}s 只读它。
    unsafe {
        ndk::OH_LOG_Print(
            ndk::LOG_APP,
            level,
            DOMAIN,
            tag(component).as_ptr().cast::<c_char>(),
            c"%{public}s".as_ptr(),
            c_text.as_ptr(),
        )
    };
}

pub fn info(component: i32, text: &str) {
    line(component, INFO, text);
}

pub fn warn(component: i32, text: &str) {
    line(component, WARN, text);
}

pub fn error(component: i32, text: &str) {
    line(component, ERROR, text);
}
