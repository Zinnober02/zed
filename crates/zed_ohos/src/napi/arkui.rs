//! ArkUI NDK 的调用收在这里：输入事件、节点、surface 的三件、显示。
//!
//! 每个函数只做两件事：把 C API 的一次查询包成一次有名字的调用，把"取不到"变成空值
//! 或空指针，于是调用点不必逐个写 if (xxx != 0)。
//!
//! 句柄是裸指针，寿命由调用方（surface 那张表）持有；这一层不拥有任何句柄，所以
//! 每个函数都是无状态的。vsync 的那几件在 frame.rs，它自己管句柄。

use std::os::raw::{c_char, c_double, c_void};
use std::sync::OnceLock;

use crate::napi::ndk;

/// 节点在窗口里的位置（设备像素）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Position {
    pub x: i32,
    pub y: i32,
}

// ---- 输入事件 -----------------------------------------------------------------

pub fn input_action(event: *const ndk::ArkUI_UIInputEvent) -> i32 {
    // SAFETY: 事件由 ArkUI 交来，取值器只读它；调用点保证它在这一刻有效。
    unsafe { ndk::OH_ArkUI_UIInputEvent_GetAction(event) }
}

pub fn input_source(event: *const ndk::ArkUI_UIInputEvent) -> i32 {
    // SAFETY: 同上。
    unsafe { ndk::OH_ArkUI_UIInputEvent_GetSourceType(event) }
}

pub fn input_tool(event: *const ndk::ArkUI_UIInputEvent) -> i32 {
    // SAFETY: 同上。
    unsafe { ndk::OH_ArkUI_UIInputEvent_GetToolType(event) }
}

pub fn input_window_x(event: *const ndk::ArkUI_UIInputEvent) -> f32 {
    // SAFETY: 同上。
    unsafe { ndk::OH_ArkUI_PointerEvent_GetWindowX(event) }
}

pub fn input_window_y(event: *const ndk::ArkUI_UIInputEvent) -> f32 {
    // SAFETY: 同上。
    unsafe { ndk::OH_ArkUI_PointerEvent_GetWindowY(event) }
}

pub fn input_mouse_button(event: *const ndk::ArkUI_UIInputEvent) -> u32 {
    if event.is_null() {
        return 0;
    }
    // SAFETY: 事件非空。
    let button = unsafe { ndk::OH_ArkUI_MouseEvent_GetMouseButton(event) };
    // 与原来那处 static_cast 同一个换算：负值在无符号量里成为一个很大的数，调用点
    // 只按等值比较，不依赖它的符号。
    button as u32
}

pub fn input_axis_x(event: *const ndk::ArkUI_UIInputEvent) -> c_double {
    // SAFETY: 事件由 ArkUI 交来，取值器只读它。
    unsafe { ndk::OH_ArkUI_AxisEvent_GetHorizontalAxisValue(event) }
}

pub fn input_axis_y(event: *const ndk::ArkUI_UIInputEvent) -> c_double {
    // SAFETY: 同上。
    unsafe { ndk::OH_ArkUI_AxisEvent_GetVerticalAxisValue(event) }
}

pub fn input_axis_action(event: *const ndk::ArkUI_UIInputEvent) -> i32 {
    // SAFETY: 同上。
    unsafe { ndk::OH_ArkUI_AxisEvent_GetAxisAction(event) }
}

pub fn input_key_type(event: *const ndk::ArkUI_UIInputEvent) -> i32 {
    // SAFETY: 同上。键事件类型的底层是个 32 位整数，枚举与 int32 同宽。
    unsafe { ndk::OH_ArkUI_KeyEvent_GetType(event) }
}

pub fn input_key_code(event: *const ndk::ArkUI_UIInputEvent) -> i32 {
    // SAFETY: 同上。
    unsafe { ndk::OH_ArkUI_KeyEvent_GetKeyCode(event) }
}

pub fn input_unicode(event: *const ndk::ArkUI_UIInputEvent) -> u32 {
    // SAFETY: 同上。
    unsafe { ndk::OH_ArkUI_KeyEvent_GetUnicode(event) }
}

pub fn input_consume(event: *const ndk::ArkUI_UIInputEvent) {
    if event.is_null() {
        return;
    }
    // SAFETY: 事件非空；这个入口只写它自己的字段。
    unsafe { ndk::OH_ArkUI_KeyEvent_SetConsumed(event, true) };
}

pub fn input_event_time(event: *const ndk::ArkUI_UIInputEvent) -> i64 {
    if event.is_null() {
        return 0;
    }
    // SAFETY: 事件非空。
    unsafe { ndk::OH_ArkUI_UIInputEvent_GetEventTime(event) }
}

pub fn input_history_size(event: *const ndk::ArkUI_UIInputEvent) -> u32 {
    if event.is_null() {
        return 0;
    }
    // 非移动阶段一律返回 0，所以这里不必区分 touch 与 mouse。
    // SAFETY: 事件非空。
    unsafe { ndk::OH_ArkUI_PointerEvent_GetHistorySize(event) }
}

pub fn input_history_event_time(
    event: *const ndk::ArkUI_UIInputEvent,
    index: u32,
) -> i64 {
    if event.is_null() {
        return 0;
    }
    // SAFETY: 事件非空；越界的下标由 NDK 自己判，返回 0。
    unsafe { ndk::OH_ArkUI_PointerEvent_GetHistoryEventTime(event, index) }
}


// ---- 节点事件 -----------------------------------------------------------------

pub fn node_event_type(
    event: *mut ndk::ArkUI_NodeEvent,
) -> ndk::ArkUI_NodeEventType {
    if event.is_null() {
        return 0;
    }
    // SAFETY: 事件由 ArkUI 交来；调用点保证它在这一刻有效。
    unsafe { ndk::OH_ArkUI_NodeEvent_GetEventType(event) }
}

pub fn node_event_user_data(
    event: *mut ndk::ArkUI_NodeEvent,
) -> *mut c_void {
    if event.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: 事件非空。
    unsafe { ndk::OH_ArkUI_NodeEvent_GetUserData(event) }
}

pub fn node_event_input(
    event: *mut ndk::ArkUI_NodeEvent,
) -> *mut ndk::ArkUI_UIInputEvent {
    if event.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: 事件非空。
    unsafe { ndk::OH_ArkUI_NodeEvent_GetInputEvent(event) }
}

pub fn node_event_component(
    event: *mut ndk::ArkUI_NodeEvent,
) -> *mut ndk::ArkUI_NodeComponentEvent {
    if event.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: 事件非空。
    unsafe { ndk::OH_ArkUI_NodeEvent_GetNodeComponentEvent(event) }
}

// ---- 节点 ---------------------------------------------------------------------

/// 节点的 node API。取不到时给空指针，调用方据 Valid() 报一次错。
pub fn node_api() -> *mut ndk::ArkUI_NativeNodeAPI_1 {
    // 函数内的静态量：第一次用到时查一次，之后一直用同一个。查不到也照样记下来，
    // 不再重试。
    static API: OnceLock<usize> = OnceLock::new();
    let address = *API.get_or_init(|| {
        let name = c"ArkUI_NativeNodeAPI_1";
        // SAFETY: 名字是静态存储期的 C 字符串；变体编号是 NDK 的常量。
        let found =
            unsafe { ndk::OH_ArkUI_QueryModuleInterfaceByName(ndk::INKSTONE_NATIVE_NODE, name.as_ptr()) };
        found as usize
    });
    address as *mut ndk::ArkUI_NativeNodeAPI_1
}

/// 设一个属性。这一层内部用，调用点都已经判过空。
unsafe fn set_attribute(
    node: ndk::ArkUI_NodeHandle,
    api: *mut ndk::ArkUI_NativeNodeAPI_1,
    attribute: ndk::ArkUI_NodeAttributeType,
    item: &ndk::ArkUI_AttributeItem,
) {
    if api.is_null() || node.is_null() {
        return;
    }
    // SAFETY: api 是 ArkUI 交来的那套接口，node 是它自己建的节点，item 在本次调用里活着。
    unsafe {
        if let Some(set) = (*api).setAttribute {
            set(node, attribute, item);
        }
    }
}

/// 建一个节点。取不到 node API 或建不出来时给空句柄，调用方据 Valid 报一次错。
pub fn node_create(
    api: *mut ndk::ArkUI_NativeNodeAPI_1,
    kind: ndk::ArkUI_NodeType,
) -> ndk::ArkUI_NodeHandle {
    if api.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: api 是 ArkUI 交来的那套接口，非空。
    match unsafe { (*api).createNode } {
        Some(create) => unsafe { create(kind) },
        None => std::ptr::null_mut(),
    }
}

pub fn node_set_id(
    node: ndk::ArkUI_NodeHandle,
    api: *mut ndk::ArkUI_NativeNodeAPI_1,
    id: *const c_char,
) {
    if id.is_null() {
        return;
    }
    // 字符串是 AttributeItem 的 string 字段，节点只读它一次，所以这一次调用期间它必须活着；
    // 调用方给的指针在返回之前一直有效。
    let item = ndk::ArkUI_AttributeItem {
        value: std::ptr::null(),
        size: 0,
        string: id,
        object: std::ptr::null_mut(),
    };
    // SAFETY: 参数都在本次调用里有效。
    unsafe { set_attribute(node, api, ndk::INKSTONE_NODE_ID, &item) };
}

pub fn node_set_focusable(
    node: ndk::ArkUI_NodeHandle,
    api: *mut ndk::ArkUI_NativeNodeAPI_1,
) {
    let enabled = [ndk::ArkUI_NumberValue { i32_: 1 }];
    let item = ndk::ArkUI_AttributeItem {
        value: enabled.as_ptr(),
        size: 1,
        string: std::ptr::null(),
        object: std::ptr::null_mut(),
    };
    // SAFETY: item 与它引用的那个数组都活到本次调用结束。
    unsafe {
        set_attribute(node, api, ndk::INKSTONE_NODE_FOCUSABLE, &item);
        set_attribute(node, api, ndk::INKSTONE_NODE_DEFAULT_FOCUS, &item);
        set_attribute(node, api, ndk::INKSTONE_NODE_FOCUS_ON_TOUCH, &item);
    }
}

pub fn node_set_x_component_surface(
    node: ndk::ArkUI_NodeHandle,
    api: *mut ndk::ArkUI_NativeNodeAPI_1,
) {
    let kind = [ndk::ArkUI_NumberValue {
        i32_: ndk::INKSTONE_XCOMPONENT_TYPE_SURFACE as i32,
    }];
    let item = ndk::ArkUI_AttributeItem {
        value: kind.as_ptr(),
        size: 1,
        string: std::ptr::null(),
        object: std::ptr::null_mut(),
    };
    // SAFETY: item 与它引用的那个数组都活到本次调用结束。
    unsafe { set_attribute(node, api, ndk::INKSTONE_NODE_XCOMPONENT_TYPE, &item) };
}

pub fn node_register_event(
    node: ndk::ArkUI_NodeHandle,
    api: *mut ndk::ArkUI_NativeNodeAPI_1,
    event_type: ndk::ArkUI_NodeEventType,
    tag: u32,
    user: *mut c_void,
) {
    if api.is_null() || node.is_null() {
        return;
    }
    // SAFETY: api 非空，node 是它建的节点；user 的寿命由调用方保证（surface 表拥有它）。
    unsafe {
        if let Some(register) = (*api).registerNodeEvent {
            register(node, event_type, tag as i32, user);
        }
    }
}

pub fn node_unregister_event(
    node: ndk::ArkUI_NodeHandle,
    api: *mut ndk::ArkUI_NativeNodeAPI_1,
    event_type: ndk::ArkUI_NodeEventType,
) {
    if api.is_null() || node.is_null() {
        return;
    }
    // SAFETY: api 非空，node 是它建的节点。
    unsafe {
        if let Some(unregister) = (*api).unregisterNodeEvent {
            unregister(node, event_type);
        }
    }
}

pub fn node_add_event_receiver(
    node: ndk::ArkUI_NodeHandle,
    api: *mut ndk::ArkUI_NativeNodeAPI_1,
    receiver: Option<unsafe extern "C" fn(*mut ndk::ArkUI_NodeEvent)>,
) {
    if api.is_null() || node.is_null() {
        return;
    }
    // SAFETY: api 非空，node 是它建的节点；receiver 是进程里的一个函数，活到进程结束。
    unsafe {
        if let Some(add) = (*api).addNodeEventReceiver {
            add(node, receiver);
        }
    }
}

/// 节点在窗口里的位置（设备像素）。取不到时返回 false，out 不动。
fn layout_position_raw(
    node: ndk::ArkUI_NodeHandle,
    out: *mut Position,
) -> bool {
    if node.is_null() || out.is_null() {
        return false;
    }
    let mut offset = ndk::ArkUI_IntOffset { x: 0, y: 0 };
    // SAFETY: node 非空，offset 是本地的一块，调用期间一直活着。
    let result = unsafe { ndk::OH_ArkUI_NodeUtils_GetLayoutPositionInWindow(node, &mut offset) };
    if result != 0 {
        return false;
    }
    // SAFETY: out 由调用方给出，非空。
    unsafe {
        (*out).x = offset.x;
        (*out).y = offset.y;
    }
    true
}

/// 节点在窗口里的位置。取不到时给 None，调用方据此清掉缓存。
pub fn node_layout_position(node: ndk::ArkUI_NodeHandle) -> Option<Position> {
    let mut out = Position { x: 0, y: 0 };
    if layout_position_raw(node, &mut out) {
        Some(out)
    } else {
        None
    }
}

pub fn node_dispose(
    node: ndk::ArkUI_NodeHandle,
    api: *mut ndk::ArkUI_NativeNodeAPI_1,
) {
    if api.is_null() || node.is_null() {
        return;
    }
    // SAFETY: api 非空，node 是它建的节点，且只释放一次。
    unsafe {
        if let Some(dispose) = (*api).disposeNode {
            dispose(node);
        }
    }
}

// ---- surface 的 holder 与回调 --------------------------------------------------

/// holder 关联的那个 native window。回调里用它把窗口交给后端。
pub fn surface_native_window(
    holder: *mut ndk::OH_ArkUI_SurfaceHolder,
) -> *mut std::os::raw::c_void {
    if holder.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: holder 非空。
    unsafe { ndk::OH_ArkUI_XComponent_GetNativeWindow(holder) }.cast()
}

pub fn surface_holder_create(
    node: ndk::ArkUI_NodeHandle,
) -> *mut ndk::OH_ArkUI_SurfaceHolder {
    // SAFETY: 节点由 ArkUI 建，句柄非空时是一个有效节点。
    unsafe { ndk::OH_ArkUI_SurfaceHolder_Create(node) }
}

pub fn surface_holder_dispose(holder: *mut ndk::OH_ArkUI_SurfaceHolder) {
    if holder.is_null() {
        return;
    }
    // SAFETY: holder 非空，且只释放一次。
    unsafe { ndk::OH_ArkUI_SurfaceHolder_Dispose(holder) };
}

pub fn surface_holder_set_user_data(
    holder: *mut ndk::OH_ArkUI_SurfaceHolder,
    user: *mut c_void,
) {
    if holder.is_null() {
        return;
    }
    // SAFETY: holder 非空。
    unsafe { ndk::OH_ArkUI_SurfaceHolder_SetUserData(holder, user) };
}


pub fn surface_holder_add_callback(
    holder: *mut ndk::OH_ArkUI_SurfaceHolder,
    callback: *mut ndk::OH_ArkUI_SurfaceCallback,
) {
    if holder.is_null() || callback.is_null() {
        return;
    }
    // SAFETY: 两个指针都非空。
    unsafe { ndk::OH_ArkUI_SurfaceHolder_AddSurfaceCallback(holder, callback) };
}

pub fn surface_holder_remove_callback(
    holder: *mut ndk::OH_ArkUI_SurfaceHolder,
    callback: *mut ndk::OH_ArkUI_SurfaceCallback,
) {
    if holder.is_null() || callback.is_null() {
        return;
    }
    // SAFETY: 两个指针都非空。
    unsafe { ndk::OH_ArkUI_SurfaceHolder_RemoveSurfaceCallback(holder, callback) };
}

pub fn surface_callback_create() -> *mut ndk::OH_ArkUI_SurfaceCallback {
    // SAFETY: 建一个空的回调结构，失败时给空指针。
    unsafe { ndk::OH_ArkUI_SurfaceCallback_Create() }
}

pub fn surface_callback_dispose(
    callback: *mut ndk::OH_ArkUI_SurfaceCallback,
) {
    if callback.is_null() {
        return;
    }
    // SAFETY: 回调结构非空，且只释放一次。
    unsafe { ndk::OH_ArkUI_SurfaceCallback_Dispose(callback) };
}

pub fn surface_callback_set_created(
    callback: *mut ndk::OH_ArkUI_SurfaceCallback,
    on_created: Option<unsafe extern "C" fn(*mut ndk::OH_ArkUI_SurfaceHolder)>,
) {
    if callback.is_null() {
        return;
    }
    // SAFETY: 回调结构非空；on_created 是进程里的一个函数，活到进程结束。
    unsafe { ndk::OH_ArkUI_SurfaceCallback_SetSurfaceCreatedEvent(callback, on_created) };
}

pub fn surface_callback_set_changed(
    callback: *mut ndk::OH_ArkUI_SurfaceCallback,
    on_changed: Option<unsafe extern "C" fn(*mut ndk::OH_ArkUI_SurfaceHolder, u64, u64)>,
) {
    if callback.is_null() {
        return;
    }
    // SAFETY: 同上。
    unsafe { ndk::OH_ArkUI_SurfaceCallback_SetSurfaceChangedEvent(callback, on_changed) };
}

pub fn surface_callback_set_destroyed(
    callback: *mut ndk::OH_ArkUI_SurfaceCallback,
    on_destroyed: Option<unsafe extern "C" fn(*mut ndk::OH_ArkUI_SurfaceHolder)>,
) {
    if callback.is_null() {
        return;
    }
    // SAFETY: 同上。
    unsafe { ndk::OH_ArkUI_SurfaceCallback_SetSurfaceDestroyedEvent(callback, on_destroyed) };
}

// ---- NodeContent --------------------------------------------------------------

/// 从 createSurface 的参数取出来。取不到时 out 留空，返回 false。
pub fn node_content_from_napi(
    env: *mut c_void,
    value: *mut c_void,
    out: *mut ndk::ArkUI_NodeContentHandle,
) -> bool {
    if out.is_null() {
        return false;
    }
    let mut content: ndk::ArkUI_NodeContentHandle = std::ptr::null_mut();
    // SAFETY: env 与 value 是引擎交来的两个不透明指针，content 是本地的一块。
    let result = unsafe {
        ndk::OH_ArkUI_GetNodeContentFromNapiValue(
            env.cast::<ndk::napi_env__>(),
            value.cast::<ndk::napi_value__>(),
            &mut content,
        )
    };
    if result != 0 {
        return false;
    }
    // SAFETY: out 非空，由调用方给出。
    unsafe { *out = content };
    true
}

pub fn node_content_add_node(
    content: ndk::ArkUI_NodeContentHandle,
    node: ndk::ArkUI_NodeHandle,
) -> i32 {
    if content.is_null() || node.is_null() {
        return -1;
    }
    // SAFETY: 两个句柄都非空。
    unsafe { ndk::OH_ArkUI_NodeContent_AddNode(content, node) }
}

pub fn node_content_remove_node(
    content: ndk::ArkUI_NodeContentHandle,
    node: ndk::ArkUI_NodeHandle,
) {
    if content.is_null() || node.is_null() {
        return;
    }
    // SAFETY: 两个句柄都非空。
    unsafe { ndk::OH_ArkUI_NodeContent_RemoveNode(content, node) };
}

// ---- 显示 ---------------------------------------------------------------------

/// vp 与设备像素的换算系数；取不到时给 fallback。
pub fn display_density(fallback: f32) -> f32 {
    let mut density = 0.0f32;
    // SAFETY: density 是本地的一块。
    let result = unsafe { ndk::OH_NativeDisplayManager_GetDefaultDisplayDensityPixels(&mut density) };
    if result != ndk::INKSTONE_DISPLAY_MANAGER_OK || density <= 0.0 {
        return fallback;
    }
    density
}

/// 刷新率。取不到时返回 false，out 不动。
pub fn display_refresh_rate(out: *mut u32) -> bool {
    if out.is_null() {
        return false;
    }
    let mut rate = 0u32;
    // SAFETY: rate 是本地的一块。
    let result = unsafe { ndk::OH_NativeDisplayManager_GetDefaultDisplayRefreshRate(&mut rate) };
    if result != ndk::INKSTONE_DISPLAY_MANAGER_OK || rate == 0 {
        return false;
    }
    // SAFETY: out 非空，由调用方给出。
    unsafe { *out = rate };
    true
}


