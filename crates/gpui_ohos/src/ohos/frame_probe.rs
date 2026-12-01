//! 帧间隔分解：把每一轮平台循环切成四段，再把画这一帧分到可以指认的程度，按秒打一行。
//!
//! 跨线程的计数只有帧请求与被合并掉的移动，所以它们是原子量。

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use super::probe::{self, Samples};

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
    gap: Samples,
    wait: Samples,
    jobs_took: Samples,
    each: Samples,
    frame: Samples,
    rest: Samples,
    gate: Samples,
    ime: Samples,
    tick: Samples,
    draw: Samples,
    paint: Samples,
    build: Samples,
    /// vk 六段之和。
    vk: Samples,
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
    vk_acquire: Samples,
    vk_fence: Samples,
    vk_upload: Samples,
    vk_record: Samples,
    vk_submit: Samples,
    vk_present: Samples,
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
        window.gap.push(gap);
        window.wait.push(wait);
        window.jobs_took.push(jobs_took);
        match frame {
            Some(frame) => {
                window.frames = window.frames.saturating_add(1);
                window.frame.push(frame);
                window
                    .rest
                    .push(gap.saturating_sub(wait + jobs_took + frame));
            }
            None => window.rest.push(gap.saturating_sub(wait + jobs_took)),
        }
    });
}

/// 单件活（一个作业或一条移动）自己的耗时，分母是一件，`jobt` 是一轮的总和。
pub(crate) fn note_job(took: Duration) {
    WINDOW.with(|cell| cell.borrow_mut().each.push(took));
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
        samples.push(took);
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
        window.vk_acquire.push(acquire);
        window.vk_fence.push(fence);
        window.vk_upload.push(upload);
        window.vk_record.push(record);
        window.vk_submit.push(submit);
        window.vk_present.push(present);
        window
            .vk
            .push(acquire + fence + upload + record + submit + present);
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
            window.gap.percentile(50),
            window.gap.percentile(90),
            window.gap.maximum(),
            window.wait.percentile(50),
            window.wait.percentile(90),
            window.wait.maximum(),
            window.jobs_took.percentile(50),
            window.jobs_took.percentile(90),
            window.jobs_took.maximum(),
            window.each.percentile(50),
            window.each.percentile(90),
            window.each.maximum(),
            window.frame.percentile(50),
            window.frame.percentile(90),
            window.frame.maximum(),
            window.rest.percentile(50),
            window.rest.percentile(90),
            window.rest.maximum(),
            window.gate.percentile(50),
            window.ime.percentile(50),
            window.tick.percentile(50),
            window.draw.percentile(50),
            // 以下全是 p50：这几项要看的是谁占大头，分布留给 `draw` 与 `frame` 那两列。
            window.paint.percentile(50),
            window.paint.percentile(90),
            window.paint.maximum(),
            window.build.percentile(50),
            window.vk.percentile(50),
            window.vk_acquire.percentile(50),
            window.vk_fence.percentile(50),
            window.vk_upload.percentile(50),
            window.vk_record.percentile(50),
            window.vk_submit.percentile(50),
            window.vk_present.percentile(50),
            // 文本系统按总和（这一秒一共整形了多久）；时间戳给事后的分段用。
            window.text_calls,
            window.text_total.as_micros(),
            probe::micros(window.text_max),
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
