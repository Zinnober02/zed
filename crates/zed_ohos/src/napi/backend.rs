//! 后端（gpui_ohos）在本库里的那些入口。
//!
//! 后端与这一层在同一个 libinkstone.so 里，符号在链接时就绑好了。这里按真实签名声明
//! 一遍，调用点直接调；签名与 crate::host_abi 里的定义逐项相同，编译器两处都比对。
//!
//! 每个入口都只做转发，不做空指针检查：后端不接受的参数，这一层也没有更好的处理办法。

use std::os::raw::c_char;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::napi::log;
use crate::napi::probe;

/// 后端回调宿主的四件事。定义在 gpui_ohos 里，这一层按它填表。
pub use gpui_ohos::HostOps;

/// 这一层拥有的全部跨事件状态：第一次加载之前登记进来的宿主表。
struct Backend {
    registered_host_ops: AtomicUsize,
}

static BACKEND: Backend = Backend {
    registered_host_ops: AtomicUsize::new(0),
};

// 后端的入口全在这个 crate 里：host_abi.rs 与 zed_ohos.rs 定义，这一层直接调。
// 它们在 gpui_ohos 与这一层之间不构成边界，所以既没有 extern 声明，也没有跨语言的数值转换。
pub use crate::host_abi::{
    ohos_gpui_host_event, ohos_gpui_key_event, ohos_gpui_key_pre_ime, ohos_gpui_long_press,
    ohos_gpui_pointer_down, ohos_gpui_pointer_move, ohos_gpui_pointer_move_at,
    ohos_gpui_pointer_up, ohos_gpui_scale, ohos_gpui_scroll, ohos_gpui_set_host_ops,
    ohos_gpui_set_root_dir, ohos_gpui_should_close_window, ohos_gpui_surface_created,
    ohos_gpui_surface_destroyed, ohos_gpui_surface_resized, ohos_gpui_tick,
};
pub use crate::ohos_gpui_app_main;

/// 在第一次加载之前登记这张表：加载完成后把它交给后端。
///
/// 早于加载登记是有意的——加载发生在第一个 surface 出现时，那时表必须已经在。
pub fn register_host_ops(ops: *const HostOps) {
    BACKEND
        .registered_host_ops
        .store(ops as usize, Ordering::Release);
}

/// 把登记进来的宿主表交给后端。第一个 surface 建起来之前调一次。
pub fn hand_over_host_ops() {
    let registered = BACKEND.registered_host_ops.load(Ordering::Acquire);
    if registered == 0 {
        return;
    }
    // SAFETY: 登记进来的那张表在 host_bridge.rs 里是静态存储期的，活到进程结束。
    unsafe { ohos_gpui_set_host_ops(registered as *const HostOps) };
}

/// Rust 侧那一行日志的出口。
///
/// 签名是 `extern "C"`，因为后端的回调类型（`gpui_ohos::LogFn`）就是这么定义的；这个库
/// 里没有第二个动态库去查这个名字，所以不需要 `no_mangle`。
///
/// 它不只是日志：以 input 或 frame 开头的两行还要追加进宿主指定的那个探针文件。
/// 三段延迟与帧间隔要按同一秒对齐，两半必须写进同一个文件。
pub extern "C" fn rust_log(message: *const c_char) {
    if message.is_null() {
        return;
    }
    // SAFETY: 消息是调用方给出的、NUL 结尾的 C 字符串。
    let text = unsafe { std::ffi::CStr::from_ptr(message) }.to_string_lossy();
    log::info(log::Component::Backend, &text);
    if text.starts_with("[input]") || text.starts_with("[frame]") {
        probe::append_line(&text);
    }
}
