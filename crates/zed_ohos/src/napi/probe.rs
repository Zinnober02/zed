//! 输入到画面的分段延迟：只读计数器，不改变任何行为。
//!
//! 拖拽"跟手"这件事一直没有数据，原因在测不到输入：渲染那一段（应用到 present）早就有
//! 计时，而输入在到达我们回调之前走的那段路——MMI 排队、ArkUI 派发、成批投递——应用侧
//! 一个数都没有。这段路恰好是唯一可能大的。
//!
//! 两套时钟把它变成可测量的：设备侧由 MMI 打时间戳，回调入口读单调时钟。两者若同源，
//! 其差就是从硬件采样到我们收到为止的全部耗时。同源与否不由这里假设：第一条事件把原始
//! 差值打出来，落在合理区间外的样本不参与统计但计数，看到"全部不在区间内"就等于当场
//! 否掉了同源。

use std::cell::RefCell;
use std::ffi::CStr;
use std::fs::File;
use std::io::Write;
use std::os::raw::c_char;
use std::sync::{Mutex, MutexGuard, OnceLock};

use crate::napi::log;

/// 分桶宽度：200us 足够分开"一帧"与"若干帧"这两种情况，报告里的 p50/p90 误差不超过
/// 一格。再细下去只是把 8 位数字写得更长。
const BUCKET_US: i32 = 200;
/// 超过 100ms 的样本对一个"跟手"问题没有解释价值，落进最后一格之外。
const BUCKETS: usize = 512;

/// 同一次成批投递的判定宽度：连续到达间隔小于它就当同一批。ArkUI 一帧内交出来的事件
/// 彼此相差几十微秒，而跨帧至少是一拍 vsync（120Hz 下 8.3ms），两个数量级。
const SAME_BATCH_NS: i64 = 500 * 1000;
/// 设备时刻与到达时刻之差超过这个量级就不再是延迟，而是两个时钟不同源。
const PLAUSIBLE_NS: i64 = 60 * 1000 * 1000 * 1000;

/// 统计窗口的长度，毫秒。
const WINDOW_MS: i64 = 1000;

/// 一条鼠标移动的现场。两个时刻都是 CLOCK_MONOTONIC 的纳秒。
///
/// 布局与 services/input_probe.h 的 Move 逐字段相同：C++ 侧的 input_router 用聚合
/// 初始化造它，这里按同一份布局读。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Move {
    pub device_ns: i64,
    pub arrival_ns: i64,
    pub history: u32,
    pub history_span_ns: i64,
}

/// 一段可以取分位的样本。桶加最大值：分位不需要存下每个样本，而最大值必须精确。
struct Histogram {
    buckets: [u32; BUCKETS],
    count: i32,
    max: i32,
}

impl Histogram {
    const fn new() -> Self {
        Histogram {
            buckets: [0; BUCKETS],
            count: 0,
            max: 0,
        }
    }

    fn add(&mut self, micros: i32) {
        if micros < 0 {
            return;
        }
        let bucket = micros / BUCKET_US;
        if (bucket as usize) < BUCKETS {
            self.buckets[bucket as usize] += 1;
        }
        self.count += 1;
        if micros > self.max {
            self.max = micros;
        }
    }

    fn max(&self) -> i32 {
        self.max
    }

    /// 第 percent 分位的上界。空样本给 0。
    fn percentile(&self, percent: i32) -> i32 {
        if self.count == 0 {
            return 0;
        }
        let target = self.count * percent / 100;
        let mut seen = 0;
        for index in 0..BUCKETS {
            seen += self.buckets[index] as i32;
            if seen > target {
                return (index as i32 + 1) * BUCKET_US;
            }
        }
        // 全部落在最后一格之外：只能给出下界。
        (BUCKETS as i32 + 1) * BUCKET_US
    }

    fn clear(&mut self) {
        self.buckets = [0; BUCKETS];
        self.count = 0;
        self.max = 0;
    }
}

/// 一秒的窗口。
struct Window {
    events: i32,
    history_sum: i32,
    history_max: i32,
    batch_max: i32,
    batch_run: i32,
    missing_timestamp: i32,
    implausible: i32,
    last_arrival_ns: i64,
    last_device_ns: i64,
    latency: Histogram,
    call_gap: Histogram,
    device_gap: Histogram,
    started_ms: i64,
}

impl Window {
    fn new() -> Self {
        Window {
            events: 0,
            history_sum: 0,
            history_max: 0,
            batch_max: 0,
            batch_run: 0,
            missing_timestamp: 0,
            implausible: 0,
            last_arrival_ns: 0,
            last_device_ns: 0,
            latency: Histogram::new(),
            call_gap: Histogram::new(),
            device_gap: Histogram::new(),
            started_ms: now_ms(),
        }
    }

    fn reset(&mut self) {
        self.events = 0;
        self.history_sum = 0;
        self.history_max = 0;
        self.batch_max = 0;
        self.batch_run = 0;
        self.missing_timestamp = 0;
        self.implausible = 0;
        self.last_arrival_ns = 0;
        self.last_device_ns = 0;
        self.latency.clear();
        self.call_gap.clear();
        self.device_gap.clear();
        self.started_ms = now_ms();
    }
}

// 统计窗口。输入回调全在 ArkUI 的 UI 线程上，所以这份状态用线程局部量表达那条前提：
// 换一条线程来读就是另一份，不会与这里正在改的那一份交错。旧实现是一个进程级单例
// 加一句"不需要锁"的注释，两种写法在只有一条线程时等价，而这一种在别处误用时不会
// 变成数据竞争。
thread_local! {
    static WINDOW: RefCell<Window> = RefCell::new(Window::new());
}

/// 探针行的文件出口。两个线程都会往它写：输入回调在 ArkUI 的 UI 线程上，而 Rust 侧的
/// 队列行在平台线程上。锁的代价是每秒两次，而少一道锁就可能把两行拼成一行，整行作废。
struct OutputFile {
    path: String,
    file: Option<File>,
    /// 已经尝试过打开：路径非空而文件为空时不再重试。写文件不是测量的一部分，坏了不能
    /// 影响测量。
    tried: bool,
}

fn output() -> MutexGuard<'static, OutputFile> {
    static OUTPUT: OnceLock<Mutex<OutputFile>> = OnceLock::new();
    let file = OUTPUT.get_or_init(|| {
        Mutex::new(OutputFile {
            path: String::new(),
            file: None,
            tried: false,
        })
    });
    // 锁里只有一次写文件，没有会 panic 的代码；真出现了也要继续用同一份状态，而不是把
    // 一次测量变成一次进程终止。
    file.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

const CLOCK_MONOTONIC: i32 = 1;

unsafe extern "C" {
    fn clock_gettime(clock: i32, time: *mut Timespec) -> i32;
}

/// 单调时钟的毫秒。与旧实现那条 steady_clock 取的是同一个时钟。
fn now_ms() -> i64 {
    let mut time = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: time 是本地的一块，CLOCK_MONOTONIC 是 time.h 里的常量。
    unsafe { clock_gettime(CLOCK_MONOTONIC, &mut time) };
    time.tv_sec * 1000 + time.tv_nsec / 1_000_000
}

fn to_micros(nanos: i64) -> i32 {
    let micros = nanos / 1000;
    if micros > i32::MAX as i64 {
        return i32::MAX;
    }
    micros as i32
}

/// 只写文件那一路。Rust 的统计行已经走过自己的日志出口，再打一遍就是重复。
fn write_file(text: &str) {
    let mut file = output();
    if file.path.is_empty() {
        return;
    }
    if file.file.is_none() {
        if file.tried {
            return;
        }
        file.tried = true;
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&file.path)
        {
            Ok(opened) => file.file = Some(opened),
            Err(error) => {
                log::warn(
                    log::INPUT,
                    &format!(
                        "probe file {} cannot be opened ({error}), hilog only",
                        file.path
                    ),
                );
                return;
            }
        }
    }
    // 一次写整行并带上换行：实验还在跑的时候，写到一半的行也应当读得到。追加模式下的
    // 一次 write 就是一个整行，两个线程各写一行不会拼在一起。
    let mut line = String::with_capacity(text.len() + 1);
    line.push_str(text);
    line.push('\n');
    if let Some(handle) = file.file.as_mut() {
        if let Err(error) = handle.write_all(line.as_bytes()) {
            log::warn(
                log::INPUT,
                &format!(
                    "probe file {} cannot be written ({error}), hilog only",
                    file.path
                ),
            );
            file.file = None;
        }
    }
}

/// 探针行：hilog 与文件各一次。
fn emit(text: &str) {
    log::info(log::INPUT, text);
    write_file(text);
}

/// 第一条事件把两个时钟的原始差值打出来。差值是几毫秒说明同源，是几百亿纳秒说明基准
/// 不同——没有这一行，后面所有延迟数字都无从判断可信到什么程度。
fn report_clock_once(reported: &mut bool, device_ns: i64, arrival_ns: i64) {
    if *reported {
        return;
    }
    *reported = true;
    emit(&format!(
        "clock device={device_ns} arrival={arrival_ns} delta_us={}",
        (arrival_ns - device_ns) / 1000
    ));
}

/// 统计窗口满一秒：打一行汇总，窗口立刻清空。
fn report(window: &Window) {
    let events = window.events;
    let raw = events + window.history_sum;
    let avg_history = if events > 0 {
        window.history_sum / events
    } else {
        0
    };
    emit(&format!(
        "in rate={events}/s raw={raw}/s hist=avg{avg_history} max{} gap_call={}us gap_dev={}us \
         same_batch={} lat={}/{}/{}us nots={} impl={}",
        window.history_max,
        window.call_gap.percentile(50),
        window.device_gap.percentile(50),
        window.batch_max,
        window.latency.percentile(50),
        window.latency.percentile(90),
        window.latency.max(),
        window.missing_timestamp,
        window.implausible
    ));
}

thread_local! {
    /// 两个时钟的原始差值只打一次。
    static CLOCK_REPORTED: RefCell<bool> = const { RefCell::new(false) };
}

/// 记一条移动事件。攒够一秒打一行汇总，窗口立刻清空。
pub fn record_move(movement: Move) {
    WINDOW.with(|cell| {
        let mut window = cell.borrow_mut();
        record(&mut window, &movement);
    });
}

/// 给 C++ 侧的同一个入口。
#[unsafe(no_mangle)]
pub extern "C" fn inkstone_probe_record_move(movement: *const Move) {
    if movement.is_null() {
        return;
    }
    // SAFETY: 指针由调用方给出，指向本进程里的一份 Move，本次调用期间一直有效。
    let movement = unsafe { *movement };
    WINDOW.with(|cell| {
        let mut window = cell.borrow_mut();
        record(&mut window, &movement);
    });
}

fn record(window: &mut Window, movement: &Move) {
    window.events += 1;

    if movement.history > 0 {
        window.history_sum += movement.history as i32;
        if movement.history as i32 > window.history_max {
            window.history_max = movement.history as i32;
        }
    }

    if window.last_arrival_ns != 0 {
        let gap = movement.arrival_ns - window.last_arrival_ns;
        if gap >= 0 {
            window.call_gap.add(to_micros(gap));
            // 连续到达的一串算同一批：批的大小就是"一次投递里塞了多少条"。
            if gap <= SAME_BATCH_NS {
                window.batch_run += 1;
            } else {
                window.batch_run = 1;
            }
            if window.batch_run > window.batch_max {
                window.batch_max = window.batch_run;
            }
        }
    } else {
        window.batch_run = 1;
        window.batch_max = 1;
    }
    window.last_arrival_ns = movement.arrival_ns;

    if movement.device_ns <= 0 {
        window.missing_timestamp += 1;
    } else {
        CLOCK_REPORTED.with(|reported| {
            report_clock_once(
                &mut reported.borrow_mut(),
                movement.device_ns,
                movement.arrival_ns,
            );
        });
        let latency = movement.arrival_ns - movement.device_ns;
        if latency >= 0 && latency <= PLAUSIBLE_NS {
            window.latency.add(to_micros(latency));
        } else {
            // 不同源或负值：不计入延迟，但计数——一整个窗口全是 impl 就等于证明两个
            // 时钟不同源，那时这轮数据只能看事件结构，不能看延迟。
            window.implausible += 1;
        }
        // 原始点之间的间隔是设备侧真实的采样间隔，与我们的投递频率无关。
        if window.last_device_ns != 0 && movement.device_ns > window.last_device_ns {
            window
                .device_gap
                .add(to_micros(movement.device_ns - window.last_device_ns));
        }
        window.last_device_ns = movement.device_ns;
    }

    if now_ms() - window.started_ms >= WINDOW_MS {
        report(window);
        window.reset();
    }
}

/// 让每行统计同时追加到 path，宿主据此不必借 hdc 导出 hilog。空路径表示只走 hilog。
#[unsafe(no_mangle)]
pub extern "C" fn inkstone_probe_set_output_file(path: *const c_char) {
    let text = if path.is_null() {
        String::new()
    } else {
        // SAFETY: 调用方给的是 NUL 结尾的 C 字符串。
        unsafe { CStr::from_ptr(path) }
            .to_string_lossy()
            .into_owned()
    };
    let mut file = output();
    file.file = None;
    file.tried = false;
    file.path = text;
    // 这一行照旧只走 hilog：文件刚换过，还没打开。
    log::info(
        log::INPUT,
        &format!("probe lines are also appended to {}", file.path),
    );
}

/// 把别人已经打过的日志行追加进同一个文件，不再重复打 hilog。
///
/// 一次移动的耗时被切成三段，前一段（设备采样 → 应用收到）由这里统计，后两段（进队列
/// → 平台线程接手 → present）由 Rust 侧的队列统计，而那几行只经过宿主转发的日志回调。
/// 两半必须写进同一个文件才能按时刻对上。
#[unsafe(no_mangle)]
pub extern "C" fn inkstone_probe_append_line(text: *const c_char) {
    if text.is_null() {
        return;
    }
    // SAFETY: 调用方给的是 NUL 结尾的 C 字符串。
    let raw = unsafe { CStr::from_ptr(text) }.to_string_lossy();
    // Rust 那边每行末尾自带换行；写文件的那一路自己补一个，先去掉，免得文件里每隔一行
    // 出现一个空行，判读脚本还得专门跳过。
    let line = raw.trim_end_matches(['\n', '\r']);
    if line.is_empty() {
        return;
    }
    write_file(line);
}
