//! 把同目录的 liburing_shim.so 写进 LD_PRELOAD。
//!
//! 应用的 seccomp 策略拒绝 io_uring_setup，libuv 建事件循环时却无条件探测它，于是
//! 应用里任何 node 脚本都会在事件循环初始化那一刻被 SIGSYS 杀掉。拦截那一层的
//! liburing_shim.so 与 libinkstone.so 同在应用的 native 库目录里，这里从本库自己的路径
//! 推出它的路径；LD_PRELOAD 只影响之后 exec 的子进程，应用自己不受影响，而 node 由谁
//! 提供都经过这一层。

use std::ffi::{CStr, CString};
use std::os::raw::c_void;

use crate::napi::ffi;
use crate::napi::log;

/// 同一目录下的拦截层名字。
const SHIM_NAME: &[u8] = b"liburing_shim.so";

/// 本库自己的路径。dladdr 收一个地址，这里给它一个落在本库里的函数。
fn own_path() -> Option<Vec<u8>> {
    let mut info = libc::Dl_info {
        dli_fname: core::ptr::null(),
        dli_fbase: core::ptr::null_mut(),
        dli_sname: core::ptr::null(),
        dli_saddr: core::ptr::null_mut(),
    };
    let address = install as *const () as *const c_void;
    // SAFETY: 地址落在本库的代码段里，info 是按 NDK 的布局给出的结构。
    let found = unsafe { libc::dladdr(address, &mut info) };
    if found == 0 || info.dli_fname.is_null() {
        log::line(
            log::Component::Shim,
            log::Level::Error,
            "dladdr failed, children keep the sandbox default errno",
        );
        return None;
    }
    // SAFETY: dladdr 成功时 filename 指向一个 NUL 结尾的路径，且活到进程结束。
    let path = unsafe { CStr::from_ptr(info.dli_fname) };
    Some(path.to_bytes().to_vec())
}

/// 去掉文件名那一段，留下目录（含结尾的斜杠）。没有斜杠说明这个路径没有目录。
fn directory_of(path: &[u8]) -> Option<&[u8]> {
    let slash = path.iter().rposition(|byte| *byte == b'/')?;
    Some(&path[..=slash])
}

/// 已有 LD_PRELOAD 时用冒号合并，空值当作没有。
fn set_preload(path: &[u8]) -> bool {
    let existing = ffi::environment(b"LD_PRELOAD").unwrap_or_default();
    let mut merged = path.to_vec();
    if !existing.is_empty() {
        merged.push(b':');
        merged.extend_from_slice(existing.as_bytes());
    }
    ffi::set_environment(b"LD_PRELOAD", &merged)
}

/// 库加载时就跑：shim 缺失只记一行日志，应用照旧能起来。
pub fn install() {
    let Some(own) = own_path() else {
        return;
    };
    let own_text = String::from_utf8_lossy(&own).into_owned();
    let Some(directory) = directory_of(&own) else {
        log::line(
            log::Component::Shim,
            log::Level::Error,
            &format!("{own_text} has no directory"),
        );
        return;
    };
    let mut shim = directory.to_vec();
    shim.extend_from_slice(SHIM_NAME);
    let shim_text = String::from_utf8_lossy(&shim).into_owned();
    let Ok(shim_c) = CString::new(shim.clone()) else {
        return;
    };
    // SAFETY: shim_c 是本进程里刚建好的 C 字符串。
    if unsafe { libc::access(shim_c.as_ptr(), libc::R_OK) } != 0 {
        log::line(
            log::Component::Shim,
            log::Level::Error,
            &format!("{shim_text} is missing, node children keep the sandbox default errno"),
        );
        return;
    }
    if set_preload(&shim) {
        log::line(
            log::Component::Shim,
            log::Level::Info,
            &format!("children preload {shim_text}"),
        );
    }
}
