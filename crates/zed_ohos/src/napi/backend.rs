//! 后端（gpui_ohos）在本库里的那些入口。
//!
//! 后端与这一层在同一个 libinkstone.so 里，符号在链接时就绑好了。这里按真实签名声明
//! 一遍，调用点直接调；签名与 crate::host_abi 里的定义逐项相同，编译器两处都比对。
//!
//! 每个入口都只做转发，不做空指针检查：后端不接受的参数，这一层也没有更好的处理办法。

use std::os::raw::{c_char, c_void};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::napi::log;
use crate::napi::probe;

/// 后端回调宿主的四件事：窗口操作、查询、关窗答复、放弃查询。
///
/// 字段顺序是 ABI：host_bridge.rs 里那张表的字段顺序与这里逐项相同。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HostOps {
    /// 窗口与载荷是两个参数：拼成一个字符串曾让带分隔符的载荷送错窗口。
    pub window_op: Option<unsafe extern "C" fn(i32, *const c_char, *const c_char) -> i32>,
    /// 把查询交出去就返回；答案经 host event 与同一个请求号回来，负数表示没接。
    pub begin_query: Option<unsafe extern "C" fn(i32, *const c_char, *const c_char, i32) -> i32>,
    /// 平台对一次关窗询问的答复。
    pub answer_close: Option<unsafe extern "C" fn(*const c_char, bool)>,
    /// 调用方放弃了这次查询，选过的请求号可以忘掉。
    pub forget_query: Option<unsafe extern "C" fn(i32)>,
}

// 表里全是函数指针，可以在任何线程上读。
unsafe impl Send for HostOps {}
unsafe impl Sync for HostOps {}

/// 这一层拥有的全部跨事件状态：第一次加载之前登记进来的宿主表。
struct Backend {
    registered_host_ops: AtomicUsize,
}

static BACKEND: Backend = Backend {
    registered_host_ops: AtomicUsize::new(0),
};

// 后端导出的入口。
unsafe extern "C" {
    pub fn ohos_gpui_app_main(
        id: *const c_char,
        window: *mut c_void,
        width: u32,
        height: u32,
        log: gpui_ohos::LogFn,
    ) -> i32;
    pub fn ohos_gpui_tick();
    pub fn ohos_gpui_surface_created(
        id: *const c_char,
        window: *mut c_void,
        width: u32,
        height: u32,
    );
    pub fn ohos_gpui_surface_resized(id: *const c_char, width: u32, height: u32);
    pub fn ohos_gpui_surface_destroyed(id: *const c_char);
    pub fn ohos_gpui_pointer_down(id: *const c_char, x: f32, y: f32, button: u32);
    pub fn ohos_gpui_pointer_up(id: *const c_char, x: f32, y: f32, button: u32);
    pub fn ohos_gpui_pointer_move(id: *const c_char, x: f32, y: f32);
    pub fn ohos_gpui_pointer_move_at(
        id: *const c_char,
        x: f32,
        y: f32,
        device_ns: i64,
        arrival_ns: i64,
    );
    pub fn ohos_gpui_long_press(id: *const c_char, x: f32, y: f32);
    pub fn ohos_gpui_scroll(id: *const c_char, x: f32, y: f32, dx: f32, dy: f32, phase: i32);
    pub fn ohos_gpui_key_event(id: *const c_char, action: i32, code: i32, unicode: i32);
    pub fn ohos_gpui_key_pre_ime(id: *const c_char, action: i32, code: i32, unicode: i32) -> i32;
    pub fn ohos_gpui_set_root_dir(path: *const c_char);
    pub fn ohos_gpui_scale() -> f32;
    pub fn ohos_gpui_host_event(kind: i32, arg: *const c_char);
    pub fn ohos_gpui_should_close_window(id: *const c_char) -> bool;
    pub fn ohos_gpui_set_host_ops(ops: *const HostOps);
}

/// 在第一次加载之前登记这张表：加载完成后把它交给后端。
///
/// 早于加载登记是有意的——加载发生在第一个 surface 出现时，那时表必须已经在。
#[unsafe(no_mangle)]
pub extern "C" fn inkstone_backend_register_host_ops(ops: *const HostOps) {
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
/// 它不只是日志：以 input 或 frame 开头的两行还要追加进宿主指定的那个探针文件。
/// 三段延迟与帧间隔要按同一秒对齐，两半必须写进同一个文件。
#[unsafe(no_mangle)]
pub extern "C" fn inkstone_rust_log(message: *const c_char) {
    if message.is_null() {
        return;
    }
    // SAFETY: 消息是调用方给出的、NUL 结尾的 C 字符串。
    let text = unsafe { std::ffi::CStr::from_ptr(message) }.to_string_lossy();
    log::info(log::BACKEND, &text);
    if text.starts_with("[input]") || text.starts_with("[frame]") {
        probe::inkstone_probe_append_line(message);
    }
}
