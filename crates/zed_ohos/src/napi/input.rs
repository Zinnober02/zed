//! 节点事件的接收器。
//!
//! 登记给 ArkUI 的入口只能是一个裸函数指针，收在这里；它转交到 input_router 的分派。

use crate::napi::input_router;
use crate::napi::ndk;

/// 节点事件的接收器，登记给 ArkUI。事件带着它自己的上下文地址进来。
///
/// SAFETY: ArkUI 保证事件只在本次回调期间有效，转交之后不再留下指针。
pub unsafe extern "C" fn handle_node_event(event: *mut ndk::ArkUI_NodeEvent) {
    // SAFETY: 事件由 ArkUI 交来，调用期间有效；分派那一侧只读它。
    unsafe { input_router::dispatch_node_event(event) };
}

/// 这个入口的地址交给 ArkUI 登记。收成一个函数是为了让 surface.rs 不必写出裸指针类型。
pub fn node_event_receiver() -> Option<unsafe extern "C" fn(*mut ndk::ArkUI_NodeEvent)> {
    Some(handle_node_event)
}

/// 每拍 vsync 调一次的长按超时判定。
///
/// SAFETY: 这个入口不收指针，也没有跨过 FFI 的借用。
pub unsafe fn check_long_press() {
    // SAFETY: 同上。
    unsafe { input_router::check_long_press() };
}
