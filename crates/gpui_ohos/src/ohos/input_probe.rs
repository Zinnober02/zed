//! 输入到画面的后两段延迟：排队等平台线程，以及从平台线程接手到 present 返回。
//!
//! 宿主那侧量的是「设备采样 → 应用收到」，应用改不了；后两段属于我们自己，三段首尾
//! 相接才是完整的耗时。两端读同一个时钟：CLOCK_MONOTONIC。
//!
//! 基准不同源算出来是十几位数，这类样本丢掉并计数。

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Instant;

use super::probe::{self, Samples};

/// 最近一条输入在设备侧发生的时刻。
static LAST_DEVICE_NS: AtomicI64 = AtomicI64::new(0);
/// 有输入还没被某一帧带走。
static PENDING: AtomicBool = AtomicBool::new(false);

#[repr(C)]
struct Timespec {
    seconds: i64,
    nanos: i64,
}

/// Linux 与 OHOS 上同一个值；这里不引 libc，因为整段只需要这一个调用。
const CLOCK_MONOTONIC: i32 = 1;

unsafe extern "C" {
    fn clock_gettime(clock: i32, time: *mut Timespec) -> i32;
}

pub(crate) fn now_ns() -> i64 {
    let mut now = Timespec {
        seconds: 0,
        nanos: 0,
    };
    // SAFETY: clock_gettime 只往这块由我们持有、对齐正确的 timespec 里写。
    let code = unsafe { clock_gettime(CLOCK_MONOTONIC, &mut now) };
    if code != 0 {
        return 0;
    }
    now.seconds * 1_000_000_000 + now.nanos
}

struct Window {
    started: Instant,
    /// 投进队列到平台线程接手。它大说明事件在队列里等平台线程画完上一帧。
    queue: Samples,
    /// 设备采样到 present 返回。上屏还要再等扫描出，应用侧看不见，只能另算。
    present: Samples,
    /// 时刻算不出来（负值或零）的样本数。
    dropped: u32,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            queue: Samples::default(),
            present: Samples::default(),
            dropped: 0,
        }
    }
}

thread_local! {
    static WINDOW: RefCell<Window> = RefCell::new(Window::default());
}

/// 输入到了（宿主那边刚收到）。可以不在平台线程调用。
pub(crate) fn note_input(device_ns: i64) {
    if device_ns <= 0 {
        return;
    }
    LAST_DEVICE_NS.store(device_ns, Ordering::Relaxed);
    PENDING.store(true, Ordering::Relaxed);
}

/// 平台线程接手的时刻。`arrival_ns` 是宿主收到这条事件的时刻，同一个时钟。
pub(crate) fn note_dispatch(arrival_ns: i64) {
    if arrival_ns <= 0 {
        return;
    }
    let wait = now_ns() - arrival_ns;
    if wait < 0 {
        WINDOW.with(|window| window.borrow_mut().dropped += 1);
        return;
    }
    let micros = probe::micros_from_nanos(wait);
    WINDOW.with(|window| window.borrow_mut().queue.push_micros(micros));
}

/// 一帧交出去了。只统计"这一帧之前确实有新输入"的情况，否则空闲帧会把分位冲淡。
pub(crate) fn note_present() {
    if !PENDING.swap(false, Ordering::Relaxed) {
        return;
    }
    let device = LAST_DEVICE_NS.load(Ordering::Relaxed);
    if device <= 0 {
        return;
    }
    let age = now_ns() - device;
    if age < 0 {
        WINDOW.with(|window| window.borrow_mut().dropped += 1);
        return;
    }
    let micros = probe::micros_from_nanos(age);
    WINDOW.with(|window| {
        window.borrow_mut().present.push_micros(micros);
    });
}

/// 攒够一秒打一行，然后把窗口清空。没有样本时什么也不打。
pub(crate) fn report_if_due() {
    WINDOW.with(|window| {
        let mut window = window.borrow_mut();
        if window.started.elapsed().as_millis() < 1000 {
            return;
        }
        if window.queue.is_empty() && window.present.is_empty() && window.dropped == 0 {
            window.started = Instant::now();
            return;
        }
        let line = format!(
            "[input] queue n={} p50={} p90={} max={}us | present n={} p50={} p90={} max={}us dropped={}",
            window.queue.len(),
            window.queue.percentile(50),
            window.queue.percentile(90),
            window.queue.maximum(),
            window.present.len(),
            window.present.percentile(50),
            window.present.percentile(90),
            window.present.maximum(),
            window.dropped
        );
        *window = Window::default();
        drop(window);
        crate::log_line(&line);
    });
}
