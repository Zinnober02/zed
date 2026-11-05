//! 后端的入口：把 ArkTS 侧送来的 C 字符串折成 Rust 的字符串，再转给 gpui_ohos。
//!
//! 它们住在 zed_ohos 里而不是 gpui_ohos 里，因为折字符串这一步属于这一层。

use std::ffi::{CStr, c_char, c_void};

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

/// Ask the application whether this window may close.
///
/// The platform has to ask before a window closes: that question is what runs
/// the application's own close handling, which saves dirty buffers and takes the
/// window's workspace out of the session. Closing without asking removed the
/// window under the application's feet.
pub fn ohos_gpui_should_close_window(id: *const c_char) -> bool {
    gpui_ohos::should_close_window(&text(id))
}

pub fn ohos_gpui_key_event(id: *const c_char, action: i32, code: i32, unicode: i32) {
    gpui_ohos::key_event(&text(id), action, code, unicode);
}

/// Returns 1 to consume the event before the input method sees it.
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

/// 手指在 x,y 处按住超过了长按阈值。
///
/// 宿主只报这件事：这份触摸在编辑器眼里算双击（选中按住处的一个词）是后端的决定。
pub fn ohos_gpui_long_press(id: *const c_char, x: f32, y: f32) {
    gpui_ohos::long_press(&text(id), x, y);
}

pub fn ohos_gpui_pointer_up(id: *const c_char, x: f32, y: f32, button: u32) {
    gpui_ohos::pointer_up(&text(id), x, y, button);
}

pub fn ohos_gpui_pointer_move(id: *const c_char, x: f32, y: f32) {
    gpui_ohos::pointer_move(&text(id), x, y);
}

/// 带时刻的移动。两个时刻都是 CLOCK_MONOTONIC 的纳秒：设备侧由 MMI 打，到达时刻
/// 由宿主在回调入口读。它们只用于把输入到画面的耗时切成段，缺了（0）就不打点。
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

/// Install the host operation callbacks.
///
/// # Safety
///
/// The pointer must reference a HostOps that outlives the process.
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
