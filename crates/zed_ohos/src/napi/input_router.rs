//! 输入归一：触摸流与鼠标流共用一条 ArkUI 事件通道，四条规则把它们分开。
//!
//! 1. 一次物理鼠标点击也以触摸流到达，两条都分发会按下一次、抬起两次，所以要判定哪些
//!    事件属于同一次操作，把重复的那条丢掉；
//! 2. 手指按住不动时不会有事件，长按靠 vsync 每拍调一次的超时判定发现；
//! 3. 鼠标不一定送来配对的抬起，点击事件用最后位置补一个；
//! 4. 只有真的把事件交给后端的路径才请求一帧。
//!
//! 输入状态就住在 surface 登记表里（surface.rs 的 SurfaceContext）：节点事件带来的是那个
//! 上下文的地址，字段直接读写，没有第二份副本，也就没有「谁改了什么没写回」这件事。
//!
//! ## 锁
//!
//! 登记表那把锁不能跨过后端的函数指针：后端是任意代码，回到表上就死锁。所以每个分支都
//! 先在 surface::with 里把要改的字段改完、算出要发的那几个数，出了锁再调后端。

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_void};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use crate::napi::arkui;
use crate::napi::backend;
use crate::napi::ndk;
use crate::napi::probe;
use crate::napi::surface::{self, SurfaceContext, TouchIntent};
use crate::napi::wrap::RateLimit;
use crate::napi::{frame, host_bridge, log, protocol};

/// 宿主事件的种类编号：与 gpui_ohos 侧 host::event 的同名项逐字相同。
const HOST_EVENT_FOCUS: i32 = 2;
const HOST_EVENT_HOVER: i32 = 9;

/// 一条只有 真/假 的宿主事件：`{"id":"<id>","<field>":true}`。
///
/// 字段名取自 schema 生成的常量，不在这里手写字面量。
fn send_flag(id: *const c_char, kind: i32, field: &str, value: bool) {
    if id.is_null() {
        return;
    }
    // SAFETY: 调用点给的是本进程里一个 NUL 结尾的 C 字符串，调用期间一直活着。
    let id = unsafe { CStr::from_ptr(id) }.to_bytes();
    let mut payload = Vec::with_capacity(id.len() + field.len() + 32);
    payload.push(b'{');
    payload.extend_from_slice(b"\"id\":");
    payload.extend_from_slice(&protocol::quote(id));
    payload.push(b',');
    payload.push(b'"');
    payload.extend_from_slice(field.as_bytes());
    payload.extend_from_slice(b"\":");
    payload.extend_from_slice(if value { b"true" } else { b"false" });
    payload.push(b'}');
    host_bridge::send(kind, &payload);
}

/// 窗口拿到或失去焦点。
pub fn send_focus(id: *const c_char, focused: bool) {
    send_flag(id, HOST_EVENT_FOCUS, gpui_ohos::fields::FOCUSED, focused);
}

/// 指针进入或离开窗口。
pub fn send_hover(id: *const c_char, hovered: bool) {
    send_flag(id, HOST_EVENT_HOVER, gpui_ohos::fields::HOVERED, hovered);
}

/// 一次事件的处理现场：context 已经过了身份判定，id 也取好了。
struct Target {
    context: *mut SurfaceContext,
    /// surface id 的 C 字符串，这一侧拥有；活到本次事件处理结束。
    id: CString,
}

impl Target {
    /// 事件带来的上下文地址先过 known()：节点的寿命可能超过登记时拿到的上下文，碰一个
    /// 已经不在表里的就是 use-after-free。
    fn open(candidate: *mut c_void) -> Option<Target> {
        let context = surface::known(candidate);
        if context.is_null() {
            return None;
        }
        // id 是上下文里的 C 字符串，活到上下文被释放为止；事件处理期间它一定还在。
        let id = surface::with(context, |state| state.id.clone())?;
        Some(Target { context, id })
    }

    fn id(&self) -> &CStr {
        self.id.as_c_str()
    }

    /// 在这个上下文自己的字段上跑一段。闭包不碰表、不调后端。
    fn with<R>(&self, body: impl FnOnce(&mut SurfaceContext) -> R) -> Option<R> {
        surface::with(self.context, body)
    }
}

/// 悬停状态在线上的写法：-1 还没收到过，0 离开了，1 在上面。日志沿用这一套。
fn hovered_wire(hovered: Option<bool>) -> i32 {
    match hovered {
        None => -1,
        Some(false) => 0,
        Some(true) => 1,
    }
}

/// 拖动时移动事件成批到达（实测每批 40 条），而这个位置的每一行都是输入线程上一次同步的
/// hilog 调用。限频到每秒一行：排查时仍有按键与坐标的样本。
const MOUSE_REPORT_WINDOW: Duration = Duration::from_millis(1000);

/// 输入路由拥有的全部跨事件状态。
struct Input {
    /// 拖动那条路径的日志限频。
    mouse_report: RateLimit,
    /// 单调时钟的原点。长按只关心两个时刻的差值，两处都取自这一个。
    clock_start: Instant,
}

static INPUT: LazyLock<Input> = LazyLock::new(|| Input {
    mouse_report: RateLimit::new(MOUSE_REPORT_WINDOW),
    clock_start: Instant::now(),
});

fn state() -> &'static Input {
    &INPUT
}

/// 手指移动多远才算这条触摸是想滚动，逻辑像素。
///
/// 比它小的位移当抖动：按下时手心的一点移动不该让内容跳一下。
const TOUCH_SCROLL_SLOP: f32 = 8.0;

/// 按住多久算长按，纳秒。
const TOUCH_LONG_PRESS_NS: i64 = 500_000_000;

/// 滚动增量的阶段：0 开始、1 更新、2 结束。与后端 ohos_gpui_scroll 的约定一致。
const SCROLL_PHASE_BEGIN: i32 = 0;
const SCROLL_PHASE_UPDATE: i32 = 1;
const SCROLL_PHASE_END: i32 = 2;

/// 触摸路径发给后端的按键固定是 1（左键）：这条路径本来就不带按键。
const TOUCH_BUTTON: u32 = 1;

/// 单调时钟的纳秒。长按只关心两个时刻的差值，两处都取自这一个函数。
fn now_ns() -> i64 {
    i64::try_from(state().clock_start.elapsed().as_nanos()).unwrap_or(i64::MAX)
}

/// 被丢掉的一次输入也要留下痕迹，而事件是成串来的：一事件一行会把日志填满。间隔由窗口
/// 自己的限频器决定，一个窗口的洪流因此盖不住另一个窗口。
fn log_dropped(
    target: &Target,
    event_type: ndk::ArkUI_NodeEventType,
    action: i32,
    button: u32,
    tool: i32,
    held: bool,
) {
    let Some((allowed, hovered)) =
        target.with(|state| (state.dropped_input.allow(), state.hovered))
    else {
        return;
    };
    if !allowed {
        return;
    }
    log::info(
        log::INPUT,
        &format!(
            "dropped id={} type={} action={action} button={button} tool={tool} hover={} held={}",
            target.id().to_string_lossy(),
            event_type as i32,
            hovered_wire(hovered),
            if held { 1 } else { 0 }
        ),
    );
}

/// 事件是不是鼠标伪装的触摸。
///
/// 一次物理鼠标点击也以触摸流到达这里，流的 tool 是鼠标。两条都分发就会按下一次、抬起
/// 两次，编辑器的拖拽断言就是因此触发的。
fn is_mouse_disguised(source: i32, tool: i32) -> bool {
    source == ndk::INKSTONE_INPUT_SOURCE_MOUSE as i32
        || tool == ndk::INKSTONE_INPUT_TOOL_MOUSE as i32
        || tool == ndk::INKSTONE_INPUT_TOOL_TOUCHPAD as i32
}

/// 一批移动事件里被系统合掉的那几个原始点：有多少个、跨度多长。
///
/// 只测量，不再按点补喂。这两项是压缩比的直接证据——送达 120/s 而原始 620/s，说明系统
/// 替我们合掉了四分之三，剩下的密度已经等于一帧一个点；再按点喂回去，等于把作业数乘上
/// 五倍，而 120Hz 的屏幕从那些中间点里拿不到任何东西。
fn measure_batch(input: *mut ndk::ArkUI_UIInputEvent) -> (u32, i64) {
    let size = arkui::input_history_size(input);
    if size == 0 {
        return (0, 0);
    }
    let last_ns = arkui::input_history_event_time(input, size - 1);
    let first_ns = arkui::input_history_event_time(input, 0);
    let span_ns = if last_ns > first_ns {
        last_ns - first_ns
    } else {
        0
    };
    (size, span_ns)
}
/// 键事件：可选入口返回 0 表示不消费，所以只有真正消费了才调 Consume。
fn handle_key_event(
    raw: *mut ndk::ArkUI_NodeEvent,
    event_type: ndk::ArkUI_NodeEventType,
    id: &CStr,
) -> bool {
    let input = arkui::node_event_input(raw);
    if input.is_null() {
        // 无效：没有输入事件就没有键可转，后端一个字节也没收到，屏幕不会改变。
        return false;
    }
    let action = arkui::input_key_type(input);
    let code = arkui::input_key_code(input);
    let unicode = arkui::input_unicode(input) as i32;
    if event_type == ndk::INKSTONE_EVENT_KEY_PRE_IME {
        // 可选入口缺省返回 0（不消费），调用点不必判空。
        // SAFETY: id 是 NUL 结尾的 C 字符串，活到本次调用结束；签名取自同一张宿主表，缺省那一份不消费。
        let consumed =
            unsafe { backend::ohos_gpui_key_pre_ime(id.as_ptr(), action, code, unicode) };
        if consumed != 0 {
            arkui::input_consume(input);
        }
    } else {
        // SAFETY: id 同上；这个入口没有返回值，调用点不必判空。
        unsafe { backend::ohos_gpui_key_event(id.as_ptr(), action, code, unicode) };
    }
    true
}

/// 把一次触摸位移换成滚动增量。
///
/// 符号按 GPUI 的约定：正值是内容向下走、看到更早的内容（editor/src/element/mouse.rs 里
/// 的 scroll_position.y - delta.y）。手指下滑时内容应当跟着下滑，所以位移本身的方向就是
/// 增量的方向，不翻。滚轮那条路要翻，是因为系统已经按自然滚动偏好作用过一次。
fn emit_touch_scroll(target: &Target, x: f32, y: f32, phase: i32) {
    // 增量的计算要读写 touch_last_x/touch_last_y，所以它在锁里做；算出来的两个数出了锁
    // 交给后端。
    let Some((dx, dy)) = target.with(|state| {
        let dx = x - state.touch_last_x;
        let dy = y - state.touch_last_y;
        state.touch_last_x = x;
        state.touch_last_y = y;
        (dx, dy)
    }) else {
        return;
    };
    if dx == 0.0 && dy == 0.0 && phase != SCROLL_PHASE_END {
        return;
    }
    // 滚动增量按 vp 报；换成 GPUI 的逻辑像素。
    let ratio = surface::density() / unsafe { backend::ohos_gpui_scale() };
    let id = target.id().as_ptr();
    // SAFETY: id 是 NUL 结尾的 C 字符串，活到本次调用结束。
    unsafe { backend::ohos_gpui_scroll(id, x, y, dx * ratio, dy * ratio, phase) };
}

/// 按下之后、判出意图之前，这条流该不该变成滚动或者长按。
///
/// 两者互斥且不可逆：一旦开始滚动，再按住不动也不会变成选中。
fn resolve_touch_intent(target: &Target, x: f32, y: f32) {
    let Some(resolved) = target.with(|state| {
        let dx = x - state.touch_start_x;
        let dy = y - state.touch_start_y;
        let travelled = (dx * dx + dy * dy).sqrt();
        if travelled >= TOUCH_SCROLL_SLOP {
            state.touch_intent = TouchIntent::Scroll;
            // 起点当作第一次增量之前的位置，于是这一段位移也算进滚动里。
            state.touch_last_x = state.touch_start_x;
            state.touch_last_y = state.touch_start_y;
            return TouchIntent::Scroll;
        }
        if now_ns() - state.touch_down_ns >= TOUCH_LONG_PRESS_NS {
            state.touch_intent = TouchIntent::Select;
            return TouchIntent::Select;
        }
        TouchIntent::Unknown
    }) else {
        return;
    };
    match resolved {
        TouchIntent::Scroll => emit_touch_scroll(target, x, y, SCROLL_PHASE_BEGIN),
        TouchIntent::Select => {
            let Some((start_x, start_y)) =
                target.with(|state| (state.touch_start_x, state.touch_start_y))
            else {
                return;
            };
            let id = target.id().as_ptr();
            // SAFETY: id 同上，两个落点都是本地读出来的数。
            unsafe { backend::ohos_gpui_long_press(id, start_x, start_y) };
        }
        TouchIntent::Unknown => {}
    }
}

fn handle_touch_event(raw: *mut ndk::ArkUI_NodeEvent, target: Option<&Target>) -> bool {
    let input = arkui::node_event_input(raw);
    if input.is_null() {
        // 无效：没有事件就没有坐标可转，后端一个字节也没收到，屏幕不会改变。
        return false;
    }
    let action = arkui::input_action(input);
    let source = arkui::input_source(input);
    let tool = arkui::input_tool(input);
    if is_mouse_disguised(source, tool) {
        // 丢弃：这条流是鼠标伪装的，真正的那条走 NODE_ON_MOUSE 并自己请求帧；这里不转给
        // 后端，屏幕因此不会有什么可重画的。
        if let Some(found) = target {
            let held = found.with(|state| state.held).unwrap_or(false);
            log_dropped(
                found,
                ndk::INKSTONE_EVENT_TOUCH,
                action,
                ndk::INKSTONE_INPUT_MOUSE_BUTTON_NONE,
                tool,
                held,
            );
        }
        return false;
    }
    let Some(target) = target else {
        // 没有上下文就没有地方记这条流判成了什么，按下的那几拍也无从判起。
        return false;
    };
    let mut x = arkui::input_window_x(input);
    let mut y = arkui::input_window_y(input);
    surface::to_node_local(target.context, &mut x, &mut y);
    // 位置先记下来：合成点击要用最后位置，而它也要在丢弃的路径上照样更新。
    if target
        .with(|state| {
            state.last_x = x;
            state.last_y = y;
        })
        .is_none()
    {
        return false;
    }
    let id = target.id().as_ptr();
    if action == ndk::INKSTONE_INPUT_TOUCH_ACTION_DOWN as i32 {
        // 按下本身不发事件：这一刻还分不出这次触摸是想滚动还是想选中。
        target.with(|state| {
            state.touch_intent = TouchIntent::Unknown;
            state.touch_start_x = x;
            state.touch_start_y = y;
            state.touch_last_x = x;
            state.touch_last_y = y;
            state.touch_down_ns = now_ns();
            state.touch_active = true;
        });
        return false;
    }
    if action == ndk::INKSTONE_INPUT_TOUCH_ACTION_MOVE as i32 {
        let Some(intent) = target.with(|state| state.touch_intent) else {
            return false;
        };
        if intent == TouchIntent::Unknown {
            resolve_touch_intent(target, x, y);
            // 刚刚判成滚动时那一次增量已经发出去了；判成长按的事件已经由 LongPress 发出。
            return target
                .with(|state| state.touch_intent)
                .unwrap_or(TouchIntent::Unknown)
                != TouchIntent::Unknown;
        }
        if intent == TouchIntent::Scroll {
            emit_touch_scroll(target, x, y, SCROLL_PHASE_UPDATE);
            return true;
        }
        // SAFETY: id 是 NUL 结尾的 C 字符串，活到本次调用结束。
        unsafe { backend::ohos_gpui_pointer_move(id, x, y) };
        return true;
    }
    if action == ndk::INKSTONE_INPUT_TOUCH_ACTION_UP as i32
        || action == ndk::INKSTONE_INPUT_TOUCH_ACTION_CANCEL as i32
    {
        // 抬手同时把流关掉：判意图要用旧的 intent，所以两件事在同一次访问里做完。
        let Some((intent, start_x, start_y)) = target.with(|state| {
            let intent = state.touch_intent;
            state.touch_intent = TouchIntent::Unknown;
            state.touch_active = false;
            (intent, state.touch_start_x, state.touch_start_y)
        }) else {
            return false;
        };
        if intent == TouchIntent::Scroll {
            emit_touch_scroll(target, x, y, SCROLL_PHASE_END);
            return true;
        }
        if intent == TouchIntent::Select {
            // SAFETY: 同上。
            unsafe { backend::ohos_gpui_pointer_up(id, x, y, TOUCH_BUTTON) };
            return true;
        }
        // 没超过任何阈值：这是一次轻点。补一对按下与抬起，编辑器因此把光标挪到手指落下
        // 的地方。位置用按下时的那个：抬起时手指往往会滑开几个像素，用抬起的位置会让光标
        // 落在词的后半截甚至下一个词上。
        // SAFETY: 同上。
        unsafe { backend::ohos_gpui_pointer_down(id, start_x, start_y, TOUCH_BUTTON) };
        // SAFETY: 同上。
        unsafe { backend::ohos_gpui_pointer_up(id, x, y, TOUCH_BUTTON) };
        return true;
    }
    false
}

fn handle_mouse_event(raw: *mut ndk::ArkUI_NodeEvent, target: Option<&Target>) -> bool {
    let input = arkui::node_event_input(raw);
    if input.is_null() {
        // 无效：没有事件就没有坐标也没有按键可转，后端一个字节也没收到。
        return false;
    }
    let action = arkui::input_action(input);
    let button = arkui::input_mouse_button(input);
    let tool = arkui::input_tool(input);
    let mut x = arkui::input_window_x(input);
    let mut y = arkui::input_window_y(input);
    let Some(target) = target else {
        // 没有上下文：这条事件不属于任何窗口，下面每一条路径都会丢弃它。日志仍然要打，
        // 它记的是这个窗口收到的鼠标事件本身。
        if state().mouse_report.allow() {
            log::info(
                log::INPUT,
                &format!("mouse action={action} button={button} at {x:.1},{y:.1}"),
            );
        }
        return false;
    };
    surface::to_node_local(target.context, &mut x, &mut y);
    // ArkUI 把这个节点的窗口里每个鼠标事件都交过来，包括指针不在其上时的事件与根本不带
    // 按键的事件。只有落在这里的一次按下才开启一条流，而这条流在按键按下期间一直开着，
    // 于是拖出窗口的拖动仍然以关闭它的抬起结束。
    // 位置也在这里先记下来：合成点击要用最后位置，而它也要在丢弃的路径上照样更新。
    let Some((held, may_be_here)) = target.with(|state| {
        state.last_x = x;
        state.last_y = y;
        (state.held, state.pointer_may_be_here())
    }) else {
        return false;
    };
    let id = target.id().as_ptr();
    if state().mouse_report.allow() {
        log::info(
            log::INPUT,
            &format!("mouse action={action} button={button} at {x:.1},{y:.1}"),
        );
    }
    if action == ndk::INKSTONE_INPUT_MOUSE_ACTION_MOVE as i32 {
        if !may_be_here && !held {
            // 丢弃：指针不在这个窗口上，也没有按下期间开着的流，后端没收到。屏幕不会因此
            // 改变。
            log_dropped(
                target,
                ndk::INKSTONE_EVENT_MOUSE,
                action,
                button,
                tool,
                held,
            );
            return false;
        }
        let arrival_ns = now_ns();
        let device_ns = arkui::input_event_time(input);
        // 量一下系统这一批合掉了多少点，只进统计：喂回去的那条路已经整个删掉了。
        let (history, history_span_ns) = measure_batch(input);
        probe::record_move(probe::Move {
            device_ns,
            arrival_ns,
            history,
            history_span_ns,
        });
        // SAFETY: id 同上，两个时刻都是本地读出来的数。
        unsafe { backend::ohos_gpui_pointer_move_at(id, x, y, device_ns, arrival_ns) };
        return true;
    }
    if action == ndk::INKSTONE_INPUT_MOUSE_ACTION_PRESS as i32 {
        if !may_be_here {
            // 丢弃：指针不在这个窗口上，这次按下不属于它，后端没收到，屏幕不会因此改变。
            log_dropped(
                target,
                ndk::INKSTONE_EVENT_MOUSE,
                action,
                button,
                tool,
                held,
            );
            return false;
        }
        // SAFETY: id 是 NUL 结尾的 C 字符串，活到本次调用结束。
        unsafe { backend::ohos_gpui_pointer_down(id, x, y, button) };
        target.with(|state| state.held = true);
        return true;
    }
    if action == ndk::INKSTONE_INPUT_MOUSE_ACTION_RELEASE as i32
        || action == ndk::INKSTONE_INPUT_MOUSE_ACTION_CANCEL as i32
    {
        if !held {
            // 丢弃：没有一条由这里开启的流要关，抬起无处可发，屏幕不会因此改变。
            log_dropped(
                target,
                ndk::INKSTONE_EVENT_MOUSE,
                action,
                button,
                tool,
                held,
            );
            return false;
        }
        // SAFETY: 同上。
        unsafe { backend::ohos_gpui_pointer_up(id, x, y, button) };
        target.with(|state| state.held = false);
        return true;
    }
    // 本设备对不带按键的事件报 UI_MOUSE_EVENT_ACTION_UNKNOWN（0）。当成按下会造出没人按过、
    // 也从没释放过的按下。丢弃：后端收不到它，屏幕不会因此改变。
    log_dropped(
        target,
        ndk::INKSTONE_EVENT_MOUSE,
        action,
        button,
        tool,
        held,
    );
    false
}

fn handle_hover_event(raw: *mut ndk::ArkUI_NodeEvent, target: Option<&Target>) -> bool {
    let Some(target) = target else {
        // 无效：没有上下文就不知道是哪个窗口的指针。
        return false;
    };
    let component = arkui::node_event_component(raw);
    if component.is_null() {
        // 无效：没有分量事件就没有 inside。
        return false;
    }
    // data[0].i32 在指针位于这个节点上方时是 1、离开后是 0。它是说明指针属于哪个窗口的
    // 唯一报告，上面那些过滤就建在它上面；后端也收到它，因为应用自己的 hover 状态出自同
    // 一个事实。悬停样式由应用自己画，指针进出就是它要重画的内容。
    // SAFETY: 分量事件非空，data 是它的字段。
    let inside = unsafe { (*component).data[0].i32_ } != 0;
    // 三态在这里落地：还没收到过是 None，与「已经离开」是两个状态。
    let Some(changed) = target.with(|state| {
        let previous = state.hovered;
        if previous == Some(inside) {
            return false;
        }
        state.hovered = Some(inside);
        true
    }) else {
        return false;
    };
    if changed {
        log::info(
            log::INPUT,
            &format!(
                "hover id={} inside={}",
                target.id().to_string_lossy(),
                if inside { 1 } else { 0 }
            ),
        );
    }
    let id = target.id().as_ptr();
    // SAFETY: id 是 NUL 结尾的 C 字符串，活到本次调用结束。
    send_hover(id, inside);
    true
}

fn handle_click_event(target: Option<&Target>) -> bool {
    // 鼠标不一定送来配对的抬起，所以用最后位置补一个。只有这条节点还持有的按下才有抬起
    // 可配：没有按下在背后的点击曾经释放掉一次编辑器从没开始过的拖动。
    let Some(target) = target else {
        // 没有按下可配对的点击什么也没做，屏幕不会因此改变。
        return false;
    };
    // 位置与 held 一次性取出来并改掉：后端的抬起要用这次记下的位置。
    let Some((last_x, last_y)) = target
        .with(|state| {
            if !state.held {
                return None;
            }
            state.held = false;
            Some((state.last_x, state.last_y))
        })
        .flatten()
    else {
        return false;
    };
    let id = target.id().as_ptr();
    // SAFETY: id 是 NUL 结尾的 C 字符串，活到本次调用结束。
    unsafe { backend::ohos_gpui_pointer_up(id, last_x, last_y, 0) };
    true
}

/// area change 是布局位置变化的报告：节点在窗口里的位置可能变了，指针坐标的缓存跟着刷新。
/// 它不在屏幕上留下任何改变，所以不请求帧。
fn handle_area_change_event(target: Option<&Target>) {
    if let Some(target) = target {
        surface::refresh_window_position(target.context);
    }
}

fn handle_focus_event(id: &CStr, focused: bool) -> bool {
    if focused {
        // 窗口可能换到了另一块密度不同的屏上。
        surface::forget_density();
    }
    // 没有 id，后端就分不清哪个窗口拿到了焦点，会把它们全部设为非激活。
    // SAFETY: id 同上。
    send_focus(id.as_ptr(), focused);
    // 焦点决定哪个窗口是激活的，边框与标题栏跟着变。
    true
}

fn handle_axis_event(raw: *mut ndk::ArkUI_NodeEvent, target: Option<&Target>) -> bool {
    let input = arkui::node_event_input(raw);
    if input.is_null() {
        // 无效：没有事件就没有增量可转，后端一个字节也没收到，屏幕不会改变。
        return false;
    }
    let raw_dx = arkui::input_axis_x(input);
    let raw_dy = arkui::input_axis_y(input);
    if raw_dx == 0.0 && raw_dy == 0.0 {
        // 丢弃：0 增量不滚动任何东西，为它要一帧只会白画一遍。
        return false;
    }
    // 系统已经把自然滚动偏好作用在增量上，滚轮与触控板都是；但它报的符号与 GPUI 的约定
    // 相反（GPUI 正值是内容向下、看到更早的内容），所以两种输入都要翻回来。只翻触控板的
    // 话，滚轮在自然滚动开与关两种设置下都与系统应用反向。
    let dx = -raw_dx;
    let dy = -raw_dy;
    let Some(target) = target else {
        // 没有上下文就没有地方把窗口坐标换成节点局部坐标。
        return false;
    };
    let mut x = arkui::input_window_x(input);
    let mut y = arkui::input_window_y(input);
    surface::to_node_local(target.context, &mut x, &mut y);
    let tool = arkui::input_tool(input);
    let action = arkui::input_axis_action(input);
    let phase = if action == ndk::INKSTONE_INPUT_AXIS_ACTION_BEGIN as i32 {
        SCROLL_PHASE_BEGIN
    } else if action == ndk::INKSTONE_INPUT_AXIS_ACTION_END as i32
        || action == ndk::INKSTONE_INPUT_AXIS_ACTION_CANCEL as i32
    {
        SCROLL_PHASE_END
    } else {
        SCROLL_PHASE_UPDATE
    };
    log::info(
        log::INPUT,
        &format!(
            "axis tool={tool} action={action} dx={} dy={}",
            (dx * 100.0) as i32,
            (dy * 100.0) as i32
        ),
    );
    // 轴的增量同样按 vp 报；换成 GPUI 的逻辑像素。
    let ratio = surface::density() / unsafe { backend::ohos_gpui_scale() };
    let id = target.id().as_ptr();
    // SAFETY: id 是 NUL 结尾的 C 字符串，活到本次调用结束。
    unsafe { backend::ohos_gpui_scroll(id, x, y, dx as f32 * ratio, dy as f32 * ratio, phase) };
    true
}

/// 节点事件的分派入口。ArkUI 的接收器把它转到这里。
///
/// SAFETY: 事件由 ArkUI 交来，只在本次调用期间有效；转交之后不再留下指针。
pub unsafe fn dispatch_node_event(raw: *mut ndk::ArkUI_NodeEvent) {
    if raw.is_null() {
        return;
    }
    let event_type = arkui::node_event_type(raw);
    let candidate = arkui::node_event_user_data(raw);
    let target = Target::open(candidate);
    let id = target
        .as_ref()
        .map_or_else(|| c"".to_owned(), |found| found.id().to_owned());
    // 只有真的把事件交给了后端的路径才置位。丢掉与无效的事件没有让任何东西改变，为它们
    // 要一帧只会让平台线程白白画一遍。每个种类各自成一个函数，这里只剩调度。
    let changes_screen = match event_type {
        ndk::INKSTONE_EVENT_KEY_PRE_IME | ndk::INKSTONE_EVENT_KEY => {
            handle_key_event(raw, event_type, id.as_c_str())
        }
        ndk::INKSTONE_EVENT_TOUCH => handle_touch_event(raw, target.as_ref()),
        ndk::INKSTONE_EVENT_MOUSE => handle_mouse_event(raw, target.as_ref()),
        ndk::INKSTONE_EVENT_HOVER => handle_hover_event(raw, target.as_ref()),
        ndk::INKSTONE_EVENT_CLICK => handle_click_event(target.as_ref()),
        ndk::INKSTONE_EVENT_AREA_CHANGE => {
            handle_area_change_event(target.as_ref());
            false
        }
        ndk::INKSTONE_EVENT_FOCUS => handle_focus_event(id.as_c_str(), true),
        ndk::INKSTONE_EVENT_BLUR => handle_focus_event(id.as_c_str(), false),
        ndk::INKSTONE_EVENT_AXIS => handle_axis_event(raw, target.as_ref()),
        // 没有登记过的种类不转给后端，屏幕不会因此改变。
        _ => false,
    };
    // 每个可能改变屏幕内容的都立刻请求一帧；请求被节流，所以拖动仍按刷新率呈现，而一次
    // 点击不再等下一个刷新点。丢掉与无效的事件走不到这里。
    if changes_screen {
        frame::request();
    }
}

/// 长按的超时判定，每拍 vsync 调一次，放在 tick 之前。
///
/// SAFETY: 这个入口不收指针，也没有跨过 FFI 的借用。
pub unsafe fn check_long_press() {
    // 登记表是带锁的，但这条判定只在 ArkUI 线程上跑；vsync 回调与节点事件不是同一个
    // 线程时，这里会打出两个不同的值。
    static FIRST_THREAD: LazyLock<ThreadId> = LazyLock::new(|| std::thread::current().id());
    static REPORTED: AtomicBool = AtomicBool::new(false);
    let current = std::thread::current().id();
    if !REPORTED.load(Ordering::Relaxed) && current != *FIRST_THREAD {
        REPORTED.store(true, Ordering::Relaxed);
        log::error(
            log::INPUT,
            &format!(
                "long press check runs on {current:?} but its first call was on {FIRST_THREAD:?}"
            ),
        );
    }
    // 到点该判成长按的那些：一次遍历处理完，出了锁再发给后端。
    let mut resolved: Vec<(CString, f32, f32)> = Vec::new();
    surface::for_each(|context| {
        let Some(Some((id, start_x, start_y))) = surface::with(context, |state| {
            // 没有触摸流在进行时不动它：抬手之后这条流已经结束，再判一次长按等于凭空补出
            // 一次按住，而那次按下没有对应的抬起，编辑器会一直以为左键按着。
            if !state.touch_active || state.touch_intent != TouchIntent::Unknown {
                return None;
            }
            if now_ns() - state.touch_down_ns < TOUCH_LONG_PRESS_NS {
                return None;
            }
            // 手指一直没动过，MOVE 不会来；到点由这里判成长按。落点用按下时的位置：手指
            // 虽然没动，抖动也可能让 last_x/last_y 走了几个像素。
            state.touch_intent = TouchIntent::Select;
            Some((state.id.clone(), state.touch_start_x, state.touch_start_y))
        }) else {
            return;
        };
        resolved.push((id, start_x, start_y));
    });
    for (id, start_x, start_y) in resolved {
        log::info(
            log::INPUT,
            &format!("long press id={}", id.to_string_lossy()),
        );
        // SAFETY: id 是本地这一份的 C 字符串，活到本次调用结束。
        unsafe { backend::ohos_gpui_long_press(id.as_ptr(), start_x, start_y) };
    }
}
