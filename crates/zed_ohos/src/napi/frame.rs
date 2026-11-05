//! 帧泵：vsync 源、帧率范围、交互之后的立即一帧。
//!
//! 平台在自己的线程上画帧，宿主只负责告诉它"显示准备好了一幅"以及"用户刚动过，尽快
//! 画一帧"。两件事都收在这里，导出层不再持有 vsync 与帧率范围。
//!
//! 帧率范围在 vsync 建起来之前就可能被设过（页面 bootstrap 的顺序就是这样），所以三个
//! 值单独放在一张表里，建立 vsync 时才读一遍。

use std::os::raw::c_longlong;
use std::sync::{Mutex, MutexGuard};

use crate::napi::backend;
use crate::napi::input;
use crate::napi::{log, ndk};

/// 回调周期的单位是纳秒，换算成刷新率时用它做分母。
const NANOSECONDS_PER_SECOND: c_longlong = 1_000_000_000;

/// 一个 vsync 源。句柄归这一层拥有，进程结束时由静态量的析构交给 NDK 销毁——旧实现
/// 也是同一时机（VsyncSource 是文件级静态对象）。
struct Pump {
    handle: *mut ndk::OH_NativeVSync,
    rate_min: i32,
    rate_max: i32,
    rate_expected: i32,
}

// 句柄只在 ArkUI 线程上建立，之后由回调与导出两侧读；所有读写都在下面那把锁里。
unsafe impl Send for Pump {}

/// 帧循环拥有的全部跨事件状态：vsync 句柄与它当前想要的刷新率档位。
struct Frames {
    pump: Mutex<Pump>,
}

static FRAMES: Frames = Frames {
    pump: Mutex::new(Pump {
        handle: std::ptr::null_mut(),
        rate_min: 60,
        rate_max: 120,
        rate_expected: 120,
    }),
};

fn pump() -> MutexGuard<'static, Pump> {
    // 锁里只有几个字段的读写，没有会 panic 的代码；真出现了也要继续跑帧循环，而不是把
    // 一次刷新率查询变成一次进程终止。
    FRAMES
        .pump
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 回调周期说明合成器实际给了多少刷新率，那是帧率的上界。
fn report_period(handle: *mut ndk::OH_NativeVSync, when: &str) {
    if handle.is_null() {
        return;
    }
    let mut period: c_longlong = 0;
    // SAFETY: 句柄非空，period 是本地的一块；GetPeriod 只读这个源自己的状态。
    let result = unsafe { ndk::OH_NativeVSync_GetPeriod(handle, &mut period) };
    if result == 0 && period > 0 {
        log::info(
            log::FRAME,
            &format!(
                "{when} period={period} ns ({} Hz)",
                NANOSECONDS_PER_SECOND / period
            ),
        );
    } else {
        log::warn(
            log::FRAME,
            &format!("{when} GetPeriod result={result} period={period}"),
        );
    }
}

/// 一拍 vsync。
unsafe extern "C" fn on_vsync(_timestamp: c_longlong, _data: *mut std::os::raw::c_void) {
    // 长按的判定不能只在收到事件时做：手指按住不动，事件就不来。这里每拍看一眼，超时的
    // 那些由它定成长按。放在 Tick 之前，判出来的那次长按与这一帧一起呈现。
    // SAFETY: 这个入口不收指针，也没有跨过 FFI 的借用。
    unsafe { input::check_long_press() };
    // 帧归平台线程所有；这里只说明显示已经准备好一幅。
    unsafe { backend::ohos_gpui_tick() };
    let handle = pump().handle;
    // 回调自己也要记：下一拍照旧从这个源发出。
    // SAFETY: 句柄要么为空（调用点在下面判过），要么是这个源自己；回调与数据都是静态的。
    unsafe {
        if !handle.is_null() {
            ndk::OH_NativeVSync_RequestFrame(handle, Some(on_vsync), std::ptr::null_mut());
        }
    }
}

/// 交互之后尽快画一帧，而不等下个刷新点；同一帧内的多次请求合并成一次。
pub fn request() {
    // 平台线程负责画，叫它一声就是整个请求。帧不会堆积：来多少请求它也只画一帧。
    unsafe { backend::ohos_gpui_tick() };
}

/// 给 vsync 源设一个帧率范围（宿主从显示支持的档位里挑）；非法值只记一行 warn。
pub fn set_rate_range(min: i32, max: i32, expected: i32) {
    let mut state = pump();
    if min > 0 && max >= min && expected > 0 {
        state.rate_min = min;
        state.rate_max = max;
        state.rate_expected = expected;
        log::info(
            log::FRAME,
            &format!("range {min}..{max} expected={expected}"),
        );
    } else {
        log::warn(
            log::FRAME,
            &format!("ignoring range {min}..{max} expected={expected}"),
        );
    }
}

/// 启动帧回调。幂等：第一个窗口启动它，后来的窗口发现它已经在跑。
pub fn ensure_started() {
    let mut state = pump();
    if !state.handle.is_null() {
        return;
    }
    // 名字的长度按字节数给，NDK 那条入口要的是这个数。
    let name = c"gpui_ohos";
    // SAFETY: 名字是静态存储期的 C 字符串，长度是它自己的字节数。
    let handle = unsafe { ndk::OH_NativeVSync_Create(name.as_ptr(), 10) };
    if handle.is_null() {
        log::error(log::FRAME, "no vsync source; the frame loop cannot start");
        return;
    }
    state.handle = handle;
    report_period(handle, "created");
    // 向合成器要一个快的回调节奏；不这么做这一源就停在面板默认值上，把帧率压住。
    let ranged =
        set_expected_rate_range(handle, state.rate_min, state.rate_max, state.rate_expected);
    if ranged == 0 {
        log::info(
            log::FRAME,
            &format!(
                "requested range {}..{} expected={}",
                state.rate_min, state.rate_max, state.rate_expected
            ),
        );
        report_period(handle, "after-range");
    } else {
        log::warn(log::FRAME, "SetExpectedFrameRateRange unavailable");
    }
    // SAFETY: 句柄刚建好且非空；回调与数据都是静态的，活到进程结束。
    unsafe { ndk::OH_NativeVSync_RequestFrame(handle, Some(on_vsync), std::ptr::null_mut()) };
    log::info(log::FRAME, "started");
}

fn set_expected_rate_range(
    handle: *mut ndk::OH_NativeVSync,
    min: i32,
    max: i32,
    expected: i32,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let mut range = ndk::OH_NativeVSync_ExpectedRateRange { min, max, expected };
    // SAFETY: 句柄非空，range 是本地的一块，调用期间一直活着。
    unsafe { ndk::OH_NativeVSync_SetExpectedFrameRateRange(handle, &mut range) }
}

/// 当前请求的帧率范围；建 surface 时要把它交给 XComponent。
pub fn rate_range() -> (i32, i32, i32) {
    let state = pump();
    (state.rate_min, state.rate_max, state.rate_expected)
}
