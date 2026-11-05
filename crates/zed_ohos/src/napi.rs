//! libinkstone.so 的 NAPI 层。
//!
//! 这个库加载时做两件事：把同目录的 liburing_shim.so 写进 LD_PRELOAD，以及向引擎登记模块。
//! 引擎在 ArkTS 第一次 import 这个库时调 Init：先跑应答编码的自检，再登记 12 个导出。
//!
//! 自检失败与导出表登记不上都就地终止进程：两种情况的线上表现都是"没反应"，而一个
//! 只剩一半功能的进程比一个起不来的进程更难查。

mod app_env;
mod arkui;
mod backend;
mod exports;
mod ffi;
mod frame;
mod glue;
mod host_bridge;
mod input;
mod input_router;
mod log;
// 生成的绑定里名字都是 NDK 的写法，成员也有一批这一层用不到：放行这两条在模块这一层，
// 不必让每个使用点各写一遍。
#[allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code
)]
mod ndk;
mod probe;
mod protocol;
mod shim;
mod surface;
mod wrap;

use crate::napi::ffi::{Env, ValueRaw};

/// 导出表登记时用的模块名：与 ArkTS 侧 import 的库名一致。
const MODULE_NAME: &[u8] = b"inkstone\0";

/// 引擎在读模块之前调它。
unsafe extern "C" fn init(env: Env, exports: ValueRaw) -> ValueRaw {
    // 应答的 JSON 编码是这条通道上唯一手写的一层，错了对面只会解析失败，在设备上表现
    // 为"没反应"。编译期已经查过一遍，这里查的是真正编进库的这份代码。
    if let Some(name) = protocol::self_test() {
        log::line(
            log::INIT,
            log::ERROR,
            &format!("the query answer encoder failed its own check: {name}"),
        );
        abort();
    }
    if !glue::register(env, exports, exports::EXPORTS) {
        log::line(
            log::INIT,
            log::ERROR,
            "the export table could not be registered",
        );
        abort();
    }
    log::info(log::INIT, "module exported");
    exports
}

/// 就地终止。两个调用点都只在"继续跑也没有意义"时走到。
fn abort() -> ! {
    log::line(
        log::INIT,
        log::ERROR,
        "stopping the process: a half-working host is worse than one that never started",
    );
    // SAFETY: abort 不会返回。
    unsafe { ffi::abort() }
}

/// 模块描述：与旧 napi_module 的字段一一对应，版本 1、无标志、注册函数是 init。
static MODULE: ffi::NapiModule = ffi::NapiModule {
    version: 1,
    flags: 0,
    filename: std::ptr::null(),
    register_func: Some(init),
    modname: MODULE_NAME.as_ptr().cast(),
    priv_data: std::ptr::null_mut(),
    reserved: [std::ptr::null_mut(); 4],
};

/// 库加载时登记模块，并把后端的四件事交给 Backend。
///
/// 这两件事必须赶在后端加载之前：加载发生在第一个 surface 出现时，那时 Rust 侧必须已经
/// 拿到宿主表，否则窗口操作与查询都没有去处；而在那之前，node 子进程要先带上拦截层。
extern "C" fn register_entry_module() {
    shim::install();
    // SAFETY: 模块描述是静态存储期的，引擎只读它。
    unsafe { ffi::napi_module_register(&MODULE) };
    // 这张表是静态存储期的，活到进程结束；后端加载时按同一个顺序读它。
    backend::inkstone_backend_register_host_ops(host_bridge::host_ops());
}

/// 把登记函数放进 .init_array：动态链接器加载这个库时按段里的顺序调用它们，
/// 时机与 C++ 的 __attribute__((constructor)) 相同。
#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
static REGISTER: extern "C" fn() = register_entry_module;
