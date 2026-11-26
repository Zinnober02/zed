//! 窗口的 surface 登记表：哪个窗口有哪个 surface、它的 ArkUI 对象，以及指针落在哪个窗口。
//!
//! 每个 surface 一条记录，表拥有它直到进程结束：ArkUI 把上下文的地址当用户数据交给节点
//! 事件，那个裸指针的寿命必须长于节点。
//!
//! known() 拿到地址之后调用方会解引用它，所以「表里还有没有它」与「这个地址还能不能用」
//! 必须是同一个判定，摘表与判身份因此处在同一段临界区里，迟到的事件不可能拿到一个刚被
//! 释放的地址。with() 的闭包在锁内跑、只碰这个上下文自己的字段；节点布局位置与交给后端
//! 的函数指针都在锁外调用，后端是任意代码，回到表上就会互相等待。

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::os::raw::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use crate::napi::arkui;
use crate::napi::backend;
use crate::napi::frame;
use crate::napi::log;
use crate::napi::ndk;
use crate::napi::wrap::RateLimit;

/// 主窗口的 id：没有指名窗口的命令都作用于它。
const MAIN_ID: &CStr = c"gpui_surface";

/// 丢弃类日志按窗口限频的窗口长度。
const DROPPED_INPUT_WINDOW: Duration = Duration::from_millis(1000);

/// 一条触摸流当前判成了什么。判出来之前是 Unknown，那段时间里一个事件都不发：按下立刻发
/// PointerDown 的话，编辑器会把它当成一次点击。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TouchIntent {
    Unknown = 0,
    Scroll = 1,
    Select = 2,
}

/// ArkUI 的 surface holder 句柄，由本侧销毁，销毁动作写在 Drop 里。
pub struct Holder {
    raw: *mut ndk::OH_ArkUI_SurfaceHolder,
    /// 挂在这个 holder 上的回调。它要先摘再放，所以放在 holder 的字段里，由声明顺序
    /// 决定这两步的先后。
    callback: Option<Callback>,
}

impl Holder {
    /// 底下那个句柄。表里按它找记录。
    pub fn raw(&self) -> *mut ndk::OH_ArkUI_SurfaceHolder {
        self.raw
    }

    /// 给一个节点建 holder；建不出来时给 None。
    pub fn create(node: ndk::ArkUI_NodeHandle) -> Option<Holder> {
        let raw = arkui::surface_holder_create(node);
        if raw.is_null() {
            return None;
        }
        Some(Holder {
            raw,
            callback: None,
        })
    }

    /// 从这个 holder 上把回调摘掉并放掉。卸下之后 holder 只剩自己。
    pub fn remove_callback(&mut self) {
        let Some(callback) = self.callback.take() else {
            return;
        };
        // 先摘再放：直接放掉会让 holder 拿着一个已经释放的回调。
        arkui::surface_holder_remove_callback(self.raw, callback.raw());
        drop(callback);
    }

    pub fn attach(&mut self, callback: Callback) {
        self.remove_callback();
        arkui::surface_holder_add_callback(self.raw, callback.raw());
        self.callback = Some(callback);
    }

    pub fn native_window(&self) -> *mut c_void {
        arkui::surface_native_window(self.raw)
    }

    pub fn set_user_data(&self, data: *mut c_void) {
        arkui::surface_holder_set_user_data(self.raw, data);
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        // 先摘回调再放 holder：反过来的话 holder 释放之后回调还挂在它上面。
        self.remove_callback();
        arkui::surface_holder_dispose(self.raw);
    }
}

pub struct Callback {
    raw: *mut ndk::OH_ArkUI_SurfaceCallback,
}

impl Callback {
    /// 底下那个句柄。摘除与挂上都按它认。
    pub fn raw(&self) -> *mut ndk::OH_ArkUI_SurfaceCallback {
        self.raw
    }

    pub fn create() -> Option<Callback> {
        let raw = arkui::surface_callback_create();
        if raw.is_null() {
            return None;
        }
        arkui::surface_callback_set_created(raw, Some(on_created));
        arkui::surface_callback_set_changed(raw, Some(on_changed));
        arkui::surface_callback_set_destroyed(raw, Some(on_destroyed));
        Some(Callback { raw })
    }
}

impl Drop for Callback {
    fn drop(&mut self) {
        arkui::surface_callback_dispose(self.raw);
    }
}

/// 一个窗口的 surface、它的 ArkUI 对象与全部输入状态。
pub struct SurfaceContext {
    /// 这个 surface 的名字。节点的用户数据就是这个盒子的地址，事件里靠它找回这一条。
    pub id: CString,
    /// 回调里拿到的 native window，交给后端。
    pub window: *mut c_void,
    /// 是否已经报过首帧：第一个跑后端主入口，其余的只报 surface 已建。
    pub started: bool,
    pub node: ndk::ArkUI_NodeHandle,
    /// holder 与它上面挂的回调归本侧销毁；回调住在 holder 的字段里，两者一起放。
    pub holder: Option<Holder>,
    pub content: ndk::ArkUI_NodeContentHandle,
    /// 节点在窗口里的位置（设备像素）。每个事件都去问一次 ArkUI 是输入线程上一次同步调用，
    /// 所以只在会让它改变的时刻取。
    pub window_position: Option<arkui::Position>,
    pub last_x: f32,
    pub last_y: f32,
    /// 指针是否在这个窗口上方，三态。ArkUI 把指针不在其上时的鼠标事件也交过来，所以只有
    /// 指针在这里时才接受按下。从来收不到 hover 的节点继续接受输入。
    pub hovered: Option<bool>,
    /// 一条按下开始的指针流是否还开着。
    pub held: bool,
    /// 这条触摸流打算做什么。手指按下的那一刻还看不出来：快些移动是滚动，按住不动超过
    /// 阈值是选中。
    pub touch_intent: TouchIntent,
    /// 按下时的位置（逻辑像素），判移动阈值与长按落点都要它。
    pub touch_start_x: f32,
    pub touch_start_y: f32,
    /// 上一次算过增量的位置，滚动每步都拿它做差。
    pub touch_last_x: f32,
    pub touch_last_y: f32,
    pub touch_down_ns: i64,
    /// 一条触摸流是否还在进行。
    ///
    /// 「还没开始」与「已经结束」必须分开：长按判定每帧轮询，混在一起时一次轻点结束之后
    /// 还会被再判成长按。
    pub touch_active: bool,
    pub dropped_input: RateLimit,
}

// 表里存的是 ArkUI 的句柄与几格状态；访问全在下面那把锁里，而这些句柄本身只在 ArkUI
// 线程上创建与使用。
unsafe impl Send for SurfaceContext {}

impl SurfaceContext {
    fn new(id: CString, content: ndk::ArkUI_NodeContentHandle) -> SurfaceContext {
        SurfaceContext {
            id,
            window: std::ptr::null_mut(),
            started: false,
            node: std::ptr::null_mut(),
            holder: None,
            content,
            window_position: None,
            last_x: 0.0,
            last_y: 0.0,
            hovered: None,
            held: false,
            touch_intent: TouchIntent::Unknown,
            touch_start_x: 0.0,
            touch_start_y: 0.0,
            touch_last_x: 0.0,
            touch_last_y: 0.0,
            touch_down_ns: 0,
            touch_active: false,
            dropped_input: RateLimit::new(DROPPED_INPUT_WINDOW),
        }
    }

    /// 到达这个节点的一次指针事件是否还可能属于这个窗口：只有「已经离开」能排除它。
    pub fn pointer_may_be_here(&self) -> bool {
        self.hovered != Some(false)
    }
}

/// 按引用关系的顺序放 ArkUI 对象：节点先注销它登记的事件，再从 content 上摘下来；holder
/// 在 callback 之后放。顺序写在类型上而不是调用点上，任何一条释放路径都不会漏掉其中一步。
impl Drop for SurfaceContext {
    fn drop(&mut self) {
        if !self.node.is_null() {
            for event in node_events() {
                arkui::node_unregister_event(self.node, entry_api(), event);
            }
            if !self.content.is_null() {
                arkui::node_content_remove_node(self.content, self.node);
            }
        }
        // holder 与回调由 Holder 自己的 Drop 放掉，这里显式清掉是为了让顺序在代码里看得见。
        self.holder = None;
        if !self.node.is_null() {
            arkui::node_dispose(self.node, entry_api());
        }
    }
}

struct Entry {
    context: Box<SurfaceContext>,
}

fn address_of(entry: &Entry) -> *mut SurfaceContext {
    let context: &SurfaceContext = &entry.context;
    context as *const SurfaceContext as *mut SurfaceContext
}

struct Registry {
    entries: HashMap<Vec<u8>, Entry>,
    /// 表里那些上下文的地址。判身份只查这张集合，与摘表在同一把锁里。
    addresses: HashSet<usize>,
    created: i32,
}

// 同上：表的全部内容都可以在锁的保护下跨线程交接。
unsafe impl Send for Registry {}

struct Surfaces {
    registry: Mutex<Registry>,
    density: AtomicU32,
}

static SURFACES: LazyLock<Surfaces> = LazyLock::new(|| Surfaces {
    registry: Mutex::new(Registry {
        entries: HashMap::new(),
        addresses: HashSet::new(),
        created: 0,
    }),
    density: AtomicU32::new(0),
});

/// 表本身。锁里只做哈希表与几个字段的读写；真中毒也要继续用同一张表。
fn registry() -> MutexGuard<'static, Registry> {
    SURFACES
        .registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 主窗口的 id：没有指名窗口的命令都作用于它。
pub fn main_id() -> &'static CStr {
    MAIN_ID
}

pub fn main_taken() -> bool {
    registry().entries.contains_key(MAIN_ID.to_bytes())
}

/// vp 与设备像素的换算系数，缓存密度，窗口换屏时由事件清掉。
pub fn density() -> f32 {
    let cached = SURFACES.density.load(Ordering::Relaxed);
    if cached != 0 {
        return f32::from_bits(cached);
    }
    let scale = backend::ohos_gpui_scale();
    let density = arkui::display_density(scale);
    SURFACES.density.store(density.to_bits(), Ordering::Relaxed);
    log::info(
        log::Component::Surface,
        &format!("density={density:.6} scale={scale:.6}"),
    );
    density
}

pub fn forget_density() {
    SURFACES.density.store(0, Ordering::Relaxed);
}

pub fn with<R>(
    context: *mut SurfaceContext,
    body: impl FnOnce(&mut SurfaceContext) -> R,
) -> Option<R> {
    if context.is_null() {
        return None;
    }
    let table = registry();
    if !table.addresses.contains(&(context as usize)) {
        // 已经被摘表：这个地址随时可能被复用。
        return None;
    }
    // SAFETY: 地址在表里，对象住在它自己的盒子里不会被搬动；锁一直握着，所以摘表与释放
    // 都排在这段代码之后。
    let state = unsafe { &mut *context };
    Some(body(state))
}

pub fn refresh_window_position(context: *mut SurfaceContext) {
    // 节点句柄在锁里取出来，NDK 那次同步调用在锁外做：它要把布局算一遍。
    let Some(node) = with(context, |state| state.node) else {
        return;
    };
    if node.is_null() {
        return;
    }
    let position = arkui::node_layout_position(node);
    with(context, |state| state.window_position = position);
}

/// vp -> GPUI 逻辑像素。
pub fn to_node_local(context: *mut SurfaceContext, x: &mut f32, y: &mut f32) {
    let known = with(context, |state| state.window_position.is_some()).unwrap_or(false);
    if !known {
        // 位置还没取到过就取一次：布局算好之前建出来的 surface 在这里补上。
        refresh_window_position(context);
    }
    let Some(position) = with(context, |state| state.window_position).flatten() else {
        return;
    };
    // 指针按 vp 报，布局偏移按 px 报：先都换成设备像素，再换成 GPUI 的逻辑像素。
    let scale = backend::ohos_gpui_scale();
    let density = density();
    *x = (*x * density - position.x as f32) / scale;
    *y = (*y * density - position.y as f32) / scale;
}

pub fn known(candidate: *mut c_void) -> *mut SurfaceContext {
    if candidate.is_null() {
        return std::ptr::null_mut();
    }
    // ArkUI 留着它拿到的裸指针，判定与摘表共用同一把锁：地址要么还在表里，要么已经被
    // 摘掉，调用方拿到空指针。
    if registry().addresses.contains(&(candidate as usize)) {
        candidate.cast()
    } else {
        std::ptr::null_mut()
    }
}

pub fn node_of(id: &CStr) -> ndk::ArkUI_NodeHandle {
    registry()
        .entries
        .get(id.to_bytes())
        .map_or(std::ptr::null_mut(), |entry| entry.context.node)
}

pub fn resized(id: &CStr, width: u32, height: u32) {
    let bytes = id.to_bytes();
    if !bytes.is_empty() && width > 0 && height > 0 {
        backend::ohos_gpui_surface_resized(id.as_ptr(), width, height);
    }
    // 新尺寸下节点在窗口里的位置可能跟着变（标题栏、避让区），缓存重取一次。
    let context = registry()
        .entries
        .get(bytes)
        .map_or(std::ptr::null_mut(), address_of);
    if !context.is_null() {
        refresh_window_position(context);
    }
}

/// 释放一个 surface：先摘表，再按引用关系的顺序放 ArkUI 对象。摘表与 known() 的判定共用
/// 同一把锁，所以任何迟到的节点事件都拿不到这个地址。
pub fn release(id: &CStr) {
    let entry = {
        let mut table = registry();
        let entry = table.entries.remove(id.to_bytes());
        if let Some(entry) = &entry {
            table.addresses.remove(&(address_of(entry) as usize));
        }
        entry
    };
    let Some(entry) = entry else {
        return;
    };
    // 摘表之后、放 ArkUI 对象之前先告诉后端，否则它的 surface 表会继续拿着一个已经不
    // 存在的 native window。
    backend::ohos_gpui_surface_destroyed(id.as_ptr());

    // ArkUI 的那几件由 SurfaceContext 的 Drop 按顺序放掉。
    drop(entry);
    log::info(
        log::Component::Surface,
        &format!("released id={}", id.to_string_lossy()),
    );
}

fn entry_api() -> *mut ndk::ArkUI_NativeNodeAPI_1 {
    arkui::node_api()
}

fn node_events() -> [ndk::ArkUI_NodeEventType; 10] {
    [
        ndk::INKSTONE_EVENT_KEY_PRE_IME,
        ndk::INKSTONE_EVENT_KEY,
        ndk::INKSTONE_EVENT_TOUCH,
        ndk::INKSTONE_EVENT_MOUSE,
        ndk::INKSTONE_EVENT_FOCUS,
        ndk::INKSTONE_EVENT_BLUR,
        ndk::INKSTONE_EVENT_AXIS,
        ndk::INKSTONE_EVENT_CLICK,
        ndk::INKSTONE_EVENT_HOVER,
        ndk::INKSTONE_EVENT_AREA_CHANGE,
    ]
}

/// 对表里还活着的每个上下文跑一遍。先把地址拷出来再逐个访问：访问者会一直调到后端去，
/// 而那一路有可能回到这张表上。
pub fn for_each(mut visit: impl FnMut(*mut SurfaceContext)) {
    let contexts: Vec<*mut SurfaceContext> = registry().entries.values().map(address_of).collect();
    for context in contexts {
        visit(context);
    }
}

fn report_display_refresh_rate() {
    let Some(rate) = arkui::display_refresh_rate() else {
        log::warn(log::Component::Surface, "refresh rate unavailable");
        return;
    };
    log::info(
        log::Component::Surface,
        &format!("default refresh rate={rate} Hz"),
    );
}

/// 按 holder 找回它那条记录，让调用方在锁内改。
fn with_holder<R>(
    holder: *mut ndk::OH_ArkUI_SurfaceHolder,
    body: impl FnOnce(&mut i32, &mut SurfaceContext) -> R,
) -> Option<R> {
    if holder.is_null() {
        return None;
    }
    let mut table = registry();
    let key = table
        .entries
        .iter()
        .find(|(_, entry)| {
            entry
                .context
                .holder
                .as_ref()
                .is_some_and(|held| held.raw() == holder)
        })
        .map(|(id, _)| id.clone())?;
    let Registry {
        entries, created, ..
    } = &mut *table;
    let entry = entries.get_mut(&key)?;
    Some(body(created, &mut entry.context))
}

unsafe extern "C" fn on_created(holder: *mut ndk::OH_ArkUI_SurfaceHolder) {
    report_display_refresh_rate();
    let found = with_holder(holder, |_, context| {
        context.window = context
            .holder
            .as_ref()
            .map_or(std::ptr::null_mut(), Holder::native_window);
        (context.id.to_string_lossy().into_owned(), context.window)
    });
    if let Some((name, window)) = found {
        log::info(
            log::Component::Surface,
            &format!("created id={name} window={window:p}"),
        );
    }
}

enum Change {
    First(Vec<u8>, *mut c_void),
    Created(Vec<u8>, *mut c_void),
    Resized(Vec<u8>),
    Nothing,
}

unsafe extern "C" fn on_changed(holder: *mut ndk::OH_ArkUI_SurfaceHolder, width: u64, height: u64) {
    // 三种去向：首帧跑后端主入口、第一次出现报已建、已启动过的再变报尺寸变化。判定在锁里
    // 做完，剩下的调用都在锁外。
    let Some(decision) = with_holder(holder, |created, context| {
        if !context.started && !context.window.is_null() {
            let first = *created == 0;
            *created += 1;
            context.started = true;
            let name = context.id.to_bytes().to_vec();
            if first {
                Change::First(name, context.window)
            } else {
                Change::Created(name, context.window)
            }
        } else if context.started {
            Change::Resized(context.id.to_bytes().to_vec())
        } else {
            Change::Nothing
        }
    }) else {
        return;
    };
    match decision {
        Change::First(name, window) => {
            log::info(
                log::Component::Surface,
                &format!(
                    "changed id={} {width}x{height}",
                    String::from_utf8_lossy(&name)
                ),
            );
            let Ok(name) = CString::new(name) else {
                return;
            };
            backend::hand_over_host_ops();
            // SAFETY: name 是本地建好的 C 字符串，活到这次调用结束；window 是这个
            // surface 交来的 native window；日志回调是进程里的一个函数。
            let rc = unsafe {
                backend::ohos_gpui_app_main(
                    name.as_ptr(),
                    window,
                    width as u32,
                    height as u32,
                    backend::rust_log,
                )
            };
            log::info(
                log::Component::Backend,
                &format!("ohos_gpui_app_main returned {rc}"),
            );
        }
        Change::Created(name, window) => {
            log::info(
                log::Component::Surface,
                &format!(
                    "changed id={} {width}x{height}",
                    String::from_utf8_lossy(&name)
                ),
            );
            let Ok(name) = CString::new(name) else {
                return;
            };
            backend::ohos_gpui_surface_created(name.as_ptr(), window, width as u32, height as u32);
        }
        Change::Resized(name) => {
            log::info(
                log::Component::Surface,
                &format!(
                    "changed id={} {width}x{height}",
                    String::from_utf8_lossy(&name)
                ),
            );
            let Ok(name) = CString::new(name) else {
                return;
            };
            backend::ohos_gpui_surface_resized(name.as_ptr(), width as u32, height as u32);
        }
        Change::Nothing => {}
    }
}

/// surface 销毁了。故意不当成「窗口没了」上报：surface 重建时这个回调也会触发，把重建当
/// 关闭会让窗口从此被移出列表。真正的关闭由窗口自己的关闭事件报告。
unsafe extern "C" fn on_destroyed(holder: *mut ndk::OH_ArkUI_SurfaceHolder) {
    let name = with_holder(holder, |_, context| {
        context.id.to_string_lossy().into_owned()
    });
    if let Some(name) = name {
        log::info(log::Component::Surface, &format!("destroyed id={name}"));
    }
}
pub fn create(env: *mut c_void, node_content: *mut c_void, id: &CStr) {
    let Some(content) = arkui::node_content_from_napi(env, node_content) else {
        log::error(log::Component::Surface, "get NodeContent failed");
        return;
    };
    if id.to_bytes().is_empty() {
        // 每个 surface 都由拥有它的窗口命名：没有名字的那个会拿走队列里随便一个 id，
        // 一个窗口因此画进另一个窗口的 surface。
        log::error(
            log::Component::Surface,
            "createSurface called without an id",
        );
        return;
    }
    let Ok(name) = CString::new(id.to_bytes()) else {
        log::error(
            log::Component::Surface,
            &format!("createSurface: id {} holds a NUL", id.to_string_lossy()),
        );
        return;
    };
    if registry().entries.contains_key(name.to_bytes()) {
        log::error(
            log::Component::Surface,
            &format!(
                "createSurface: id {} already has a context",
                id.to_string_lossy()
            ),
        );
        return;
    }
    let node_api = entry_api();
    if node_api.is_null() {
        log::error(log::Component::Surface, "no node API");
        return;
    }
    let node = arkui::node_create(node_api, ndk::INKSTONE_NODE_XCOMPONENT);
    if node.is_null() {
        log::error(log::Component::Surface, "createNode returned no node");
        return;
    }
    arkui::node_set_x_component_surface(node, node_api);
    arkui::node_set_id(node, node_api, name.as_ptr());
    arkui::node_set_focusable(node, node_api);

    // 不设这一段，帧控制就不知道这个 surface 想要快刷新。
    let (rate_min, rate_max, rate_expected) = frame::rate_range();
    let range = ndk::OH_NativeXComponent_ExpectedRateRange {
        min: rate_min,
        max: rate_max,
        expected: rate_expected,
    };
    // SAFETY: node 是刚建出来的节点，range 是本地的一块。
    let result = unsafe { ndk::OH_ArkUI_XComponent_SetExpectedFrameRateRange(node, range) };
    log::info(
        log::Component::Surface,
        &format!(
            "expected frame rate {rate_min}..{rate_max} expected={rate_expected} result={result}"
        ),
    );

    // 从这里开始句柄交给 SurfaceContext：任何一步失败都由它的 Drop 按顺序放掉。
    let mut entry = Box::new(SurfaceContext::new(name.clone(), content));
    entry.node = node;

    let Some(mut holder) = Holder::create(node) else {
        log::error(
            log::Component::Surface,
            &format!("no surface holder for {}", id.to_string_lossy()),
        );
        return;
    };
    let Some(callback) = Callback::create() else {
        log::error(
            log::Component::Surface,
            &format!("no surface callback for {}", id.to_string_lossy()),
        );
        return;
    };
    holder.attach(callback);
    entry.holder = Some(holder);
    // 校验到这里全部通过：帧循环从这一刻开始跑，提前启动会让每帧都在画一张并不存在的
    // surface。
    frame::ensure_started();

    let context: *mut SurfaceContext = &mut *entry;
    if let Some(held) = entry.holder.as_ref() {
        held.set_user_data(context.cast());
    }
    {
        let mut table = registry();
        table.addresses.insert(context as usize);
        table
            .entries
            .insert(name.to_bytes().to_vec(), Entry { context: entry });
    }

    arkui::node_add_event_receiver(
        node,
        node_api,
        crate::napi::input_router::node_event_receiver(),
    );
    for event in node_events() {
        arkui::node_register_event(node, node_api, event, 0, context.cast());
    }

    let added = arkui::node_content_add_node(content, node);
    log::info(
        log::Component::Surface,
        &format!("create id={} added={added}", id.to_string_lossy()),
    );
    // 节点进了树之后才有布局位置，这份缓存之后由 area change 与窗口尺寸变化刷新。
    refresh_window_position(context);
}
