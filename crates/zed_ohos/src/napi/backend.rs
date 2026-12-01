//! 后端（gpui_ohos）在本库里的那些入口：把 ArkTS 侧送来的 C 字符串折成 Rust 的字符串，
//! 再转给 gpui_ohos。
//!
//! 后端与这一层在同一个 libinkstone.so 里，符号在链接时就绑好了。每个入口都只做转发：
//! 后端不接受的参数，这一层也没有更好的处理办法。

use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::napi::log;
use crate::napi::probe;

pub use crate::ohos_gpui_app_main;
pub use gpui_ohos::HostOps;

struct Backend {
    registered_host_ops: AtomicUsize,
}

static BACKEND: Backend = Backend {
    registered_host_ops: AtomicUsize::new(0),
};

fn cstr(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: the host passes NUL-terminated strings.
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .ok()
        .map(str::to_string)
}

fn text(ptr: *const c_char) -> String {
    cstr(ptr).unwrap_or_default()
}

pub fn ohos_gpui_set_root_dir(path: *const c_char) {
    if let Some(value) = cstr(path) {
        gpui_ohos::set_root_dir(&value);
    }
}

/// 问应用这个窗口能不能关；这个问题会跑应用自己的关闭处理，脏缓冲与工作区都靠它存下来。
pub fn ohos_gpui_should_close_window(id: *const c_char) -> bool {
    gpui_ohos::should_close_window(&text(id))
}

pub fn ohos_gpui_key_event(id: *const c_char, action: i32, code: i32, unicode: i32) {
    gpui_ohos::key_event(&text(id), action, code, unicode);
}

/// 返回 1 表示在输入法看到它之前就被消费掉了。
pub fn ohos_gpui_key_pre_ime(id: *const c_char, action: i32, code: i32, unicode: i32) -> i32 {
    i32::from(gpui_ohos::key_pre_ime(&text(id), action, code, unicode))
}

pub fn ohos_gpui_scale() -> f32 {
    gpui_ohos::scale()
}

pub fn ohos_gpui_surface_created(id: *const c_char, window: *mut c_void, width: u32, height: u32) {
    gpui_ohos::surface_created(&text(id), window, width, height);
}

pub fn ohos_gpui_surface_resized(id: *const c_char, width: u32, height: u32) {
    gpui_ohos::surface_resized(&text(id), width, height);
}

pub fn ohos_gpui_surface_destroyed(id: *const c_char) {
    gpui_ohos::surface_destroyed(&text(id));
}

pub fn ohos_gpui_tick() {
    gpui_ohos::tick();
}

pub fn ohos_gpui_pointer_down(id: *const c_char, x: f32, y: f32, button: u32) {
    gpui_ohos::pointer_down(&text(id), x, y, button);
}

/// 手指在 x,y 处按住超过了长按阈值。宿主只报这件事，把它当成双击是后端的决定。
pub fn ohos_gpui_long_press(id: *const c_char, x: f32, y: f32) {
    gpui_ohos::long_press(&text(id), x, y);
}

pub fn ohos_gpui_pointer_up(id: *const c_char, x: f32, y: f32, button: u32) {
    gpui_ohos::pointer_up(&text(id), x, y, button);
}

pub fn ohos_gpui_pointer_move(id: *const c_char, x: f32, y: f32) {
    gpui_ohos::pointer_move(&text(id), x, y);
}

/// 带时刻的移动。两个时刻都是 CLOCK_MONOTONIC 的纳秒，只用于把输入到画面的耗时切成段，
/// 缺了（0）就不打点。
pub fn ohos_gpui_pointer_move_at(
    id: *const c_char,
    x: f32,
    y: f32,
    device_ns: i64,
    arrival_ns: i64,
) {
    gpui_ohos::pointer_move_at(&text(id), x, y, device_ns, arrival_ns);
}

pub fn ohos_gpui_scroll(id: *const c_char, x: f32, y: f32, dx: f32, dy: f32, phase: i32) {
    gpui_ohos::scroll(&text(id), x, y, dx, dy, phase);
}

/// 安装宿主操作回调。
///
/// # Safety
///
/// 指针必须指向一份活到进程结束的 `HostOps`。
pub unsafe fn ohos_gpui_set_host_ops(ops: *const gpui_ohos::HostOps) {
    if ops.is_null() {
        return;
    }
    // SAFETY: the caller guarantees the HostOps outlives the process.
    gpui_ohos::set_host_ops(unsafe { *ops });
}

pub fn ohos_gpui_host_event(kind: i32, arg: *const c_char) {
    gpui_ohos::host_event(kind, &text(arg));
}

/// 在第一次加载之前登记这张表：加载发生在第一个 surface 出现时，那时表必须已经在。
pub fn register_host_ops(ops: *const HostOps) {
    BACKEND
        .registered_host_ops
        .store(ops as usize, Ordering::Release);
}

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
/// 签名是 `extern "C"`，因为后端的回调类型（`gpui_ohos::LogFn`）就是这么定义的。下去的不只是
/// 日志：以 input 或 frame 开头的两行还要追加进宿主指定的探针文件，三段延迟与帧间隔必须
/// 写进同一个文件才能在同一秒内。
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
