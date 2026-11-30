use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    ptr::NonNull,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use futures::channel::oneshot;
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, OhosNdkWindowHandle,
    RawWindowHandle, WindowHandle,
};

use crate::{
    AtlasTextureKind, Bounds, Capslock, ContentMask, Decorations, DispatchEventResult,
    ForegroundExecutor, FrameRequestSource, GpuSpecs, Modifiers, MonochromeSprite, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PathCurve, PathPaint, PathTile, Pixels,
    PlatformAtlas, PlatformDisplay, PlatformInput, PlatformInputHandler, PlatformWindow, Point,
    PolychromeSprite, PrimitiveBatch, PromptButton, PromptLevel, Quad, RequestFrameOptions,
    ScaledPixels, Scene, ScrollDelta, ScrollEvent, ScrollSource, Size, TouchPhase, Underline,
    WindowAppearance, WindowBackgroundAppearance, WindowBounds, WindowControlArea, WindowControls,
    WindowParams, WindowVisibility, point, px,
};

use super::atlas::{AtlasUpload, OhosAtlas};
use super::display::OhosDisplay;
use super::host;
use super::inputmethod::IME_TEXT_LIMIT;
use super::platform::SurfaceState;
use super::vk::{DrawBatch, DrawPipeline, VkRenderer};

/// Every frame's clear color. Teal, so a frame that cleared and drew nothing is
/// unmistakable in a screenshot.
const CLEAR_COLOR: [f32; 4] = [0.0, 0.55, 0.45, 1.0];

/// 两次按下算作同一次多击的时间上界。
///
/// 取值与 `gpui_web` 的一致：那个后端同样没有系统接口可问，用的是同一个经验值。
const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(400);

/// 两次按下算作同一次多击的位置容差，逻辑像素。
///
/// 手指与触控板的落点每次都会有偏差，容差太小会让双击认不出来。
const MULTI_CLICK_RADIUS: f32 = 5.0;

/// Logical-to-device pixel scale. The 2in1 panel is 3120x2080 at a high DPI,
/// so a logical pixel maps to ~3 device pixels (otherwise 16px text is tiny).
pub(crate) const SCALE: f32 = 3.0;

/// Frames left in the forced-redraw benchmark; zero means the normal
/// on-demand rendering path. The host enables it when the app is launched
/// with the `gpuiBenchmark` parameter so frame-rate measurements present on
/// every vsync instead of only when the scene changes.
pub(crate) static BENCHMARK_FRAMES: AtomicU32 = AtomicU32::new(0);

pub(crate) fn benchmark_enabled() -> bool {
    BENCHMARK_FRAMES.load(Ordering::Relaxed) > 0
}

fn take_benchmark_frame() -> bool {
    let remaining = BENCHMARK_FRAMES.load(Ordering::Relaxed);
    if remaining == 0 {
        return false;
    }
    if remaining == 1 {
        super::vk::log("[gpui_ohos] benchmark finished");
    }
    BENCHMARK_FRAMES.store(remaining - 1, Ordering::Relaxed);
    true
}

pub(crate) struct WindowCallbacks {
    request_frame: Option<Box<dyn FnMut(RequestFrameOptions)>>,
    input: Option<Box<dyn FnMut(PlatformInput) -> DispatchEventResult>>,
    active_status_change: Option<Box<dyn FnMut(bool)>>,
    hover_status_change: Option<Box<dyn FnMut(bool)>>,
    resize: Option<Box<dyn FnMut(Size<Pixels>, f32)>>,
    moved: Option<Box<dyn FnMut()>>,
    should_close: Option<Box<dyn FnMut() -> bool>>,
    close: Option<Box<dyn FnOnce()>>,
    appearance_changed: Option<Box<dyn FnMut()>>,
    hit_test_window_control: Option<Box<dyn FnMut() -> Option<WindowControlArea>>>,
    visibility_change: Option<Box<dyn FnMut(WindowVisibility)>>,
    display_changed: Option<Box<dyn FnMut()>>,
}

impl Default for WindowCallbacks {
    fn default() -> Self {
        Self {
            request_frame: None,
            input: None,
            active_status_change: None,
            hover_status_change: None,
            resize: None,
            moved: None,
            should_close: None,
            close: None,
            appearance_changed: None,
            hit_test_window_control: None,
            visibility_change: None,
            display_changed: None,
        }
    }
}

/// Text read from the editor for the input method.
///
/// Reading it costs a copy of everything it covers and the platform asks on every
/// frame, so it is read again only when a frame was drawn since the last read: gpui
/// draws only when the scene was invalidated and an edit always invalidates it. The
/// interval keeps a scene invalidated on every frame — a selection being dragged —
/// from paying for the copy on every frame.
struct ImeText {
    text: Arc<String>,
    /// UTF-16 offset in the document where the text starts.
    start: usize,
    /// How many UTF-16 units it covers.
    units: usize,
    /// The frame this text was read at.
    drawn: u64,
    /// When it was read.
    taken: Instant,
}

/// Shortest interval between two reads of the editor's text.
const IME_TEXT_INTERVAL: Duration = Duration::from_millis(100);

/// State shared between the boxed PlatformWindow owned by GPUI and the
/// OhosPlatform, which needs to drive frames and surface changes.
pub(crate) struct WindowShared {
    /// Host-side window id ("gpui_surface" or "gpui_surface_N").
    id: String,
    /// Whether this is the window bound to the primary surface.
    ///
    /// The main window is a state the platform tracks. It used to be a name
    /// comparison against the host's primary id, which broke the moment anything
    /// else carried that name.
    is_primary: Cell<bool>,
    surface: Rc<RefCell<SurfaceState>>,
    bounds: RefCell<Bounds<Pixels>>,
    scale: Cell<f32>,
    display: OhosDisplay,
    input_handler: RefCell<Option<PlatformInputHandler>>,
    callbacks: RefCell<WindowCallbacks>,
    renderer: RefCell<Option<VkRenderer>>,
    /// Native window the current renderer was built for, as an address.
    ///
    /// A rebuilt surface hands over a different native window while the renderer
    /// stays bound to the old one, so the renderer has to be rebuilt too; the
    /// pointer is kept as an address because it is only ever compared.
    renderer_window: Cell<usize>,
    pointer_position: Cell<Point<Pixels>>,
    pressed_button: Cell<Option<MouseButton>>,
    /// 上一次按下落在哪里、什么时候、按的哪个键。
    ///
    /// gpui 不替平台算多击：`click_count` 由每个后端自己维护，Windows、Linux、Web
    /// 各有各的那一份。这里少算过一次，双击选词在鸿蒙上一直没生效过。
    last_click_position: Cell<Point<Pixels>>,
    last_click_at: Cell<Option<Instant>>,
    click_button: Cell<MouseButton>,
    click_count: Cell<usize>,
    active: Cell<bool>,
    /// Set while the host reports the window as not shown, which is what makes a
    /// hidden window stop asking for frames.
    hidden: Cell<bool>,
    /// Whether the pointer is over this window. Nothing has entered a window before
    /// the host's first hover event.
    hovered: Cell<bool>,
    fullscreen: Cell<bool>,
    appearance: Cell<WindowAppearance>,
    /// Caret rectangle in logical window coordinates, for the IME panel.
    ime_cursor: Cell<Bounds<Pixels>>,
    /// The editor text last mirrored to the input method.
    ime_text: RefCell<Option<ImeText>>,
    render_failure_logged: Cell<bool>,
    frame_count: Cell<u64>,
    /// Set when the host destroyed this window's surface.
    closed: Cell<bool>,
    /// The last visibility GPUI asked for, so repeated requests are a no-op.
    /// 上一次的键盘请求：可见性与它所属的焦点代数。
    ///
    /// 两者一起才是一个输入目标：切换标签页时可见性不变、代数变了，那是一次新的
    /// 请求，必须让输入法重新绑到新目标上。
    keyboard_target: Cell<(bool, u64)>,
    atlas: Arc<OhosAtlas>,
    /// Atlas regions that were taken but not yet copied into a texture: a frame
    /// can be dropped before its command buffer runs, and the atlas has already
    /// forgotten those regions by then.
    pending_uploads: RefCell<Vec<AtlasUpload>>,
    /// 下一帧必须送到显示，即使内容一点没变。
    ///
    /// 平时 gpui 只在内容变化时才叫这一侧提交，帧数跟着内容走；首帧、窗口尺寸变化、
    /// surface 重建与窗口重新可见这几种情况下没有内容变化可依，显示上却留着旧的画面，
    /// 所以由这里显式要求一次，经 `require_presentation` 交给 gpui。
    present_due: Cell<bool>,
    #[allow(dead_code)]
    foreground_executor: ForegroundExecutor,
}

impl WindowShared {
    pub(crate) fn new(
        id: String,
        surface: Rc<RefCell<SurfaceState>>,
        _params: WindowParams,
        foreground_executor: ForegroundExecutor,
    ) -> Rc<Self> {
        let (w, h) = {
            let s = surface.borrow();
            (s.width, s.height)
        };
        let scale = SCALE;
        let bounds = Bounds::new(
            point(px(0.0), px(0.0)),
            Size {
                width: px(w as f32 / scale),
                height: px(h as f32 / scale),
            },
        );
        Rc::new(Self {
            id,
            is_primary: Cell::new(false),
            surface,
            bounds: RefCell::new(bounds),
            scale: Cell::new(scale),
            display: OhosDisplay::new(w, h, scale),
            input_handler: RefCell::new(None),
            callbacks: RefCell::new(WindowCallbacks::default()),
            renderer: RefCell::new(None),
            renderer_window: Cell::new(0),
            pointer_position: Cell::new(point(px(0.0), px(0.0))),
            pressed_button: Cell::new(None),
            last_click_position: Cell::new(point(px(0.0), px(0.0))),
            last_click_at: Cell::new(None),
            click_button: Cell::new(MouseButton::Left),
            click_count: Cell::new(0),
            active: Cell::new(true),
            hidden: Cell::new(false),
            hovered: Cell::new(false),
            fullscreen: Cell::new(false),
            appearance: Cell::new(WindowAppearance::Light),
            ime_cursor: Cell::new(Bounds::new(
                point(px(0.0), px(0.0)),
                Size {
                    width: px(2.0),
                    height: px(20.0),
                },
            )),
            render_failure_logged: Cell::new(false),
            frame_count: Cell::new(0),
            ime_text: RefCell::new(None),
            closed: Cell::new(false),
            keyboard_target: Cell::new((false, 0)),
            atlas: Arc::new(OhosAtlas::new()),
            pending_uploads: RefCell::new(Vec::new()),
            present_due: Cell::new(true),
            foreground_executor,
        })
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn mark_primary(&self) {
        self.is_primary.set(true);
    }

    /// Whether this is the main window. Its close belongs to the system's own
    /// close button, which asks the application first.
    pub(crate) fn is_primary(&self) -> bool {
        self.is_primary.get()
    }

    pub(crate) fn mark_closed(&self) {
        self.closed.set(true);
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.get()
    }

    pub(crate) fn request_frame(&self) {
        let mut callback = self.callbacks.borrow_mut().request_frame.take();
        if let Some(cb) = callback.as_mut() {
            cb(RequestFrameOptions {
                require_presentation: self.present_due.get(),
                force_render: benchmark_enabled(),
                // 宿主从 vsync 回调直接送这一帧，属于系统回调。
                signal_at: None,
                signal_source: FrameRequestSource::NativeCallback,
            });
        }
        self.callbacks.borrow_mut().request_frame = callback;
    }

    /// 要求下一帧无论如何都提交一次，见 `present_due`。
    pub(crate) fn require_present(&self) {
        self.present_due.set(true);
    }

    /// 光标两侧的文本、光标与锚点的位置（都是 UTF-16），以及光标矩形。
    ///
    /// 光标每一拍都读：输入法靠它跟随候选窗。文本只在可能变过时重读，由
    /// `text_around_caret` 决定。
    pub(crate) fn ime_context(&self) -> Option<TextAroundCaret> {
        let cursor = self.ime_cursor.get();
        let mut guard = self.input_handler.borrow_mut();
        let handler = guard.as_mut()?;
        let selection = handler.selected_text_range(true)?;
        let caret = selection.range.end;
        let anchor = selection.range.start;
        let (text, start) = self.text_around_caret(handler, caret)?;
        // 切点按 UTF-16 单位算：一个非基本平面字符占两个单位，按字符数切会把索引与
        // 输入法那侧的单位对不上。
        let units: Vec<u16> = text.encode_utf16().collect();
        let caret_in_window = caret.saturating_sub(start).min(units.len());
        let left = String::from_utf16_lossy(&units[..caret_in_window]);
        let right = String::from_utf16_lossy(&units[caret_in_window..]);
        Some(TextAroundCaret {
            left,
            right,
            cursor_index: caret_in_window as i32,
            anchor_index: anchor.saturating_sub(start) as i32,
            cursor,
        })
    }

    /// The text the input method mirrors: a window of the document around the caret,
    /// and the UTF-16 offset it starts at.
    ///
    /// The input method is never shown more than `IME_TEXT_LIMIT` units, so a wider
    /// read copies the rest of the document for nothing. A caret that has left the
    /// window makes it unusable whatever the document did, so that re-reads it.
    fn text_around_caret(
        &self,
        handler: &mut PlatformInputHandler,
        caret: usize,
    ) -> Option<(Arc<String>, usize)> {
        let cached = self.ime_text.borrow();
        if let Some(mirrored) = cached.as_ref() {
            let covers = caret >= mirrored.start && caret <= mirrored.start + mirrored.units;
            if covers
                && (mirrored.drawn == self.frame_count.get()
                    || mirrored.taken.elapsed() < IME_TEXT_INTERVAL)
            {
                return Some((mirrored.text.clone(), mirrored.start));
            }
        }
        drop(cached);
        let requested = caret.saturating_sub(IME_TEXT_LIMIT / 2);
        let requested = requested..requested.saturating_add(IME_TEXT_LIMIT);
        let mut adjusted = None;
        let text = handler.text_for_range(requested.clone(), &mut adjusted);
        // 编辑器在文档两端只能给出更短的一段，并把实际范围报回来：这份文本从它给出的
        // 位置开始，不从请求的位置开始。
        let start = adjusted.map_or(requested.start, |range| range.start);
        let text = match text {
            Some(text) => text,
            // 取不到文本时沿用上一次那一份：这一拍输入法仍然要知道光标在哪里。
            None => {
                let cached = self.ime_text.borrow();
                let mirrored = cached.as_ref()?;
                return Some((mirrored.text.clone(), mirrored.start));
            }
        };
        let units = text.encode_utf16().count();
        let text = Arc::new(text);
        *self.ime_text.borrow_mut() = Some(ImeText {
            text: text.clone(),
            start,
            units,
            drawn: self.frame_count.get(),
            taken: Instant::now(),
        });
        Some((text, start))
    }

    pub(crate) fn shares_surface(&self, other: &Rc<RefCell<SurfaceState>>) -> bool {
        Rc::ptr_eq(&self.surface, other)
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active.get()
    }

    /// The button a press left held, if one did.
    pub(crate) fn pressed_button(&self) -> Option<MouseButton> {
        self.pressed_button.get()
    }

    /// Record a hover change reported by the host, so the application sees the
    /// window the pointer is really over.
    pub(crate) fn set_hovered(&self, hovered: bool) {
        if self.hovered.get() == hovered {
            return;
        }
        self.hovered.set(hovered);
        let mut callback = self.callbacks.borrow_mut().hover_status_change.take();
        if let Some(callback) = callback.as_mut() {
            callback(hovered);
        }
        self.callbacks.borrow_mut().hover_status_change = callback;
    }

    pub(crate) fn has_rendered(&self) -> bool {
        self.frame_count.get() > 0
    }

    pub(crate) fn set_active(&self, active: bool) {
        if self.active.get() == active {
            return;
        }
        self.active.set(active);
        if active {
            // 窗口重新拿到焦点就是它又摆在前面了：显示上留着的是它被盖住之前的那一幅。
            self.require_present();
        }
        let mut callback = self.callbacks.borrow_mut().active_status_change.take();
        if let Some(callback) = callback.as_mut() {
            callback(active);
        }
        self.callbacks.borrow_mut().active_status_change = callback;
    }

    pub(crate) fn set_fullscreen(&self, fullscreen: bool) {
        self.fullscreen.set(fullscreen);
    }

    pub(crate) fn set_appearance(&self, appearance: WindowAppearance) {
        if self.appearance.get() == appearance {
            return;
        }
        self.appearance.set(appearance);
        let mut callback = self.callbacks.borrow_mut().appearance_changed.take();
        if let Some(callback) = callback.as_mut() {
            callback();
        }
        self.callbacks.borrow_mut().appearance_changed = callback;
    }

    /// Ask the application whether this window may close. Saying yes means the
    /// platform may close it straight away; the application that has to save
    /// something first closes the window itself once it is done.
    pub(crate) fn should_close(&self) -> bool {
        let mut callback = self.callbacks.borrow_mut().should_close.take();
        let allowed = match callback.as_mut() {
            Some(callback) => callback(),
            None => true,
        };
        self.callbacks.borrow_mut().should_close = callback;
        allowed
    }

    /// Tell the application the platform window is gone.
    ///
    /// Without this the application only cleared a window it closed itself, so a
    /// window closed from the system stayed in the session and came back.
    pub(crate) fn notify_closed(&self) {
        let close = self.callbacks.borrow_mut().close.take();
        super::vk::log(&format!(
            "[gpui_ohos] window {} closed: callback {}",
            self.id,
            if close.is_some() { "found" } else { "missing" }
        ));
        if let Some(close) = close {
            close();
        }
    }

    /// Apply an IME command to the focused input handler.
    pub(crate) fn handle_ime(&self, command: &super::inputmethod::ImeCommand) {
        use super::inputmethod::ImeCommand;
        if let ImeCommand::MoveCursor(direction) = command {
            let key = match direction {
                1 => "up",
                2 => "down",
                3 => "left",
                4 => "right",
                _ => return,
            };
            self.dispatch_logical_key(key, None, 1);
            return;
        }
        let mut guard = self.input_handler.borrow_mut();
        let Some(handler) = guard.as_mut() else {
            // Silent before, which left "the composition showed and nothing
            // happened" with no trace at all.
            super::vk::log(&format!(
                "[gpui_ohos] ime dropped for {}: no input handler",
                self.id
            ));
            return;
        };
        // A handler that keeps no text of its own - the terminal is one - reports an
        // empty range, and replacing that with nothing swallowed the key. There is
        // nothing to delete there, so the key is dispatched once the handler is
        // released and the view decides.
        let mut keys_to_dispatch: Option<(Key, usize)> = None;
        match command {
            ImeCommand::Commit(text) => insert_text(handler, text),
            ImeCommand::Backspace(count) => match deletion_range(handler, *count, true) {
                Some(range) => handler.replace_text_in_range(Some(range), ""),
                None => keys_to_dispatch = Some((Key::BACKSPACE, (*count).max(1))),
            },
            ImeCommand::DeleteForward(count) => match deletion_range(handler, *count, false) {
                Some(range) => handler.replace_text_in_range(Some(range), ""),
                None => keys_to_dispatch = Some((Key::DELETE, (*count).max(1))),
            },
            ImeCommand::Preview { text, start, end } => {
                // start/end are UTF-16 offsets; -1/-1 means "the whole preview".
                let range = if *start < 0 || *end < 0 {
                    handler.marked_text_range()
                } else {
                    Some(*start as usize..*end as usize)
                };
                handler.replace_and_mark_text_in_range(range, text, None);
            }
            ImeCommand::ClearPreview => {
                handler.unmark_text();
            }
            // 输入法替应用接下的回车：按键路径上不会有它了，这里补一次分派。
            ImeCommand::Enter => keys_to_dispatch = Some((Key::ENTER, 1)),
            ImeCommand::MoveCursor(_) => {}
        }
        drop(guard);
        if let Some((key, count)) = keys_to_dispatch {
            self.dispatch_logical_key(key.name, key.text, count);
        }
    }

    /// 把一个逻辑按键投给输入处理器：动作发生在按下，抬起只用来配对。
    ///
    /// 两者都要发。只发按下的话，编辑器那边的按键状态永远停在「按住」，下一次同名
    /// 按键会被当成重复而不是新的一次。
    fn dispatch_logical_key(&self, key: &str, text: Option<char>, count: usize) {
        for _ in 0..count {
            let keystroke = crate::Keystroke {
                modifiers: Default::default(),
                key: key.to_string(),
                key_char: text.map(|text| text.to_string()),
            };
            self.dispatch_input(PlatformInput::KeyDown(crate::KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            }));
            self.dispatch_input(PlatformInput::KeyUp(crate::KeyUpEvent { keystroke }));
        }
    }

    pub(crate) fn dispatch_input(&self, input: PlatformInput) -> DispatchEventResult {
        let mut callback = self.callbacks.borrow_mut().input.take();
        let mut result = DispatchEventResult::default();
        if let Some(cb) = callback.as_mut() {
            result = cb(input);
        } else {
            super::vk::log("[gpui_ohos] input dropped: no handler installed");
        }
        self.callbacks.borrow_mut().input = callback;
        result
    }

    /// Type text that arrives outside the input method.
    ///
    /// The input method only hands over the keys it composes with, so digits and punctuation
    /// reach the key path instead, and text enters the application through the input handler
    /// alone.
    pub(crate) fn dispatch_text(&self, text: &str) {
        let mut guard = self.input_handler.borrow_mut();
        let Some(handler) = guard.as_mut() else {
            super::vk::log(&format!(
                "[gpui_ohos] text dropped for {}: no input handler",
                self.id
            ));
            return;
        };
        insert_text(handler, text);
    }

    /// Called by the platform when the XComponent surface changes size.
    pub(crate) fn on_surface_resized(&self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let scale = self.scale.get();
        let new_bounds = Bounds::new(
            point(px(0.0), px(0.0)),
            Size {
                width: px(width as f32 / scale),
                height: px(height as f32 / scale),
            },
        );
        *self.bounds.borrow_mut() = new_bounds;
        if let Some(renderer) = self.renderer.borrow_mut().as_mut() {
            if let Err(error) = renderer.resize(width, height) {
                super::vk::log(&format!("[gpui_ohos] swapchain resize failed: {error}"));
            }
        }
        let mut callback = self.callbacks.borrow_mut().resize.take();
        if let Some(cb) = callback.as_mut() {
            cb(new_bounds.size, scale);
        }
        self.callbacks.borrow_mut().resize = callback;
        // 尺寸变了但内容可能一个像素都没变（布局重算结果相同），旧尺寸的那一幅已经
        // 不该留在显示上。
        self.require_present();
    }

    fn ensure_renderer(&self) -> bool {
        let (window, width, height, valid) = {
            let s = self.surface.borrow();
            (s.window, s.width, s.height, s.valid)
        };
        if !valid || window.is_null() {
            return false;
        }
        if self.renderer.borrow().is_some() {
            if self.renderer_window.get() == window as usize {
                return true;
            }
            // Keeping a renderer built for the previous native window would draw
            // into a window that no longer exists; drop it first so its own
            // teardown runs before a replacement is created.
            super::vk::log("[gpui_ohos] native window changed, rebuilding the renderer");
            *self.renderer.borrow_mut() = None;
        }
        match VkRenderer::new(window, width, height) {
            Ok(renderer) => {
                super::vk::log(&format!(
                    "[gpui_ohos] Vulkan renderer ready: {}x{}",
                    renderer.size().0,
                    renderer.size().1
                ));
                if let Some(specs) = renderer.gpu_specs() {
                    super::vk::log(&format!(
                        "[gpui_ohos] GPU: {} | {} | {}",
                        specs.device_name, specs.driver_name, specs.driver_info
                    ));
                }
                // The first frame can paint before a renderer exists, so the atlas
                // learns the device's image limit here rather than at construction.
                self.atlas
                    .set_device_limit(renderer.max_image_dimension_2d());
                *self.renderer.borrow_mut() = Some(renderer);
                self.renderer_window.set(window as usize);
                // A new native window means the compositor keeps showing whatever
                // the one before it last held, so this frame has to reach the display.
                self.require_present();
                true
            }
            Err(error) => {
                if !self.render_failure_logged.get() {
                    self.render_failure_logged.set(true);
                    super::vk::log(&format!("[gpui_ohos] Vulkan init failed: {error}"));
                }
                false
            }
        }
    }

    pub(crate) fn render(&self, scene: &Scene) {
        if self.closed.get() || !self.ensure_renderer() {
            return;
        }
        take_benchmark_frame();
        let frame = self.frame_count.get() + 1;
        self.frame_count.set(frame);
        if frame % 120 == 1 {
            super::vk::log(&format!(
                "[gpui_ohos] frame {frame} quads={} glyphs={}",
                scene.quads.len(),
                scene.monochrome_sprites.len()
            ));
        }
        let work_started = std::time::Instant::now();
        // 场景到这里就已经算完了（gpui 的布局、文本整形、绘制都在 `request_frames` 里
        // 这一步之前）。它和后面两段加起来才是 `draw`，分开才知道该优化谁。
        super::frame_probe::end_paint();
        // 场景已经算完，这里顺手记一下它有多大：`paint` 贵而场景小，就是"算得贵"，
        // 场景大才是"画得多"。
        super::frame_probe::note_scene(
            scene.quads.len() as u32,
            scene.paths.len() as u32,
            (scene.monochrome_sprites.len()
                + scene.subpixel_sprites.len()
                + scene.polychrome_sprites.len()) as u32,
            scene.underlines.len() as u32,
        );
        // Regions a dropped frame never copied stay in front of this batch, so nothing
        // the atlas handed over is lost.
        let mut uploads = self.pending_uploads.borrow_mut();
        uploads.extend(self.atlas.take_uploads());
        let (atlas_w, atlas_h) = self.atlas.texture_size(AtlasTextureKind::Monochrome);
        let (sprite_w, sprite_h) = self.atlas.texture_size(AtlasTextureKind::Polychrome);
        let presented = if let Some(renderer) = self.renderer.borrow_mut().as_mut() {
            let (width, height) = renderer.size();
            // 场景转顶点：路径细分、字形排版都在这一个调用里，它自己也会随内容涨。
            let build_started = std::time::Instant::now();
            let (quads, paths, path_curve_vertices, glyphs, sprites, batches) =
                build_draw_list(scene, width, height, atlas_w, atlas_h, sprite_w, sprite_h);
            super::frame_probe::note_part(super::frame_probe::Part::Build, build_started.elapsed());
            match renderer.render_scene(
                CLEAR_COLOR,
                &quads,
                &paths,
                &path_curve_vertices,
                &glyphs,
                &sprites,
                &batches,
                &uploads,
                super::vk::AtlasExtents {
                    text: (atlas_w, atlas_h),
                    sprites: (sprite_w, sprite_h),
                },
            ) {
                Ok(presented) => {
                    // Only a frame that reached the display ran its copies; one that
                    // was dropped keeps them for the next attempt.
                    if presented {
                        uploads.clear();
                    }
                    presented
                }
                Err(error) => {
                    super::vk::log(&format!("[gpui_ohos] render failed: {error}"));
                    true
                }
            }
        } else {
            false
        };
        // 已经送到显示才算还清了这一帧；没送到的下一次请求还要再要一次。
        if presented {
            self.present_due.set(false);
        }
        // What a frame costs on the CPU decides how fast it could go on a display that
        // asks for more, since presenting itself is paced by the display.
        static CPU_SAMPLE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let sample = CPU_SAMPLE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if sample % 60 == 0 {
            super::vk::log(&format!(
                // Scene building and presenting, including waiting for the compositor.
                "[gpui_ohos] frame cpu {}us",
                work_started.elapsed().as_micros()
            ));
        }
    }

    /// 记下这次按下并发出事件。
    ///
    /// 这是第几击由这一侧算：gpui 不替平台算，Windows、Linux、Web 各有各的那一份。
    /// 长按要的是编辑器眼里的一次双击（选中按住处的那一个词），而手指只按了一次，
    /// 那种情况由 `long_press` 直接给 2。
    fn press(&self, button: MouseButton, position: Point<Pixels>, click_count: usize) {
        self.pointer_position.set(position);
        self.pressed_button.set(Some(button));
        // 抬起报的是按下时的次数，所以这里要把状态写上：长按给的是 2，不写的话抬起会
        // 报上一次点击留下的数。同时记下时刻，否则下一次轻点会凑出一次并不存在的连击。
        self.click_count.set(click_count);
        self.last_click_at.set(Some(Instant::now()));
        self.last_click_position.set(position);
        self.click_button.set(button);
        self.dispatch_input(PlatformInput::MouseDown(MouseDownEvent {
            button,
            position,
            // 修饰键只有一份真相，由按键路径累积，这里读的是同一处。
            modifiers: super::modifiers(),
            click_count,
            first_mouse: false,
        }));
    }

    /// 按下，并记一次点击。
    pub(crate) fn pointer_down(&self, button: MouseButton, position: Point<Pixels>) {
        let click_count = self.click_count_for(button, position);
        self.press(button, position, click_count);
    }

    /// 长按：光标落在按住处，并选中那里的一个词。
    ///
    /// 编辑器对「选中一个词」的实现就是双击（`editor/src/selection.rs` 里
    /// `click_count == 2` 取 `surrounding_word`），所以这里报 2；次数不经过点击计数，
    /// 否则手指只按了一次，计数会给出 1。
    pub(crate) fn long_press(&self, position: Point<Pixels>) {
        self.press(MouseButton::Left, position, 2);
    }

    /// 这次按下属于第几击。
    ///
    /// 时间、位置与按钮都在容差内才算连击，否则重头数：两下隔得远、隔得久，或者
    /// 换了一个键，都是独立的单次点击。状态由 `press` 写，这里只读。
    fn click_count_for(&self, button: MouseButton, position: Point<Pixels>) -> usize {
        let repeats = self.last_click_at.get().is_some_and(|last| {
            let previous = self.last_click_position.get();
            let dx = f32::from(position.x) - f32::from(previous.x);
            let dy = f32::from(position.y) - f32::from(previous.y);
            self.click_button.get() == button
                && last.elapsed() < MULTI_CLICK_INTERVAL
                && (dx * dx + dy * dy).sqrt() < MULTI_CLICK_RADIUS
        });
        if repeats {
            self.click_count.get() + 1
        } else {
            1
        }
    }

    pub(crate) fn pointer_up(&self, button: MouseButton, position: Point<Pixels>) {
        self.pointer_position.set(position);
        self.pressed_button.set(None);
        // 抬起报的是这次按下时的那个次数：编辑器按它决定一次拖选是扩到词还是扩到行。
        let click_count = self.click_count.get();
        self.dispatch_input(PlatformInput::MouseUp(MouseUpEvent {
            button,
            position,
            modifiers: super::modifiers(),
            click_count,
        }));
    }

    pub(crate) fn pointer_move(&self, position: Point<Pixels>) {
        self.pointer_position.set(position);
        self.dispatch_input(PlatformInput::MouseMove(MouseMoveEvent {
            position,
            pressed_button: self.pressed_button.get(),
            modifiers: super::modifiers(),
        }));
    }

    pub(crate) fn scroll(
        &self,
        position: Point<Pixels>,
        delta: Point<Pixels>,
        phase: TouchPhase,
        source: ScrollSource,
    ) {
        self.pointer_position.set(position);
        self.dispatch_input(PlatformInput::Scroll(ScrollEvent {
            position,
            delta: ScrollDelta::Pixels(delta),
            modifiers: super::modifiers(),
            touch_phase: phase,
            source,
        }));
    }
}

pub(crate) struct OhosWindow {
    shared: Rc<WindowShared>,
}

/// Whether closing a window from the application also closes the platform window.
///
/// Applies to every window but the main one: ending the ability behind a window takes the
/// whole application down, and the main window belongs to the entry ability.
const CLOSE_WINDOW_WITH_APP: bool = true;

/// Set once the application has asked to quit.
///
/// Windows dropped as part of that quit must not each ask the host to close
/// their own window: the host is already ending the whole application, and doing
/// both left white windows behind, because the host destroyed the surfaces while
/// the window's own instance was going away.
pub(crate) static QUITTING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

impl Drop for OhosWindow {
    fn drop(&mut self) {
        // The application drops this whenever it closes a window itself, and that
        // is the only notice this side gets of it. Without marking the window
        // closed the frame loop kept asking a window the application no longer
        // had to draw, and every frame came back "window not found".
        super::vk::log(&format!(
            "[gpui_ohos] dropped by the application: {} (primary={})",
            self.shared.id(),
            self.shared.is_primary()
        ));
        self.shared.mark_closed();
        super::inputmethod::forget(self.shared.id());
        // Never for the main window. It belongs to the entry ability, and asking
        // the host to close it takes that ability - and with it the whole user
        // interface - down, which is what left every other window blank. The
        // system's own close button is the only thing that should end it, and that
        // path asks the application first.
        let is_main = self.shared.is_primary();
        if CLOSE_WINDOW_WITH_APP && !is_main && !QUITTING.load(std::sync::atomic::Ordering::Relaxed)
        {
            host::window_op_for(self.shared.id(), host::op::CLOSE_WINDOW, "");
        }
    }
}

impl OhosWindow {
    pub(crate) fn new(shared: Rc<WindowShared>) -> Self {
        Self { shared }
    }
}

impl HasWindowHandle for OhosWindow {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let window: *mut c_void = self.shared.surface.borrow().window;
        let native_window = NonNull::new(window).ok_or(HandleError::Unavailable)?;
        let raw = RawWindowHandle::OhosNdk(OhosNdkWindowHandle::new(native_window));
        // SAFETY: the OHNativeWindow outlives this window while the surface is alive.
        unsafe { Ok(WindowHandle::borrow_raw(raw)) }
    }
}

impl HasDisplayHandle for OhosWindow {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Ok(DisplayHandle::ohos())
    }
}

impl PlatformWindow for OhosWindow {
    fn bounds(&self) -> Bounds<Pixels> {
        *self.shared.bounds.borrow()
    }

    fn is_maximized(&self) -> bool {
        false
    }

    fn window_bounds(&self) -> WindowBounds {
        WindowBounds::Windowed(*self.shared.bounds.borrow())
    }

    fn content_size(&self) -> Size<Pixels> {
        self.shared.bounds.borrow().size
    }

    fn resize(&mut self, size: Size<Pixels>) {
        let origin = self.shared.bounds.borrow().origin;
        *self.shared.bounds.borrow_mut() = Bounds::new(origin, size);
    }

    fn scale_factor(&self) -> f32 {
        self.shared.scale.get()
    }

    fn appearance(&self) -> WindowAppearance {
        self.shared.appearance.get()
    }

    fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        Some(Rc::new(self.shared.display.clone()) as Rc<dyn PlatformDisplay>)
    }

    fn mouse_position(&self) -> Point<Pixels> {
        self.shared.pointer_position.get()
    }

    fn modifiers(&self) -> Modifiers {
        super::modifiers()
    }

    fn capslock(&self) -> Capslock {
        Capslock::default()
    }

    fn set_text_input_configuration(&mut self, configuration: crate::TextInputConfiguration) {
        // 编辑器每一帧都算一次它想要的确认键形态。输入法只在变化时需要知道，判断与
        // 推送都在下面那一处，这里只把值交过去。
        super::inputmethod::set_enter_key(configuration.input_action);
    }

    fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
        *self.shared.input_handler.borrow_mut() = Some(input_handler);
    }

    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        self.shared.input_handler.borrow_mut().take()
    }

    fn prompt(
        &self,
        _level: PromptLevel,
        _msg: &str,
        _detail: Option<&str>,
        _answers: &[PromptButton],
    ) -> Option<oneshot::Receiver<usize>> {
        None
    }

    fn activate(&self) {
        self.shared.active.set(true);
        self.shared.require_present();
        let mut callback = self
            .shared
            .callbacks
            .borrow_mut()
            .active_status_change
            .take();
        if let Some(cb) = callback.as_mut() {
            cb(true);
        }
        self.shared.callbacks.borrow_mut().active_status_change = callback;
    }

    fn is_active(&self) -> bool {
        self.shared.active.get()
    }

    fn is_hovered(&self) -> bool {
        self.shared.hovered.get()
    }

    fn background_appearance(&self) -> WindowBackgroundAppearance {
        WindowBackgroundAppearance::Opaque
    }

    fn set_title(&mut self, title: &str) {
        host::window_op_for(self.shared.id(), host::op::SET_TITLE, title);
    }

    fn set_background_appearance(&self, appearance: WindowBackgroundAppearance) {
        // Driven by the theme: a theme with a transparent or blurred background
        // needs the window itself to be see-through, and leaving this empty made
        // every theme opaque whatever it asked for.
        let value = match appearance {
            WindowBackgroundAppearance::Opaque => "opaque",
            WindowBackgroundAppearance::Transparent => "transparent",
            WindowBackgroundAppearance::Blurred => "blurred",
            // The Mica backdrops are a Windows idea; a blur is the closest the
            // platform here has, and it is free to ignore it.
            WindowBackgroundAppearance::MicaBackdrop
            | WindowBackgroundAppearance::MicaAltBackdrop => "blurred",
        };
        host::window_op_for(self.shared.id(), host::op::SET_BACKGROUND, value);
    }

    fn minimize(&self) {
        host::window_op_for(self.shared.id(), host::op::MINIMIZE, "");
    }

    fn zoom(&self) {
        host::window_op_for(self.shared.id(), host::op::MAXIMIZE, "");
    }

    fn toggle_fullscreen(&self) {
        let target = if self.shared.fullscreen.get() {
            "0"
        } else {
            "1"
        };
        host::window_op_for(self.shared.id(), host::op::SET_FULLSCREEN, target);
    }

    fn is_fullscreen(&self) -> bool {
        self.shared.fullscreen.get()
    }

    fn on_request_frame(&self, callback: Box<dyn FnMut(RequestFrameOptions)>) {
        self.shared.callbacks.borrow_mut().request_frame = Some(callback);
    }

    /// 空实现是这里的正解，沿用 trait 的默认实现。宿主每次刷新都无条件送来
    /// 一次请求，帧请求源从不停止，这个入口要唤醒的东西不存在；把它接到
    /// `want_tick` 上只会让帧在结束前替自己请求下一帧，而主循环在画之前就取走
    /// 了那个标志，于是每一轮都把下一轮从睡眠里救回来（实测一秒 8493 轮）。
    /// macOS、Windows、X11 也都是默认的空实现。
    fn schedule_frame(&self) {}

    /// 与 `schedule_frame` 同理：`invalidator.wake_platform` 在同一个条件下
    /// 紧跟着调它，两者只要有一个接回 `want_tick`，帧内自我续接就成立。
    fn frame_waker(&self) -> Option<std::rc::Rc<dyn Fn()>> {
        None
    }

    fn on_input(&self, callback: Box<dyn FnMut(PlatformInput) -> DispatchEventResult>) {
        self.shared.callbacks.borrow_mut().input = Some(callback);
    }

    fn on_active_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.shared.callbacks.borrow_mut().active_status_change = Some(callback);
    }

    fn on_hover_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.shared.callbacks.borrow_mut().hover_status_change = Some(callback);
    }

    /// A window is hidden while the host says it is not shown; nothing else can make
    /// part of it invisible, because the surface belongs to a single XComponent.
    fn visibility(&self) -> WindowVisibility {
        if self.shared.hidden.get() {
            WindowVisibility::Hidden
        } else {
            WindowVisibility::Visible
        }
    }

    fn on_visibility_change(&self, callback: Box<dyn FnMut(WindowVisibility)>) {
        self.shared.callbacks.borrow_mut().visibility_change = Some(callback);
    }

    /// The display's bounds track the surface size, which the host reports through
    /// `surface_resized`, so a move to another display is not something it can report.
    fn on_display_changed(&self, callback: Box<dyn FnMut()>) {
        self.shared.callbacks.borrow_mut().display_changed = Some(callback);
    }

    fn on_resize(&self, callback: Box<dyn FnMut(Size<Pixels>, f32)>) {
        self.shared.callbacks.borrow_mut().resize = Some(callback);
    }

    fn on_moved(&self, callback: Box<dyn FnMut()>) {
        self.shared.callbacks.borrow_mut().moved = Some(callback);
    }

    fn on_should_close(&self, callback: Box<dyn FnMut() -> bool>) {
        self.shared.callbacks.borrow_mut().should_close = Some(callback);
    }

    fn on_close(&self, callback: Box<dyn FnOnce()>) {
        self.shared.callbacks.borrow_mut().close = Some(callback);
    }

    fn on_appearance_changed(&self, callback: Box<dyn FnMut()>) {
        self.shared.callbacks.borrow_mut().appearance_changed = Some(callback);
    }

    fn on_hit_test_window_control(&self, callback: Box<dyn FnMut() -> Option<WindowControlArea>>) {
        self.shared.callbacks.borrow_mut().hit_test_window_control = Some(callback);
    }

    fn draw(&self, scene: &Scene) {
        self.shared.render(scene);
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.shared.atlas.clone()
    }

    fn is_subpixel_rendering_supported(&self) -> bool {
        false
    }

    fn gpu_specs(&self) -> Option<GpuSpecs> {
        self.shared
            .renderer
            .borrow()
            .as_ref()
            .and_then(|renderer| renderer.gpu_specs())
    }

    fn update_ime_position(&self, bounds: Bounds<Pixels>) {
        self.shared.ime_cursor.set(bounds);
    }

    fn set_virtual_keyboard_visible(&self, visible: bool, focus_generation: u64) {
        // 去重按「可见性加焦点代数」。只看可见性的话，切换标签页前后都是要显示、
        // 值不变，于是输入法会一直绑在旧的那个编辑目标上，候选窗跟着焦点过去。
        let previous = self
            .shared
            .keyboard_target
            .replace((visible, focus_generation));
        if previous == (visible, focus_generation) {
            return;
        }
        // 请求带着窗口编号：一个输入法客户端服务整个进程，绑定到哪个窗口决定了系统
        // 会不会接受这次显示。
        if visible {
            super::inputmethod::show(self.shared.id(), focus_generation);
        } else {
            super::inputmethod::hide(self.shared.id());
        }
    }

    fn window_decorations(&self) -> Decorations {
        Decorations::Server
    }

    fn window_controls(&self) -> WindowControls {
        WindowControls {
            fullscreen: true,
            maximize: true,
            // Windows are self decorated, so the app has to draw the minimise
            // control itself; the host hides a sub window when it is pressed.
            minimize: true,
            window_menu: false,
        }
    }

    fn request_decorations(&self, decorations: crate::WindowDecorations) {
        // Hiding the system title bar is what lets the app blend its own into the
        // window, but it also removes the system controls, so it only happens
        // when the app says it draws client side decorations itself.
        let value = match decorations {
            crate::WindowDecorations::Client => "client",
            crate::WindowDecorations::Server => "server",
        };
        host::window_op_for(self.shared.id(), host::op::SET_DECOR, value);
    }

    fn show_window_menu(&self, _position: Point<Pixels>) {}

    fn start_window_move(&self) {
        host::window_op_for(self.shared.id(), host::op::START_MOVE, "");
    }

    fn can_start_external_drag(&self) -> bool {
        true
    }

    fn start_external_drag(&self, payload: &crate::ExternalDragPayload) -> bool {
        host::window_op_for(
            self.shared.id(),
            host::op::START_DRAG,
            &super::drag_payload(payload),
        );
        true
    }
}

/// Push one rectangle as two triangles.
#[allow(clippy::too_many_arguments)]
fn push_quad(
    vertices: &mut Vec<super::vk::QuadVertex>,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    screen_width: f32,
    screen_height: f32,
    fill: [f32; 4],
    radii: [f32; 4],
    border: f32,
    border_color: [f32; 4],
) {
    let half_width = width / 2.0;
    let half_height = height / 2.0;
    let center_x = x + half_width;
    let center_y = y + half_height;
    let corners = [
        (x, y),
        (x + width, y),
        (x + width, y + height),
        (x, y + height),
    ];
    for index in [0usize, 1, 2, 0, 2, 3] {
        let (px, py) = corners[index];
        vertices.push(super::vk::QuadVertex {
            x: px / screen_width * 2.0 - 1.0,
            y: 1.0 - py / screen_height * 2.0,
            local_x: px - center_x,
            local_y: py - center_y,
            half_width,
            half_height,
            radius_tl: radii[0],
            radius_tr: radii[1],
            radius_br: radii[2],
            radius_bl: radii[3],
            border,
            pad: 0.0,
            r: fill[0],
            g: fill[1],
            b: fill[2],
            a: fill[3],
            border_r: border_color[0],
            border_g: border_color[1],
            border_b: border_color[2],
            border_a: border_color[3],
        });
    }
}

/// Clip rect for one primitive, in device pixels and clamped to the surface.
///
/// GPUI intersects nested content masks while building the scene and snaps the
/// result to whole device pixels, so one rectangle per primitive is exact.
/// Returns None when the primitive is clipped away entirely.
fn scissor_for(
    mask: &ContentMask<ScaledPixels>,
    width: u32,
    height: u32,
) -> Option<(i32, i32, u32, u32)> {
    let left = mask.bounds.origin.x.as_f32().floor().max(0.0);
    let top = mask.bounds.origin.y.as_f32().floor().max(0.0);
    let right = (mask.bounds.origin.x.as_f32() + mask.bounds.size.width.as_f32())
        .ceil()
        .min(width as f32);
    let bottom = (mask.bounds.origin.y.as_f32() + mask.bounds.size.height.as_f32())
        .ceil()
        .min(height as f32);
    let extent_x = (right - left).max(0.0) as u32;
    let extent_y = (bottom - top).max(0.0) as u32;
    if extent_x == 0 || extent_y == 0 {
        // Fully clipped: the caller skips the draw instead of emitting an empty
        // scissor, which Vulkan rejects.
        None
    } else {
        Some((left as i32, top as i32, extent_x, extent_y))
    }
}

/// Emits one quad, reporting whether anything was emitted.
fn push_quad_primitive(
    vertices: &mut Vec<super::vk::QuadVertex>,
    quad: &Quad,
    screen_width: f32,
    screen_height: f32,
) -> bool {
    let Some(fill) = quad.background.as_solid() else {
        // Gradients and patterns are not rendered yet.
        return false;
    };
    let x = quad.bounds.origin.x.as_f32();
    let y = quad.bounds.origin.y.as_f32();
    let quad_width = quad.bounds.size.width.as_f32();
    let quad_height = quad.bounds.size.height.as_f32();
    if quad_width <= 0.0 || quad_height <= 0.0 {
        return false;
    }
    let fill = fill.to_rgb();
    let border_color = quad.border_color.to_rgb();
    let border = quad
        .border_widths
        .top
        .as_f32()
        .max(quad.border_widths.right.as_f32())
        .max(quad.border_widths.bottom.as_f32())
        .max(quad.border_widths.left.as_f32())
        .max(0.0);
    let radii = [
        quad.corner_radii.top_left.as_f32(),
        quad.corner_radii.top_right.as_f32(),
        quad.corner_radii.bottom_right.as_f32(),
        quad.corner_radii.bottom_left.as_f32(),
    ];
    push_quad(
        vertices,
        x,
        y,
        quad_width,
        quad_height,
        screen_width,
        screen_height,
        [fill.r, fill.g, fill.b, fill.a],
        radii,
        border,
        [
            border_color.r,
            border_color.g,
            border_color.b,
            border_color.a,
        ],
    );
    true
}

/// Emits one underline. Wavy underlines are still drawn straight.
fn push_underline_primitive(
    vertices: &mut Vec<super::vk::QuadVertex>,
    underline: &Underline,
    screen_width: f32,
    screen_height: f32,
) -> bool {
    let bounds = underline.bounds;
    let x = bounds.origin.x.as_f32();
    let y = bounds.origin.y.as_f32();
    let underline_width = bounds.size.width.as_f32();
    let underline_height = bounds.size.height.as_f32();
    if underline_width <= 0.0 || underline_height <= 0.0 {
        return false;
    }
    let color = underline.color.to_rgb();
    push_quad(
        vertices,
        x,
        y,
        underline_width,
        underline_height,
        screen_width,
        screen_height,
        [color.r, color.g, color.b, color.a],
        [0.0; 4],
        0.0,
        [0.0; 4],
    );
    true
}

/// Emits one path as one quad per tile.
///
/// The tiles arrive already binned at the display scale and clipped to the paint's
/// content mask, so the vertex stage only maps them to clip space; the curves stay
/// in a storage buffer, which the fragment shader indexes per pixel.
fn push_path_primitive(
    vertices: &mut Vec<super::vk::PathVertex>,
    tiles: &[PathTile],
    paints: &[PathPaint],
    screen_width: f32,
    screen_height: f32,
) -> bool {
    let before = vertices.len();
    for tile in tiles {
        let Some(paint) = paints.get(tile.paint as usize) else {
            continue;
        };
        let Some(fill) = paint.color.as_solid() else {
            continue;
        };
        let fill = fill.to_rgb();

        let left = tile.top_left.x;
        let top = tile.top_left.y;
        let right = tile.bottom_right.x;
        let bottom = tile.bottom_right.y;
        if right <= left || bottom <= top {
            continue;
        }
        let curve_box = [
            tile.curves_top_left.x,
            tile.curves_top_left.y,
            tile.curves_bottom_right.x,
            tile.curves_bottom_right.y,
        ];
        let push = |x: f32, y: f32, vertices: &mut Vec<super::vk::PathVertex>| {
            vertices.push(super::vk::PathVertex {
                x: x / screen_width * 2.0 - 1.0,
                y: 1.0 - y / screen_height * 2.0,
                curve_box,
                r: fill.r,
                g: fill.g,
                b: fill.b,
                a: fill.a,
                reference: [tile.reference.x, tile.reference.y],
                curve_start: tile.curve_start,
                curve_count: tile.curve_count,
                backdrop: tile.backdrop,
                even_odd: u32::from(paint.even_odd.as_bool()),
            });
        };
        push(left, top, vertices);
        push(right, top, vertices);
        push(left, bottom, vertices);
        push(right, top, vertices);
        push(right, bottom, vertices);
        push(left, bottom, vertices);
    }
    vertices.len() > before
}

/// Emits one monochrome sprite (a glyph).
fn push_glyph_primitive(
    vertices: &mut Vec<super::vk::GlyphVertex>,
    sprite: &MonochromeSprite,
    screen_width: f32,
    screen_height: f32,
    atlas_width: f32,
    atlas_height: f32,
) -> bool {
    let x = sprite.bounds.origin.x.as_f32();
    let y = sprite.bounds.origin.y.as_f32();
    let sprite_width = sprite.bounds.size.width.as_f32();
    let sprite_height = sprite.bounds.size.height.as_f32();
    if sprite_width <= 0.0 || sprite_height <= 0.0 {
        return false;
    }
    let tile = sprite.tile.bounds;
    let u0 = tile.origin.x.0 as f32 / atlas_width;
    let v0 = tile.origin.y.0 as f32 / atlas_height;
    let u1 = (tile.origin.x.0 + tile.size.width.0) as f32 / atlas_width;
    let v1 = (tile.origin.y.0 + tile.size.height.0) as f32 / atlas_height;
    let color = sprite.color.to_rgb();
    let x0 = x / screen_width * 2.0 - 1.0;
    let y0 = 1.0 - y / screen_height * 2.0;
    let x1 = (x + sprite_width) / screen_width * 2.0 - 1.0;
    let y1 = 1.0 - (y + sprite_height) / screen_height * 2.0;
    let vertex = |px: f32, py: f32, u: f32, v: f32| super::vk::GlyphVertex {
        x: px,
        y: py,
        u,
        v,
        r: color.r,
        g: color.g,
        b: color.b,
        a: color.a,
    };
    vertices.push(vertex(x0, y0, u0, v0));
    vertices.push(vertex(x1, y0, u1, v0));
    vertices.push(vertex(x1, y1, u1, v1));
    vertices.push(vertex(x0, y0, u0, v0));
    vertices.push(vertex(x1, y1, u1, v1));
    vertices.push(vertex(x0, y1, u0, v1));
    true
}

/// Emit one colour image quad. The tile already carries the pixels, so the
/// vertex only scales them by the sprite's opacity.
fn push_polychrome_primitive(
    vertices: &mut Vec<super::vk::GlyphVertex>,
    sprite: &PolychromeSprite,
    screen_width: f32,
    screen_height: f32,
    atlas_width: f32,
    atlas_height: f32,
) -> bool {
    let x = sprite.bounds.origin.x.as_f32();
    let y = sprite.bounds.origin.y.as_f32();
    let sprite_width = sprite.bounds.size.width.as_f32();
    let sprite_height = sprite.bounds.size.height.as_f32();
    if sprite_width <= 0.0 || sprite_height <= 0.0 {
        return false;
    }
    let tile = sprite.tile.bounds;
    let u0 = tile.origin.x.0 as f32 / atlas_width;
    let v0 = tile.origin.y.0 as f32 / atlas_height;
    let u1 = (tile.origin.x.0 + tile.size.width.0) as f32 / atlas_width;
    let v1 = (tile.origin.y.0 + tile.size.height.0) as f32 / atlas_height;
    let x0 = x / screen_width * 2.0 - 1.0;
    let y0 = 1.0 - y / screen_height * 2.0;
    let x1 = (x + sprite_width) / screen_width * 2.0 - 1.0;
    let y1 = 1.0 - (y + sprite_height) / screen_height * 2.0;
    let opacity = sprite.opacity.clamp(0.0, 1.0);
    let vertex = |px: f32, py: f32, u: f32, v: f32| super::vk::GlyphVertex {
        x: px,
        y: py,
        u,
        v,
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: opacity,
    };
    vertices.push(vertex(x0, y0, u0, v0));
    vertices.push(vertex(x1, y0, u1, v0));
    vertices.push(vertex(x1, y1, u1, v1));
    vertices.push(vertex(x0, y0, u0, v0));
    vertices.push(vertex(x1, y1, u1, v1));
    vertices.push(vertex(x0, y1, u0, v1));
    true
}

/// Builds the frame vertex arrays plus the ordered draw list.
///
/// Walking Scene::batches() is what keeps painter order: a popup background is a quad
/// while the page text behind it is glyphs.
#[allow(clippy::type_complexity)]
pub(super) fn build_draw_list(
    scene: &Scene,
    width: u32,
    height: u32,
    atlas_width: u32,
    atlas_height: u32,
    sprite_width: u32,
    sprite_height: u32,
) -> (
    Vec<super::vk::QuadVertex>,
    Vec<super::vk::PathVertex>,
    Vec<super::vk::PathCurveVertex>,
    Vec<super::vk::GlyphVertex>,
    Vec<super::vk::GlyphVertex>,
    Vec<DrawBatch>,
) {
    let screen_width = width as f32;
    let screen_height = height as f32;
    let atlas_width = atlas_width as f32;
    let atlas_height = atlas_height as f32;
    let sprite_width = sprite_width as f32;
    let sprite_height = sprite_height as f32;
    let mut quads = Vec::new();
    let mut paths = Vec::new();
    let mut path_curves: Vec<PathCurve> = Vec::new();
    let mut path_paints: Vec<PathPaint> = Vec::new();
    let mut glyphs = Vec::new();
    let mut sprites = Vec::new();
    let mut batches = Vec::new();
    let mut skipped = 0usize;
    let mut first_skipped: Option<(f32, f32, f32, f32)> = None;
    let mut unhandled = 0usize;
    let mut shadows = 0usize;
    let mut subpixel = 0usize;
    let mut polychrome = 0usize;
    let mut surfaces = 0usize;

    macro_rules! emit {
        ($list:expr, $pipeline:expr, $mask:expr, $body:expr) => {{
            // A primitive clipped away entirely still appears in the scene, and
            // emitting it with a whole-surface scissor would draw it unclipped.
            if let Some(scissor) = scissor_for($mask, width, height) {
                let first = $list.len();
                if $body {
                    batches.push(DrawBatch {
                        pipeline: $pipeline,
                        first_vertex: first as u32,
                        vertex_count: ($list.len() - first) as u32,
                        scissor,
                    });
                }
            } else {
                skipped += 1;
                if first_skipped.is_none() {
                    let bounds = $mask.bounds;
                    first_skipped = Some((
                        bounds.origin.x.as_f32(),
                        bounds.origin.y.as_f32(),
                        bounds.size.width.as_f32(),
                        bounds.size.height.as_f32(),
                    ));
                }
            }
        }};
    }

    for batch in scene.batches() {
        match batch {
            PrimitiveBatch::Quads(range) => {
                for quad in &scene.quads[range] {
                    emit!(
                        quads,
                        DrawPipeline::Quads,
                        &quad.content_mask,
                        push_quad_primitive(&mut quads, quad, screen_width, screen_height)
                    );
                }
            }
            PrimitiveBatch::Underlines(range) => {
                for underline in &scene.underlines[range] {
                    emit!(
                        quads,
                        DrawPipeline::Quads,
                        &underline.content_mask,
                        push_underline_primitive(
                            &mut quads,
                            underline,
                            screen_width,
                            screen_height
                        )
                    );
                }
            }
            PrimitiveBatch::Paths(range) => {
                for path in &scene.paths[range] {
                    // 一个 tile 就是一个四顶点的矩形。GPUI 把 tile、曲线与画笔平铺成
                    // 三张表，曲线那份单独进存储缓冲。
                    let mut tiles = Vec::new();
                    // append_to 给出的 curve_start 已经是整张曲线表的全局下标。
                    path.append_to(&mut path_paints, &mut path_curves, &mut tiles);
                    emit!(
                        paths,
                        DrawPipeline::Paths,
                        &path.content_mask(),
                        push_path_primitive(
                            &mut paths,
                            &tiles,
                            &path_paints,
                            screen_width,
                            screen_height
                        )
                    );
                }
            }
            PrimitiveBatch::MonochromeSprites { range, .. } => {
                for sprite in &scene.monochrome_sprites[range] {
                    emit!(
                        glyphs,
                        DrawPipeline::Glyphs,
                        &sprite.content_mask,
                        push_glyph_primitive(
                            &mut glyphs,
                            sprite,
                            screen_width,
                            screen_height,
                            atlas_width,
                            atlas_height
                        )
                    );
                }
            }
            // Not rendered yet; skipping them must not disturb painter order.
            PrimitiveBatch::Shadows(range) => {
                shadows += range.len();
                unhandled += range.len();
            }
            PrimitiveBatch::SubpixelSprites { range, .. } => {
                subpixel += range.len();
                unhandled += range.len();
            }
            PrimitiveBatch::PolychromeSprites { range, .. } => {
                polychrome += range.len();
                for sprite in &scene.polychrome_sprites[range] {
                    emit!(
                        sprites,
                        DrawPipeline::Sprites,
                        &sprite.content_mask,
                        push_polychrome_primitive(
                            &mut sprites,
                            sprite,
                            screen_width,
                            screen_height,
                            sprite_width,
                            sprite_height
                        )
                    );
                }
            }
            PrimitiveBatch::Surfaces(range) => {
                surfaces += range.len();
                unhandled += range.len();
            }
            // Nothing draws a native view yet; counting them keeps the anomaly
            // report honest instead of pretending the scene is fully drawn.
            PrimitiveBatch::NativeViews(range) => {
                unhandled += range.len();
            }
        }
    }

    // A scene with primitives that produced no geometry is the signature of the
    // blank frames seen on device, so always report those; sample the rest.
    // Shadows are intentionally skipped; only the batch kinds that hold content
    // we do not draw yet (or a scene that produced no geometry) are anomalies.
    let empty_draw = (!scene.quads.is_empty() && quads.is_empty())
        || subpixel > 0
        || polychrome > 0
        || surfaces > 0;
    // Anomalies are reported once and then only sampled, so a scene that keeps
    // hitting them cannot log a line on every frame.
    static DRAW_SAMPLE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static ANOMALY_REPORTED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    let sample = DRAW_SAMPLE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let first_anomaly =
        empty_draw && !ANOMALY_REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed);
    if first_anomaly || sample % 120 == 0 {
        super::vk::log(&format!(
            "[gpui_ohos] draw scene q={} p={} g={} u={} | emitted q={} p={} g={} | skipped={} unhandled={} (shadows={shadows} subpixel={subpixel} polychrome={polychrome} surfaces={surfaces}) first_skip={first_skipped:?}",
            scene.quads.len(),
            scene.paths.len(),
            scene.monochrome_sprites.len(),
            scene.underlines.len(),
            quads.len(),
            paths.len(),
            glyphs.len(),
            skipped,
            unhandled,
        ));
    }
    let path_curve_vertices: Vec<super::vk::PathCurveVertex> = path_curves
        .iter()
        .map(|curve| super::vk::PathCurveVertex {
            p0: [curve.p0.x, curve.p0.y],
            p1: [curve.p1.x, curve.p1.y],
            a: [curve.a.x, curve.a.y],
            b: [curve.b.x, curve.b.y],
            sign: curve.sign,
            pad: curve.pad,
        })
        .collect();
    (quads, paths, path_curve_vertices, glyphs, sprites, batches)
}

/// 光标两侧的文本与它的位置，同属一版。
///
/// `cursor_index` 与 `anchor_index` 都以 UTF-16 计，坐标基于 `left + right`。
pub(crate) struct TextAroundCaret {
    pub(crate) left: String,
    pub(crate) right: String,
    pub(crate) cursor_index: i32,
    pub(crate) anchor_index: i32,
    pub(crate) cursor: Bounds<Pixels>,
}

/// 输入法交下来的一个功能键。
///
/// `text` 是这个键携带的字符，与 Qt 给 QKeyEvent 的一致：回车是回车符，退格与删除是
/// 控制字符。编辑器据它区分「按了回车」与「打了一个换行字符」。
struct Key {
    name: &'static str,
    text: Option<char>,
}

impl Key {
    const BACKSPACE: Key = Key {
        name: "backspace",
        text: Some('\u{8}'),
    };
    const DELETE: Key = Key {
        name: "delete",
        text: Some('\u{7f}'),
    };
    const ENTER: Key = Key {
        name: "enter",
        text: Some('\u{d}'),
    };
}

/// 一次删除要覆盖的范围。
///
/// 有选中内容时删整个选区。没有选中时按方向数 `count` 个字符，`reversed` 说明光标在
/// 哪一头。范围为空说明没有可删的东西，那种情况交给按键路径，由视图自己决定。
fn deletion_range(
    handler: &mut PlatformInputHandler,
    count: usize,
    backwards: bool,
) -> Option<std::ops::Range<usize>> {
    let selection = handler.selected_text_range(true)?;
    if !selection.range.is_empty() {
        return Some(selection.range);
    }
    let caret = if selection.reversed {
        selection.range.start
    } else {
        selection.range.end
    };
    Some(if backwards {
        caret.saturating_sub(count)..caret
    } else {
        caret..caret + count
    })
}

/// Put text into the focused field of the window.
///
/// The marked range is used whenever it is still there: the input method may finish its
/// preview before it reports the confirmation, and by then the mark is gone, so replacing it
/// would land nowhere and the confirmed composition would be lost.
fn insert_text(handler: &mut PlatformInputHandler, text: &str) {
    let range = handler.marked_text_range().or_else(|| {
        handler
            .selected_text_range(false)
            .map(|selection| selection.range)
    });
    handler.replace_text_in_range(range, text);
    handler.unmark_text();
}
