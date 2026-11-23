//! 窗口的 surface 登记表：哪个窗口有哪个 surface、它的 ArkUI 对象，以及指针落在哪个窗口。
//!
//! 每个 surface 一条记录，表拥有它直到进程结束：ArkUI 把上下文的地址当用户数据交给节点
//! 事件，那个裸指针的寿命必须长于节点。释放时先摘表再放 ArkUI 对象，迟到的事件因此找
//! 不到它。
//!
//! 上下文整个住在这里（SurfaceContext）：ArkUI 的句柄、窗口状态、输入状态与按窗口限频的
//! 丢弃日志。节点的用户数据就是 SurfaceContext 盒子的地址，输入路由拿到它之后直接读写
//! 字段，中间不再有一份快照。
//!
//! ## 为什么这里有一把锁
//!
//! 这张表只由 ArkUI 线程访问，设备实测节点回调与输入回调的 tid 相同。那条前提成立，
//! 但它不再是唯一要担心的事——known()
//! 拿到地址之后调用方会解引用它，所以「表里还有没有它」与「这个地址还能不能用」必须是
//! 同一个判定。两件事合成一次，只有两种写法：同一条线程上排他，或者一把锁。这里选锁：
//! 代价是每次指针事件一次无竞争的加锁，换来的是摘表与判身份在同一段临界区里，迟到的事件
//! 不可能拿到一个刚被释放的地址。
//!
//! ## 锁外的调用
//!
//! with() 的闭包在锁内跑，所以它只碰这个上下文自己的字段。两类调用放到锁外：节点布局
//! 位置（NDK 那次同步查询会回到 layout，也可能回到这张表），以及交给后端的那些函数
//! 指针（后端是任意代码，回到表上就死锁）。事件的处理因此都先算成一个小结果，出了锁
//! 再发出去。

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

/// 一条触摸流当前判成了什么。
///
/// 判出来之前是 Unknown，那段时间里一个事件都不发：按下立刻发 PointerDown 的话，编辑器会
/// 把它当成一次点击并把光标挪过去，之后无论怎么改都晚了一步。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TouchIntent {
    Unknown = 0,
    Scroll = 1,
    Select = 2,
}

/// ArkUI 的 surface holder 句柄。
///
/// 盒子外面是裸指针，盒子里的类型说清了它归谁：holder 由本侧销毁，销毁动作写在 Drop
/// 里，调用点拿到的因此是一个有确定释放时机的值，凡是持有它的地方都要一并管住顺序。
pub struct Holder {
    raw: *mut ndk::OH_ArkUI_SurfaceHolder,
    /// 挂在这个 holder 上的回调。它要先摘再放，而 holder 自己要在它之后放，所以把
    /// 回调放在 holder 的字段里，由声明顺序决定这两步的先后。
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

    /// 把回调挂上去。之前挂的那个先摘掉，一个 holder 只认一条。
    pub fn attach(&mut self, callback: Callback) {
        self.remove_callback();
        arkui::surface_holder_add_callback(self.raw, callback.raw());
        self.callback = Some(callback);
    }

    /// 把这块 native window 交出去。回调里用它把窗口递给后端。
    pub fn native_window(&self) -> *mut c_void {
        arkui::surface_native_window(self.raw)
    }

    /// 让这个 holder 记住某个地址。节点的用户数据就是那个地址。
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

/// 一个 surface 的回调。三条事件各自对应后端的三个入口。
pub struct Callback {
    raw: *mut ndk::OH_ArkUI_SurfaceCallback,
}

impl Callback {
    /// 底下那个句柄。摘除与挂上都按它认。
    pub fn raw(&self) -> *mut ndk::OH_ArkUI_SurfaceCallback {
        self.raw
    }

    /// 建一个三条事件都挂好的回调；建不出来时给 None。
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
    /// holder 与它上面挂的回调归本侧销毁：没有它们就没法释放，关掉的窗口会把节点、
    /// holder 与回调留在进程里。回调住在 holder 的字段里，两者一起放。
    pub holder: Option<Holder>,
    pub content: ndk::ArkUI_NodeContentHandle,
    /// 节点在窗口里的位置（设备像素），指针坐标换算要用。每个事件都去问一次 ArkUI 是
    /// 输入线程上一次同步调用，所以只在会让它改变的时刻取：建 surface、area change、
    /// 窗口尺寸变化，以及指针事件到达时缓存还空着。
    pub window_position: Option<arkui::Position>,
    /// 最后一次指针位置（节点局部坐标，逻辑像素），合成点击时要用。
    pub last_x: f32,
    pub last_y: f32,
    /// 指针是否在这个窗口上方：收到过「在」是 true，「离开」是 false，还没收到过是 None。
    /// ArkUI 把这个节点的窗口里每个事件都交给它，包括指针并不在那个窗口上方时的事件，
    /// 所以只有指针在这里时才接受按下，而按下打开的这条流会一直开着直到它的抬起到达。
    /// 从来收不到 hover 的节点继续接受输入：那个事件是归属的唯一报告，不发它的设备不能
    /// 因此丢掉指针。
    pub hovered: Option<bool>,
    /// 一条按下开始的指针流是否还开着。
    pub held: bool,
    /// 这条触摸流打算做什么。手指按下的那一刻还看不出来：快些移动是滚动，按住不动超过
    /// 阈值是选中。在判出来之前一个事件都不发，否则编辑器会先把这次按下当成一次点击
    /// 处理掉，之后改不过来。
    pub touch_intent: TouchIntent,
    /// 按下时的位置（逻辑像素），判移动阈值与长按落点都要它。
    pub touch_start_x: f32,
    pub touch_start_y: f32,
    /// 上一次算过增量的位置，滚动每步都拿它做差。
    pub touch_last_x: f32,
    pub touch_last_y: f32,
    /// 按下的时刻，长按判定的起点。它只在 touch_active 为真时有意义。
    pub touch_down_ns: i64,
    /// 一条触摸流是否还在进行：按下置真，抬手或取消置假。
    ///
    /// 「还没开始」与「已经结束」在状态机里必须分开：长按的超时判定是每帧轮询的，两者
    /// 混在一起时，一次轻点结束之后它还会把这条早就结束的流判成长按。
    pub touch_active: bool,
    /// 丢弃类日志按窗口限频：一个窗口的洪流不能盖住另一个窗口的。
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

/// 按引用关系的顺序放 ArkUI 对象。
///
/// 顺序是 ABI 的一部分，写在类型上而不是调用点上：节点先注销它登记的十个事件，再从
/// content 上摘下来；holder 要在 callback 之后放，callback 又要在 holder 之前摘；最后
/// 才是节点自己。写成 Drop 之后，任何一条释放路径都不会漏掉其中一步，也不会把顺序写错。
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
        // holder 与挂在它上面的回调由 Holder 自己的 Drop 放掉；它在这里显式清掉，是为了
        // 让"先摘回调、再放 holder、最后放节点"这个顺序在读代码时看得见。
        self.holder = None;
        if !self.node.is_null() {
            arkui::node_dispose(self.node, entry_api());
        }
    }
}

/// 表里的一条：上下文住在它自己的盒子里，地址因此不随表增删而变。
struct Entry {
    context: Box<SurfaceContext>,
}

/// 一条记录里那个上下文的地址：节点的用户数据就是它。
fn address_of(entry: &Entry) -> *mut SurfaceContext {
    let context: &SurfaceContext = &entry.context;
    context as *const SurfaceContext as *mut SurfaceContext
}

struct Registry {
    entries: HashMap<Vec<u8>, Entry>,
    /// 表里那些上下文的地址。判身份只查这张集合，与摘表在同一把锁里。
    addresses: HashSet<usize>,
    /// 已经起来过几个 surface 的首帧。
    created: i32,
}

// 同上：表的全部内容都可以在锁的保护下跨线程交接。
unsafe impl Send for Registry {}

/// 这一层拥有的全部跨事件状态：surface 的登记表，以及缓存的显示密度。
struct Surfaces {
    registry: Mutex<Registry>,
    /// f32 的位模式；0 表示还没取过（密度总是大于 0）。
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

/// 表本身。锁里只做哈希表与几个字段的读写，没有会 panic 的代码；真出现了也要继续用
/// 同一张表，而不是把一次指针查询变成一次进程终止。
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

/// vp 与设备像素的换算系数。缓存密度，窗口可能换到另一块屏时由事件清掉。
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

/// 在表里取出这个上下文，在锁内跑一段只碰它自己字段的代码。
pub fn with<R>(
    context: *mut SurfaceContext,
    body: impl FnOnce(&mut SurfaceContext) -> R,
) -> Option<R> {
    if context.is_null() {
        return None;
    }
    let table = registry();
    if !table.addresses.contains(&(context as usize)) {
        // 已经被摘表：这个地址随时可能被后面的分配复用，碰它就是一次越界访问。
        return None;
    }
    // SAFETY: 地址在表里，对象住在它自己的盒子里，不会被搬动；锁在本函数返回之前一直
    // 握着，所以摘表与释放都排在这段代码之后。
    let state = unsafe { &mut *context };
    Some(body(state))
}

/// 重取节点在窗口里的位置，覆盖缓存。拿不到时缓存留空，坐标就不换算。
pub fn refresh_window_position(context: *mut SurfaceContext) {
    // 节点句柄在锁里取出来，NDK 那次同步调用在锁外做：它要把布局算一遍，不该让指针
    // 事件在它后面排队。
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
        // 位置还没取到过就取一次：布局算好之前建出来的 surface 在这里补上，与每个事件
        // 都现取的口径一致。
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

/// 传入的地址只有在表里才返回非空。
pub fn known(candidate: *mut c_void) -> *mut SurfaceContext {
    if candidate.is_null() {
        return std::ptr::null_mut();
    }
    // ArkUI 留着它拿到的裸指针，而被替换或已释放的上下文不在表里：解引用其中之一就是
    // 一次越界访问。判定与摘表共用同一把锁，所以走到这里的地址要么还在表里（释放还没
    // 开始），要么已经被摘掉（调用方拿到空指针）。
    if registry().addresses.contains(&(candidate as usize)) {
        candidate.cast()
    } else {
        std::ptr::null_mut()
    }
}

/// 这个窗口的 ArkUI 节点，发起拖拽要用它。没有这个窗口时是空指针。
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

/// 释放一个 surface：先摘表，再按引用关系的顺序放 ArkUI 对象。
///
/// 摘表与 known() 的判定共用同一把锁：摘掉之后任何迟到的节点事件都拿不到这个地址，
/// 而摘表发生在任何一个 ArkUI 对象被释放之前。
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
    // 摘表之后、放 ArkUI 对象之前，先告诉后端：只放掉 ArkUI 这一侧会让后端的 surface 表
    // 继续拿着这个 id 与一个已经不存在的 native window，它的窗口就一直留在列表里。
    backend::ohos_gpui_surface_destroyed(id.as_ptr());

    // ArkUI 的那几件由 SurfaceContext 的 Drop 按引用关系的顺序放掉：摘表之后这里
    // 只剩把盒子丢掉。
    drop(entry);
    log::info(
        log::Component::Surface,
        &format!("released id={}", id.to_string_lossy()),
    );
}

fn entry_api() -> *mut ndk::ArkUI_NativeNodeAPI_1 {
    arkui::node_api()
}

/// 节点登记的事件只有这一份：注册与注销都遍历它，两处不会各自漂移。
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

/// 对表里还活着的每个上下文跑一遍。回调只在调用期间有效，不能留下上下文指针。
///
/// 先把地址拷出来再逐个访问：访问者会一直调到后端去（长按超时那一路就是），而那一路
/// 有可能回到这张表上；握着表去调它就是把一次加锁变成一次死锁。
pub fn for_each(mut visit: impl FnMut(*mut SurfaceContext)) {
    let contexts: Vec<*mut SurfaceContext> = registry().entries.values().map(address_of).collect();
    for context in contexts {
        visit(context);
    }
}

/// 面板自己的刷新率是帧率的硬上界。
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

/// 按 holder 找回它那条记录，让调用方在锁内改。闭包只碰这个上下文自己的字段，外加
/// 首帧计数（那一格的判定也要与它自己的递增在同一段临界区里）。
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

/// surface 建好了：记下 native window。
unsafe extern "C" fn on_created(holder: *mut ndk::OH_ArkUI_SurfaceHolder) {
    report_display_refresh_rate();
    // native window 只有 holder 拿得到，而它只剩这一个时机需要取。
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

/// surface 变了尺寸之后该走哪一条。
enum Change {
    /// 进程里第一个 surface 的首帧。
    First(Vec<u8>, *mut c_void),
    /// 后来那些 surface 的首帧。
    Created(Vec<u8>, *mut c_void),
    /// 已经启动过的 surface 又变了尺寸。
    Resized(Vec<u8>),
    /// 还没有 native window：任何一侧都无事可做。
    Nothing,
}

/// surface 变了尺寸：第一幅启动后端主入口，之后的只报已建，已启动的再变则报尺寸变化。
unsafe extern "C" fn on_changed(holder: *mut ndk::OH_ArkUI_SurfaceHolder, width: u64, height: u64) {
    // 三种去向：这一次是首帧（跑后端主入口）、这个 surface 第一次出现（报已建）、
    // 已经启动过的又变尺寸（报尺寸变化）。判定在锁里做完，剩下的调用都在锁外。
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
        // 第一幅：跑后端主入口。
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

/// surface 销毁了。故意不当成「窗口没了」上报：surface 重建时这个回调也会触发，把重建
/// 当关闭会让窗口从此被移出列表、继续画进一个已经没了的 native window。真正的关闭由窗口
/// 自己的关闭事件报告。
unsafe extern "C" fn on_destroyed(holder: *mut ndk::OH_ArkUI_SurfaceHolder) {
    let name = with_holder(holder, |_, context| {
        context.id.to_string_lossy().into_owned()
    });
    if let Some(name) = name {
        log::info(log::Component::Surface, &format!("destroyed id={name}"));
    }
}
/// 建一个 surface；失败时留下日志并返回，不创建半成品。
pub fn create(env: *mut c_void, node_content: *mut c_void, id: &CStr) {
    let Some(content) = arkui::node_content_from_napi(env, node_content) else {
        log::error(log::Component::Surface, "get NodeContent failed");
        return;
    };
    if id.to_bytes().is_empty() {
        // 每个 surface 都由拥有它的窗口命名。没有名字的那个会拿走队列里随便一个 id，
        // 一个窗口因此画进了另一个窗口的 surface。
        log::error(
            log::Component::Surface,
            "createSurface called without an id",
        );
        return;
    }
    // 名字要交给 ArkUI 与后端，两处都收 C 字符串；这份副本由上下文自己持有。
    let Ok(name) = CString::new(id.to_bytes()) else {
        log::error(
            log::Component::Surface,
            &format!("createSurface: id {} holds a NUL", id.to_string_lossy()),
        );
        return;
    };
    // 在创建任何东西之前检查：提前返回时还没有节点与 holder，因此不会漏掉它们。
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

    // 不设这一段，帧控制就不知道这个 surface 想要快刷新，显示停在默认档位上。节点这条
    // 路要用 ArkUI 那一版调用。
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

    // 从这里开始句柄交给一个 SurfaceContext：后面任何一步失败都由它的 Drop 按顺序放掉，
    // 不再有"哪条失败路径漏掉了哪一步"这种问题。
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
    // 校验到这里全部通过，剩下的步骤不会再失败：帧循环从这一刻开始跑。提前启动的话，
    // 一次注定失败的调用也会把循环点起来，之后每帧都在画一张并不存在的 surface。
    frame::ensure_started();

    // 盒子已经分配好，之后 Box 本身在表里搬动也不会改变里面那个对象的地址。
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
    // 事件的序号没有人读：输入路由只看事件带来的那个上下文地址。
    for event in node_events() {
        arkui::node_register_event(node, node_api, event, 0, context.cast());
    }

    let added = arkui::node_content_add_node(content, node);
    log::info(
        log::Component::Surface,
        &format!("create id={} added={added}", id.to_string_lossy()),
    );
    // 节点进了树之后才有布局位置；这份缓存供指针事件读取，之后由 area change 与窗口
    // 尺寸变化刷新。
    refresh_window_position(context);
}
