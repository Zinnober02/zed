//! 帧间隔分解：一帧的 66ms 到底是谁占的。
//!
//! 输入侧的探针（`input_probe`）只能证明作业在队列里等了多久，证明不了平台线程当时在
//! 干什么，所以这里把每一轮循环切成四段，再把画这一帧分到可以指认的程度，按秒打一行：
//!
//! ```text
//! [frame] it=15 drew=14 want=120 jobs=15 moves=15 merged=60 | gap=66000/66100/66300
//!         wait=52000/52100/52200 jobt=4000/4100/4200 job1=800/810/820
//!         frame=9000/9500/9800 rest=100/120/140 | gate=200 ime=300 tick=8500 draw=8000
//!         paint=5000/5100/5200 build=900 vk=1800 | acq=400 fence=60 up=300 rec=600 sub=200
//!         pres=240 us | text n=62 us=18400 max=800 advn=0 advus=0 rasn=0 rasus=0
//!         | bndn=120 bndus=900 atln=800 atlus=400 | scene quad=120 path=30 sprite=40 ul=2
//!         | at=1793000000
//! ```
//!
//! 各段的含义、哪些列带 p50/p90/max、以及怎么判读，见 ohos-porting-notes 的
//! `platform/debugging.md`。跨线程的计数只有帧请求与被合并掉的移动，所以它们是原子量。

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// 一秒最多几百条样本，存下全部分位比维护直方图简单，也不会因为桶宽把 8ms 和 66ms
/// 分到同一格里。
const MAX_SAMPLES: usize = 4096;

/// 这一段是计时器本身，不是被测代码：换算失败给 0，不影响别的样本。
fn micros(duration: Duration) -> i32 {
    let value = duration.as_micros();
    if value > i32::MAX as u128 {
        i32::MAX
    } else {
        value as i32
    }
}

fn push(samples: &mut Vec<i32>, duration: Duration) {
    if samples.len() < MAX_SAMPLES {
        samples.push(micros(duration));
    }
}

/// 第 percent 分位。样本为空给 0。
fn percentile(samples: &[i32], percent: usize) -> i32 {
    if samples.is_empty() {
        return 0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    sorted[(sorted.len() * percent / 100).min(sorted.len() - 1)]
}

fn maximum(samples: &[i32]) -> i32 {
    // 耗时不可能为负，没有样本时最大值就是 0。
    samples.iter().fold(0, |highest, &value| highest.max(value))
}

/// 一帧里可以被单独计时的那几段，按嵌套关系：Tick（应用一帧）含 Draw（请求绘制），
/// Draw 含 Paint（gpui 的布局与绘制）、Build（场景转顶点）与 Vk（六段之和）。
///
/// `Draw - Paint - Build - Vk` 因此是绘制路径里剩下的空隙（多窗口的循环、`present_due`
/// 这些簿记）。任何一项单独变大都能立刻指到该优化谁。
#[derive(Clone, Copy)]
pub(crate) enum Part {
    Gate,
    Ime,
    Tick,
    Draw,
    Paint,
    Build,
}

#[derive(Default)]
struct Window {
    iterations: u32,
    frames: u32,
    jobs: u32,
    moves: u32,
    gap: Vec<i32>,
    wait: Vec<i32>,
    jobs_took: Vec<i32>,
    each: Vec<i32>,
    frame: Vec<i32>,
    rest: Vec<i32>,
    gate: Vec<i32>,
    ime: Vec<i32>,
    tick: Vec<i32>,
    draw: Vec<i32>,
    paint: Vec<i32>,
    build: Vec<i32>,
    /// vk 六段之和。
    vk: Vec<i32>,
    /// `layout_line` 只在 gpui 的行缓存未命中时才会被调用，所以 `text_calls` 一涨
    /// 就说明缓存在反复失效。
    text_calls: u32,
    text_total: Duration,
    text_max: Duration,
    advance_calls: u32,
    advance_total: Duration,
    rasterize_calls: u32,
    rasterize_total: Duration,
    bounds_calls: u32,
    bounds_total: Duration,
    atlas_calls: u32,
    atlas_total: Duration,
    /// 这一秒里最大的那个场景有几个图元：`paint` 贵而场景小，说明贵在算出要画什么。
    scene_quads: u32,
    scene_paths: u32,
    scene_sprites: u32,
    scene_underlines: u32,
    /// vk 六段各自，字段分开写才能与 `vk.rs` 里的打点顺序一一对应。
    vk_acquire: Vec<i32>,
    vk_fence: Vec<i32>,
    vk_upload: Vec<i32>,
    vk_record: Vec<i32>,
    vk_submit: Vec<i32>,
    vk_present: Vec<i32>,
    started: Option<Instant>,
}

thread_local! {
    static WINDOW: RefCell<Window> = RefCell::new(Window::default());
    static LAST_ITERATION: Cell<Option<Instant>> = const { Cell::new(None) };
    /// 这一帧的绘制从哪里开始。`request_frames` 之前落下，场景交给渲染器时取走：
    /// 两者之间就是 gpui 的布局与绘制，也就是 `paint`。
    static PAINT_ORIGIN: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// 帧请求的总数。vsync 回调与输入请求都在平台线程之外调用，只能走原子量。
static WANTS: AtomicU32 = AtomicU32::new(0);

/// 被合并掉的移动条数。合并发生在 ArkUI 线程，计数也在那里加。
static MERGED: AtomicU32 = AtomicU32::new(0);

pub(crate) fn note_want() {
    WANTS.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn note_merged() {
    MERGED.fetch_add(1, Ordering::Relaxed);
}

/// 循环开始时调一次，返回与上一次开始之间的间隔。
///
/// 间隔必须在循环顶端取：放到一帧画完之后取，循环尾部的开销就会算进下一轮，而那个
/// 开销正是 `rest` 要量的东西。
pub(crate) fn begin_iteration() -> Duration {
    let now = Instant::now();
    LAST_ITERATION.with(|cell| {
        let previous = cell.replace(Some(now));
        previous.map_or(Duration::ZERO, |previous| {
            now.saturating_duration_since(previous)
        })
    })
}

/// `frame` 为 None 表示这一轮没有画帧。
pub(crate) fn note_iteration(
    gap: Duration,
    wait: Duration,
    queued: u32,
    moves: u32,
    jobs_took: Duration,
    frame: Option<Duration>,
) {
    WINDOW.with(|cell| {
        let mut window = cell.borrow_mut();
        window.iterations = window.iterations.saturating_add(1);
        window.jobs = window.jobs.saturating_add(queued);
        window.moves = window.moves.saturating_add(moves);
        push(&mut window.gap, gap);
        push(&mut window.wait, wait);
        push(&mut window.jobs_took, jobs_took);
        match frame {
            Some(frame) => {
                window.frames = window.frames.saturating_add(1);
                push(&mut window.frame, frame);
                push(
                    &mut window.rest,
                    gap.saturating_sub(wait + jobs_took + frame),
                );
            }
            None => push(&mut window.rest, gap.saturating_sub(wait + jobs_took)),
        }
    });
}

/// 单件活（一个作业或一条移动）自己的耗时，分母是一件，`jobt` 是一轮的总和。
pub(crate) fn note_job(took: Duration) {
    WINDOW.with(|cell| push(&mut cell.borrow_mut().each, took));
}

/// 帧内某一段的耗时。同一帧里可以按 Gate → Ime → Tick（内含 Draw → Paint → Build）的顺序
/// 各记一次。
pub(crate) fn note_part(part: Part, took: Duration) {
    WINDOW.with(|cell| {
        let mut window = cell.borrow_mut();
        let samples = match part {
            Part::Gate => &mut window.gate,
            Part::Ime => &mut window.ime,
            Part::Tick => &mut window.tick,
            Part::Draw => &mut window.draw,
            Part::Paint => &mut window.paint,
            Part::Build => &mut window.build,
        };
        push(samples, took);
    });
}

/// 这一帧的绘制从这里算起。`request_frames` 之前调一次。
pub(crate) fn begin_paint() {
    PAINT_ORIGIN.with(|cell| cell.set(Some(Instant::now())));
}

/// 场景交给渲染器的时刻。取走的语义是一帧只算一次：没脏的帧 gpui 不会调用 `draw`，
/// 下一次 `begin_paint` 直接盖掉那个起点。
pub(crate) fn end_paint() {
    let elapsed = PAINT_ORIGIN.with(|cell| cell.take().map(|origin| origin.elapsed()));
    if let Some(elapsed) = elapsed {
        note_part(Part::Paint, elapsed);
    }
}

/// vk 的一帧六段，顺序与 `vk.rs` 的 `render_scene` 里的打点一致。并进这一行之后
/// 它们与 `draw` 在同一秒内，能直接相减。
pub(crate) fn note_vk_frame(
    acquire: Duration,
    fence: Duration,
    upload: Duration,
    record: Duration,
    submit: Duration,
    present: Duration,
) {
    WINDOW.with(|cell| {
        let mut window = cell.borrow_mut();
        push(&mut window.vk_acquire, acquire);
        push(&mut window.vk_fence, fence);
        push(&mut window.vk_upload, upload);
        push(&mut window.vk_record, record);
        push(&mut window.vk_submit, submit);
        push(&mut window.vk_present, present);
        push(
            &mut window.vk,
            acquire + fence + upload + record + submit + present,
        );
    });
}

/// 记一次 `layout_line`：gpui 的行缓存未命中才会走到这里，所以每次调用都是一次完整的
/// cosmic-text 整形。只在绘制所在的平台线程上调用，thread local 就够。
pub(crate) fn note_text_layout(took: Duration) {
    WINDOW.with(|cell| {
        let mut window = cell.borrow_mut();
        window.text_calls = window.text_calls.saturating_add(1);
        window.text_total += took;
        if took > window.text_max {
            window.text_max = took;
        }
    });
}

/// 单字步进（`advance`）。它不进 `layout_line`，每次绘制字形都可能问一次，所以单独
/// 计数计时，用来分辨贵在整形与贵在逐字查询。
pub(crate) fn note_text_advance(took: Duration) {
    WINDOW.with(|cell| {
        let mut window = cell.borrow_mut();
        window.advance_calls = window.advance_calls.saturating_add(1);
        window.advance_total += took;
    });
}

/// 一次字形栅格化就是一次图集未命中，稳态拖拽里它应该接近 0。
pub(crate) fn note_text_rasterize(took: Duration) {
    WINDOW.with(|cell| {
        let mut window = cell.borrow_mut();
        window.rasterize_calls = window.rasterize_calls.saturating_add(1);
        window.rasterize_total += took;
    });
}

/// `glyph_raster_bounds`：每个要画的字形都会问一次像素包围盒，命中图集也躲不开，
/// 所以单独计时。
pub(crate) fn note_text_bounds(took: Duration) {
    WINDOW.with(|cell| {
        let mut window = cell.borrow_mut();
        window.bounds_calls = window.bounds_calls.saturating_add(1);
        window.bounds_total += took;
    });
}

/// `PlatformAtlas::get_or_insert_with`：调用次数与图元数同量级，它与字形栅格化的差
/// 就是查表本身的成本。
pub(crate) fn note_atlas_lookup(took: Duration) {
    WINDOW.with(|cell| {
        let mut window = cell.borrow_mut();
        window.atlas_calls = window.atlas_calls.saturating_add(1);
        window.atlas_total += took;
    });
}

/// 这一帧画出来的场景有多大。取这一秒内的最大值，平均值会被空转帧稀释。
pub(crate) fn note_scene(quads: u32, paths: u32, sprites: u32, underlines: u32) {
    WINDOW.with(|cell| {
        let mut window = cell.borrow_mut();
        window.scene_quads = window.scene_quads.max(quads);
        window.scene_paths = window.scene_paths.max(paths);
        window.scene_sprites = window.scene_sprites.max(sprites);
        window.scene_underlines = window.scene_underlines.max(underlines);
    });
}

/// 攒够一秒打一行，然后把窗口清空。
pub(crate) fn report_if_due() {
    WINDOW.with(|cell| {
        let mut window = cell.borrow_mut();
        let started = *window.started.get_or_insert_with(Instant::now);
        if started.elapsed().as_millis() < 1000 || window.iterations == 0 {
            return;
        }
        let line = format!(
            "[frame] it={} drew={} want={} jobs={} moves={} merged={} | \
             gap={}/{}/{} wait={}/{}/{} jobt={}/{}/{} job1={}/{}/{} frame={}/{}/{} rest={}/{}/{} | \
             gate={} ime={} tick={} draw={} paint={}/{}/{} build={} vk={} | \
             acq={} fence={} up={} rec={} sub={} pres={} us | \
             text n={} us={} max={} advn={} advus={} rasn={} rasus={} | \
             bndn={} bndus={} atln={} atlus={} | \
             scene quad={} path={} sprite={} ul={} | at={}",
            window.iterations,
            window.frames,
            WANTS.swap(0, Ordering::Relaxed),
            window.jobs,
            window.moves,
            MERGED.swap(0, Ordering::Relaxed),
            percentile(&window.gap, 50),
            percentile(&window.gap, 90),
            maximum(&window.gap),
            percentile(&window.wait, 50),
            percentile(&window.wait, 90),
            maximum(&window.wait),
            percentile(&window.jobs_took, 50),
            percentile(&window.jobs_took, 90),
            maximum(&window.jobs_took),
            percentile(&window.each, 50),
            percentile(&window.each, 90),
            maximum(&window.each),
            percentile(&window.frame, 50),
            percentile(&window.frame, 90),
            maximum(&window.frame),
            percentile(&window.rest, 50),
            percentile(&window.rest, 90),
            maximum(&window.rest),
            percentile(&window.gate, 50),
            percentile(&window.ime, 50),
            percentile(&window.tick, 50),
            percentile(&window.draw, 50),
            // 以下全是 p50：这几项要看的是谁占大头，分布留给 `draw` 与 `frame` 那两列。
            percentile(&window.paint, 50),
            percentile(&window.paint, 90),
            maximum(&window.paint),
            percentile(&window.build, 50),
            percentile(&window.vk, 50),
            percentile(&window.vk_acquire, 50),
            percentile(&window.vk_fence, 50),
            percentile(&window.vk_upload, 50),
            percentile(&window.vk_record, 50),
            percentile(&window.vk_submit, 50),
            percentile(&window.vk_present, 50),
            // 文本系统按总和（这一秒一共整形了多久）；时间戳给事后的分段用。
            window.text_calls,
            window.text_total.as_micros(),
            micros(window.text_max),
            window.advance_calls,
            window.advance_total.as_micros(),
            window.rasterize_calls,
            window.rasterize_total.as_micros(),
            window.bounds_calls,
            window.bounds_total.as_micros(),
            window.atlas_calls,
            window.atlas_total.as_micros(),
            window.scene_quads,
            window.scene_paths,
            window.scene_sprites,
            window.scene_underlines,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0u64, |since| since.as_secs()),
        );
        *window = Window {
            started: Some(Instant::now()),
            ..Window::default()
        };
        drop(window);
        crate::log_line(&line);
    });
}
