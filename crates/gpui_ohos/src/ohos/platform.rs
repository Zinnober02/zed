use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::c_void,
    path::PathBuf,
    rc::{Rc, Weak},
    sync::Arc,
};

use anyhow::Result;
use futures::channel::oneshot;
use settings::Settings as _;
use theme_settings::ThemeSettings;

use crate::{
    Action, AnyWindowHandle, ApplicationHandle, BackgroundExecutor, ClipboardItem, CursorStyle,
    ForegroundExecutor, Keymap, Menu, MenuItem, Modifiers, OwnedMenu, PathPromptOptions, Platform,
    PlatformDisplay, PlatformInput, PlatformKeyboardLayout, PlatformKeyboardMapper,
    PlatformTextSystem, PlatformWindow, PriorityQueueReceiver, Result as GpuiResult,
    RunnableVariant, Task, ThermalState, WindowAppearance, WindowKind, WindowParams,
};

use super::dispatcher::OhosDispatcher;
use super::display::OhosDisplay;
use super::fields;
use super::host;
use super::json_object;
use super::keyboard::{OhosKeyboardLayout, OhosKeyboardMapper};
use super::text_system::OhosTextSystem;
use super::window::{OhosWindow, WindowShared, benchmark_enabled};

/// State of the XComponent surface backing the GPUI window.
pub(crate) struct SurfaceState {
    /// OHNativeWindow pointer handed to us by OnSurfaceCreated.
    pub window: *mut c_void,
    pub width: u32,
    pub height: u32,
    pub valid: bool,
}

impl Default for SurfaceState {
    fn default() -> Self {
        Self {
            window: std::ptr::null_mut(),
            width: 0,
            height: 0,
            valid: false,
        }
    }
}

/// Drop a closed window from the list the application saves as its session: a handle
/// that is never removed means the session only ever grows, and every window the user
/// closed comes back.
fn forget_window(handles: &RefCell<Vec<(AnyWindowHandle, Weak<WindowShared>)>>, id: &str) {
    handles
        .borrow_mut()
        .retain(|(_, shared)| shared.upgrade().map_or(false, |shared| shared.id() != id));
    super::vk::log(&format!(
        "[gpui_ohos] window stack now {} after closing {id}",
        handles.borrow().len()
    ));
}

/// Everything the platform knows about its windows, in one table, so the surface each
/// window owns, the windows themselves and the focused one cannot disagree.
pub(crate) struct WindowRegistry {
    /// The surface ArkUI currently focuses. Only a different one needs a focus
    /// request; the host reports every change, so this cannot go stale.
    focused_surface: RefCell<Option<String>>,
    /// GPUI window handles paired with their platform window, in open order.
    handles: RefCell<Vec<(AnyWindowHandle, Weak<WindowShared>)>>,
    /// The windows themselves, in open order.
    windows: Rc<RefCell<Vec<Rc<WindowShared>>>>,
    /// Every XComponent surface, keyed by its XComponent id; index 0 is the
    /// primary surface that launched the application.
    surfaces: Rc<RefCell<Vec<(String, Rc<RefCell<SurfaceState>>)>>>,
}

/// 宿主在一次选择里最多给出的记录条数，与它的 `maxSelectNumber` 一致。
const PICK_MAX_RECORDS: usize = 500;

/// 标题栏行高是字号的这个倍数，下界是 34 逻辑像素。
///
/// 这两个数与 `crates/ui/src/utils/constants.rs` 的 `platform_title_bar_height` 同源：
/// 那一份给窗口内部排版用，这一份给系统三键的装饰带用，改一处必须同时改另一处。
const TITLE_BAR_HEIGHT_FACTOR: f32 = 1.75;
const TITLE_BAR_HEIGHT_MIN: f32 = 34.0;

/// 一次选择问出去之后等多久就不再认它。
///
/// 选择器由用户操作，开着不关是正常的，这个期限只是上限：宿主对某次请求从不回事件
/// 时，等它的调用方靠这条期限被放开。
const PICK_ANSWER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// 选择器答复里的一条记录。
///
/// 元素是 {"kind": "file", "fd": 数字, "name": 字符串, "path": 字符串} 或
/// {"kind": "dir", "path": 字符串, "uri": 字符串}：按种类只出现相关字段。
pub(crate) enum PickedItem {
    File { fd: Option<i32>, path: String },
    Dir { path: String },
}

/// 一个还没回来的选择器应答：发送端、这次请求向宿主声明的记录上限，以及放弃期限。
///
/// 宿主回显的 token 里只有编号、没有条数，所以上限跟发送端存在一起。
struct PickWaiter {
    sender: oneshot::Sender<Vec<PickedItem>>,
    max_records: usize,
    deadline: std::time::Instant,
}

pub(crate) struct OhosPlatform {
    dispatcher: Arc<OhosDispatcher>,
    background_executor: BackgroundExecutor,
    foreground_executor: ForegroundExecutor,
    text_system: Arc<dyn PlatformTextSystem>,
    main_receiver: PriorityQueueReceiver<RunnableVariant>,
    windows_opened: Cell<usize>,
    theme_appearance: Cell<&'static str>,
    registry: WindowRegistry,
    pending_launch: RefCell<Option<Box<dyn 'static + FnOnce()>>>,
    /// 应用在平台线程上的存活凭据，`run_embedded` 返回后靠它不被释放。
    application: RefCell<Option<ApplicationHandle>>,
    menus: RefCell<Vec<OwnedMenu>>,
    app_menu_action: RefCell<Option<Box<dyn FnMut(&dyn Action)>>>,
    app_menu_will_open: RefCell<Option<Box<dyn FnMut()>>>,
    app_menu_validate: RefCell<Option<Box<dyn FnMut(&dyn Action) -> bool>>>,
    open_urls: RefCell<Option<Box<dyn FnMut(Vec<String>)>>>,
    on_quit: RefCell<Option<Box<dyn FnMut() -> bool>>>,
    /// 应用的关闭处理是否已经跑过。窗口是一个个消失的，而它只能跑一次。
    quit_delivered: Cell<bool>,
    on_reopen: RefCell<Option<Box<dyn FnMut()>>>,
    on_system_wake: RefCell<Option<Box<dyn FnMut()>>>,
    appearance: Cell<WindowAppearance>,
    /// Picker answers still on their way, by the number their token carries.
    pending_picks: RefCell<HashMap<u64, PickWaiter>>,
    next_pick_id: Cell<u64>,
    /// Folder URI the host restored from its persisted authorization.
    restore_folder: RefCell<Option<String>>,
    /// Whether the folder was already pulled from the host.
    restore_pulled: Cell<bool>,
    restore_delivered: Cell<bool>,
    /// Focus change reported by the host, applied from the frame loop.
    pending_focus: RefCell<Option<(String, bool)>>,
    /// Hover changes reported by the host, applied from the frame loop for the same
    /// reason as the focus change.
    pending_hover: RefCell<Vec<(String, bool)>>,
    /// 每个 surface 最近一次报的尺寸，一拍应用一次。
    ///
    /// 重建交换链会阻塞到这个线程等 GPU 空闲，所以这件事等到帧循环里做。尺寸按 surface
    /// 分开存：宿主只在变化时上报，共用一个槽位会让同一帧内改过尺寸的窗口只剩后一个。
    pending_surface_size: RefCell<HashMap<String, (u32, u32)>>,
    /// 窗口矩形（设备像素），按 surface 存：(x, y, width, height)。
    ///
    /// 输入法候选窗按正在输入的那个窗口的原点摆放，共用一份会落到最后上报的那个窗口上。
    window_rect: RefCell<HashMap<String, (f32, f32, f32, f32)>>,
    /// What the host reported before any window reported a rectangle of its own.
    primary_window_rect: Cell<(f32, f32, f32, f32)>,
    /// A heat level change reported by the host, applied from the frame loop.
    pending_thermal: Cell<bool>,
    /// 宿主最近报的热档位，以及变化时的订阅者。
    ///
    /// `thermal_state` 直接返回它，不再问宿主：从别的线程同步询问会等一帧，而那一帧可能
    /// 正在等这个调用方。
    thermal: Cell<ThermalState>,
    on_thermal_change: RefCell<Option<Box<dyn FnMut()>>>,
}

impl OhosPlatform {
    pub(crate) fn new() -> Result<Self> {
        let (main_sender, main_receiver) = PriorityQueueReceiver::new();
        let dispatcher = Arc::new(OhosDispatcher::new(main_sender));
        let background_executor = BackgroundExecutor::new(dispatcher.clone());
        let foreground_executor = ForegroundExecutor::new(dispatcher.clone());
        // The page pushes both of these as soon as its host ops are in place, so the
        // defaults below only stand for the instant before that push arrives.
        let appearance = WindowAppearance::Light;
        let window_rect = (0.0, 0.0, 0.0, 0.0);
        Ok(Self {
            dispatcher,
            background_executor,
            foreground_executor,
            text_system: Arc::new(OhosTextSystem::new()),
            main_receiver,
            windows_opened: Cell::new(0),
            theme_appearance: Cell::new("system"),
            pending_launch: RefCell::new(None),
            application: RefCell::new(None),
            menus: RefCell::new(Vec::new()),
            app_menu_action: RefCell::new(None),
            app_menu_will_open: RefCell::new(None),
            app_menu_validate: RefCell::new(None),
            open_urls: RefCell::new(None),
            on_quit: RefCell::new(None),
            quit_delivered: Cell::new(false),
            on_reopen: RefCell::new(None),
            on_system_wake: RefCell::new(None),
            pending_thermal: Cell::new(false),
            thermal: Cell::new(ThermalState::Nominal),
            on_thermal_change: RefCell::new(None),
            appearance: Cell::new(appearance),
            registry: WindowRegistry {
                focused_surface: RefCell::new(None),
                handles: RefCell::new(Vec::new()),
                windows: Rc::new(RefCell::new(Vec::new())),
                surfaces: Rc::new(RefCell::new(Vec::new())),
            },
            pending_picks: RefCell::new(HashMap::new()),
            next_pick_id: Cell::new(1),
            restore_folder: RefCell::new(None),
            restore_pulled: Cell::new(false),
            restore_delivered: Cell::new(false),
            pending_focus: RefCell::new(None),
            pending_hover: RefCell::new(Vec::new()),
            pending_surface_size: RefCell::new(HashMap::new()),
            window_rect: RefCell::new(HashMap::new()),
            primary_window_rect: Cell::new(window_rect),
        })
    }

    /// Record a focus change reported by the host.
    ///
    /// Kept on the platform rather than in a thread local, which would be a second
    /// truth waiting to disagree with this one.
    pub(crate) fn note_focus(&self, id: &str, focused: bool) {
        let mut current = self.registry.focused_surface.borrow_mut();
        if focused {
            *current = Some(id.to_string());
        } else if current.as_deref() == Some(id) {
            *current = None;
        }
    }

    /// The surface ArkUI currently focuses, if any. The input method binds to the focused
    /// window only, so this decides when a pending request may be replayed.
    pub(crate) fn focused_surface(&self) -> Option<String> {
        self.registry.focused_surface.borrow().clone()
    }

    /// 由应用发起的激活走这里。宿主报上来的焦点事件走 `note_focus`，再由帧处理应用；两条
    /// 入口用同一条规则，活动窗口的取值才不会随入口不同而不同。
    pub(crate) fn note_activation(&self, id: &str) {
        self.apply_focus(id, true);
    }

    /// 两条入口共用这一条规则。
    fn apply_focus(&self, id: &str, active: bool) {
        if active && !id.is_empty() {
            for window in self.windows() {
                window.set_active(window.id() == id);
            }
            return;
        }
        for window in self.route_targets(id) {
            window.set_active(active);
        }
    }

    /// 宿主推上来的事件。
    ///
    /// 带记录的事件（焦点、悬停、窗口状态、窗口矩形、pick 应答、恢复目录）载荷是一份
    /// JSON 文档，字段在这里逐个取，取不到就留一行日志；外观、生命周期、基准这三类只
    /// 带一个固定的词，保持裸字符串。
    pub(crate) fn handle_host_event(&self, kind: i32, arg: &str) {
        super::vk::log(&format!("[gpui_ohos] host event {kind}: {arg}"));
        match kind {
            host::event::APPEARANCE => {
                let appearance = if arg == "0" {
                    WindowAppearance::Dark
                } else {
                    WindowAppearance::Light
                };
                if self.appearance.get() != appearance {
                    self.appearance.set(appearance);
                    for window in self.windows() {
                        window.set_appearance(appearance);
                    }
                }
            }
            host::event::FOCUS => {
                // ArkUI delivers this while the application may be mid-update, and
                // activating the window there re-enters that update ("RefCell already
                // borrowed"), so it is queued for the frame loop.
                let Some((id, value)) = window_event(arg, "focus") else {
                    return;
                };
                let Some(focused) = value[fields::FOCUSED].as_bool() else {
                    super::vk::log(&format!(
                        "[gpui_ohos] focus event has no focused flag: {arg}"
                    ));
                    return;
                };
                self.note_focus(&id, focused);
                *self.pending_focus.borrow_mut() = Some((id, focused));
            }
            host::event::HOVER => {
                let Some((id, value)) = window_event(arg, "hover") else {
                    return;
                };
                let Some(hovered) = value[fields::HOVERED].as_bool() else {
                    super::vk::log(&format!(
                        "[gpui_ohos] hover event has no hovered flag: {arg}"
                    ));
                    return;
                };
                self.pending_hover.borrow_mut().push((id, hovered));
            }
            host::event::WINDOW_STATUS => {
                // 1 full screen, 2 maximize, 3 minimize, 4 floating, 5 split. On 2in1 the
                // system reports MAXIMIZE for a screen-filling window.
                let Some((id, value)) = window_event(arg, "window status") else {
                    return;
                };
                let Some(status) = value[fields::STATUS].as_u64() else {
                    super::vk::log(&format!(
                        "[gpui_ohos] window status event has no status: {arg}"
                    ));
                    return;
                };
                let fullscreen = status == 1 || status == 2;
                for window in self.route_targets(&id) {
                    window.set_fullscreen(fullscreen);
                }
            }
            host::event::WINDOW_RECT => {
                let Some((id, value)) = window_event(arg, "window rectangle") else {
                    return;
                };
                if let Some(rect) = parse_rect(&value) {
                    self.window_rect.borrow_mut().insert(id.clone(), rect);
                    // 同一处尺寸变化也从窗口矩形过来，不能只把它记给候选窗定位用，否则
                    // 最大化的窗口仍按旧尺寸绘制，而合成器把画面拉伸上去。
                    let (width, height) = (rect.2, rect.3);
                    if width > 0.0 && height > 0.0 {
                        let current = self
                            .registry
                            .surfaces
                            .borrow()
                            .iter()
                            .find(|(existing, _)| existing == &id)
                            .map(|(_, surface)| {
                                let state = surface.borrow();
                                (state.width, state.height)
                            });
                        let wanted = (width as u32, height as u32);
                        if current != Some(wanted) {
                            self.surface_resized(&id, wanted.0, wanted.1);
                        }
                    }
                }
            }
            host::event::THERMAL => {
                let level: u32 = match arg.trim().parse() {
                    Ok(level) => level,
                    Err(error) => {
                        super::vk::log(&format!(
                            "[gpui_ohos] thermal level is not a number: {error}"
                        ));
                        return;
                    }
                };
                // 系统的六档压到四档：凉与常温算没有约束，过热的档位一律按最严重处理，
                // 因为再往下只剩停止服务。
                let state = match level {
                    0 | 1 => ThermalState::Nominal,
                    2 => ThermalState::Fair,
                    3 => ThermalState::Serious,
                    _ => ThermalState::Critical,
                };
                if self.thermal.get() == state {
                    return;
                }
                self.thermal.set(state);
                // 回调包着应用的状态，而这段代码可能正跑在一次更新里，所以放到帧循环。
                self.pending_thermal.set(true);
            }
            host::event::BENCHMARK => {
                let frames: u32 = arg.parse().unwrap_or(720);
                super::window::BENCHMARK_FRAMES.store(frames, std::sync::atomic::Ordering::Relaxed);
                super::vk::log(&format!("[gpui_ohos] benchmark enabled frames={frames}"));
                self.request_frames();
            }
            host::event::LIFECYCLE => match arg {
                "background" | "destroy" => {
                    // Every window of this build is an instance of the same ability, so
                    // the instance that started first reports these for its own window
                    // alone: it goes to the background when the user closes that window,
                    // and is destroyed right after, while the rest of the application is
                    // still up. Ending the run there cleared every window of the
                    // application, which is what took them all down together.
                    self.end_run_if_no_windows_left(arg);
                }
                "newwant" => {
                    // The RefMut temporary lives until the end of the if-let body, so
                    // storing the callback back inside it would panic.
                    let mut callback = self.on_reopen.borrow_mut().take();
                    if let Some(callback) = callback.as_mut() {
                        callback();
                    }
                    *self.on_reopen.borrow_mut() = callback;
                }
                "foreground" => {
                    let mut callback = self.on_system_wake.borrow_mut().take();
                    if let Some(callback) = callback.as_mut() {
                        callback();
                    }
                    *self.on_system_wake.borrow_mut() = callback;
                }
                _ => {}
            },
            host::event::RESTORE_FOLDER => {
                let value: serde_json::Value = match serde_json::from_str(arg) {
                    Ok(value) => value,
                    Err(error) => {
                        super::vk::log(&format!(
                            "[gpui_ohos] restored folder event is not JSON: {error} in {arg}"
                        ));
                        return;
                    }
                };
                let Some(uri) = value[fields::URI].as_str() else {
                    super::vk::log(&format!(
                        "[gpui_ohos] restored folder event has no uri: {arg}"
                    ));
                    return;
                };
                if !uri.is_empty() {
                    *self.restore_folder.borrow_mut() = Some(uri.to_string());
                    self.deliver_restore_folder();
                }
            }
            host::event::OPEN_PATH => {
                if arg.is_empty() {
                    super::vk::log("[gpui_ohos] open path event carries no path");
                    return;
                }
                // 交给与「打开网址」同一条通道：那边的 OpenRequest 会按 file:// 前缀把它
                // 认成路径，与启动参数走的是同一个打开动作。
                let mut callback = self.open_urls.borrow_mut();
                if let Some(callback) = callback.as_mut() {
                    callback(vec![format!("file://{arg}")]);
                } else {
                    super::vk::log(&format!("[gpui_ohos] no open-urls callback; {arg} dropped"));
                }
            }
            host::event::PICK_RESULT => {
                let Some((token, items)) = parse_picks(arg) else {
                    return;
                };
                let id = match pick_token_id(&token) {
                    Ok(id) => id,
                    // 按编号 0 去取等待者会领走别人的那一条应答，所以坏 token 到此为止。
                    Err(error) => {
                        super::vk::log(&format!("[gpui_ohos] picker answer rejected: {error}"));
                        return;
                    }
                };
                match self.pending_picks.borrow_mut().remove(&id) {
                    Some(waiter) => {
                        // 多出上限的条数只可能来自被改过的应答，多出来的那条指向用户没有
                        // 点过的文件。
                        if items.len() > waiter.max_records {
                            super::vk::log(&format!(
                                "[gpui_ohos] picker answer for {token} rejected: {} record(s), \
                                 the request asked for at most {}",
                                items.len(),
                                waiter.max_records
                            ));
                            return;
                        }
                        super::vk::log(&format!(
                            "[gpui_ohos] picker answer for {token}: {} item(s)",
                            items.len()
                        ));
                        if waiter.sender.send(items).is_err() {
                            super::vk::log(&format!(
                                "[gpui_ohos] picker answer for {token}: nobody is waiting"
                            ));
                        }
                    }
                    None => super::vk::log(&format!(
                        "[gpui_ohos] picker answer for {token} dropped: no waiter"
                    )),
                }
            }
            _ => {}
        }
    }

    pub(crate) fn take_restore_folder(&self) -> Option<String> {
        self.restore_folder.borrow_mut().take()
    }

    /// 向宿主索取它恢复的目录，不等答案。
    ///
    /// 答案在宿主的线程上产生，交付却要平台线程，所以询问放在后台任务里等：在这里等会让
    /// 帧循环停住，停多久取决于宿主那个线程。
    fn ask_restore_folder(&self) {
        let executor = self.background_executor.clone();
        executor
            .spawn(async move {
                let answer = match host::restore_folder().await {
                    Ok(answer) => answer,
                    Err(error) => {
                        // 一次没有答案的询问会让恢复目录这件事悄悄消失，所以失败要留下记录。
                        super::vk::log(&format!(
                            "[gpui_ohos] asking the host for the restored folder failed: {error}"
                        ));
                        None
                    }
                };
                super::post(move |platform| platform.note_restore_folder(answer));
            })
            .detach();
    }

    /// Take the folder the host answered the pull with.
    pub(crate) fn note_restore_folder(&self, answer: Option<String>) {
        match answer {
            Some(uri) => *self.restore_folder.borrow_mut() = Some(uri),
            None => {
                // 宿主那边没有可恢复的目录，或者这次询问没有得到回答；两种都不再问第二次。
                super::vk::log("[gpui_ohos] the host named no folder to restore");
                return;
            }
        }
        self.deliver_restore_folder();
    }

    /// 把上一次会话的目录交给打开监听器。
    ///
    /// 宿主答的是该目录的沙箱路径，`OpenRequest::parse` 会去掉 `file://` 前缀，所以 URL
    /// 里原样放这条路径。
    fn deliver_restore_folder(&self) {
        let uri = match self.take_restore_folder() {
            Some(uri) => {
                // A pushed folder is the one delivery; the later pull would hand the same
                // folder over twice.
                self.restore_pulled.set(true);
                uri
            }
            None if !self.restore_pulled.replace(true) => {
                // The host may have pushed the folder before the backend could receive
                // events, so ask for it once and answer later.
                self.ask_restore_folder();
                return;
            }
            None => return,
        };
        let mut callback = self.open_urls.borrow_mut();
        match callback.as_mut() {
            Some(callback) => callback(vec![format!("file://{uri}")]),
            None => *self.restore_folder.borrow_mut() = Some(uri),
        }
    }

    /// 选择文件或目录，返回宿主答的那些记录。
    ///
    /// 请求的载荷是 JSON：{"token": "p12", "files": bool, "directories": bool,
    /// "multiple": bool}。宿主把 token 原样放回它自己的答复里。
    /// The window a picker should be shown in: the one the user is looking at.
    ///
    /// The picker renders inside the window it is given, so naming the wrong one
    /// puts it behind that window: with several open, the folder dialog opened in
    /// the first one was covered by the second and could not be dismissed.
    fn picker_window(&self) -> String {
        self.focused_surface().unwrap_or_default()
    }

    pub(crate) fn pick_raw(
        &self,
        files: bool,
        directories: bool,
        multiple: bool,
    ) -> oneshot::Receiver<Vec<PickedItem>> {
        let (sender, receiver) = oneshot::channel();
        let id = self.next_pick_id.get();
        self.next_pick_id.set(id + 1);
        // A caller that gave up on a picker would leave its slot behind for ever. Only
        // entries whose receiver is already gone are removed, so a picker still on
        // screen is untouched.
        self.pending_picks
            .borrow_mut()
            .retain(|_, waiter| !waiter.sender.is_canceled());
        self.pending_picks.borrow_mut().insert(
            id,
            PickWaiter {
                sender,
                // 宿主按 multiple 决定选择器给几个位置，超过它的条数这次请求拿不到。
                max_records: if multiple { PICK_MAX_RECORDS } else { 1 },
                deadline: std::time::Instant::now() + PICK_ANSWER_TIMEOUT,
            },
        );
        let payload = json_object(vec![
            (fields::TOKEN, serde_json::Value::String(format!("p{id}"))),
            (fields::FILES, serde_json::Value::Bool(files)),
            (fields::DIRECTORIES, serde_json::Value::Bool(directories)),
            (fields::MULTIPLE, serde_json::Value::Bool(multiple)),
        ]);
        host::window_op_for(&self.picker_window(), host::op::PICK_PATHS, &payload);
        receiver
    }

    /// Register the primary surface (the one that launched the application).
    pub(crate) fn set_surface(&self, id: &str, window: *mut c_void, width: u32, height: u32) {
        let mut surfaces = self.registry.surfaces.borrow_mut();
        // Reuse the existing entry so any window already holding this Rc sees the
        // update; otherwise insert the primary at the front.
        if let Some((_, surface)) = surfaces.iter().find(|(existing, _)| existing == id) {
            let mut state = surface.borrow_mut();
            if state.valid && !state.window.is_null() && state.window != window {
                // Two native windows for one id. Overwriting would leave the first
                // window drawing into the second one's surface.
                super::vk::log(&format!(
                    "[gpui_ohos] surface {id} already has a window; not replacing it"
                ));
                return;
            }
            state.window = window;
            state.width = width;
            state.height = height;
            state.valid = true;
            return;
        }
        surfaces.insert(
            0,
            (
                id.to_string(),
                Rc::new(RefCell::new(SurfaceState {
                    window,
                    width,
                    height,
                    valid: true,
                })),
            ),
        );
    }

    /// Register an additional XComponent surface created for another window. The
    /// window was opened with a placeholder for this id, so the entry is updated in
    /// place.
    pub(crate) fn add_surface(&self, id: &str, window: *mut c_void, width: u32, height: u32) {
        let surface = {
            let mut surfaces = self.registry.surfaces.borrow_mut();
            if let Some((_, surface)) = surfaces.iter().find(|(existing, _)| existing == id) {
                surface.clone()
            } else {
                let surface = Rc::new(RefCell::new(SurfaceState::default()));
                surfaces.push((id.to_string(), surface.clone()));
                surface
            }
        };
        {
            let mut state = surface.borrow_mut();
            if state.valid && !state.window.is_null() && state.window != window {
                // Two native windows for one id; the second would take the entry
                // over and the first window would draw into it.
                super::vk::log(&format!(
                    "[gpui_ohos] surface {id} already has a window; not replacing it"
                ));
                return;
            }
            state.window = window;
            state.width = width;
            state.height = height;
            state.valid = true;
        }
        // The page registered its host callbacks just before handing the surface over,
        // so this is where the theme report reaches its own window.
        host::window_op_for(id, host::op::SET_APPEARANCE, self.theme_appearance.get());
        for window in self.registry.windows.borrow().iter() {
            if window.shares_surface(&surface) {
                window.on_surface_resized(width, height);
            }
        }
    }

    /// The surface a new window should use: an existing one, or a fresh
    /// placeholder plus a host request to create the XComponent.
    fn surface_for_window(&self, params: &WindowParams) -> (String, Rc<RefCell<SurfaceState>>) {
        let index = self.windows_opened.get();
        self.windows_opened.set(index + 1);
        super::vk::log(&format!(
            "[gpui_ohos] window request index={index} surfaces={} reopened={}",
            self.registry.surfaces.borrow().len(),
            index < self.registry.surfaces.borrow().len()
        ));
        let mut surfaces = self.registry.surfaces.borrow_mut();
        let (width, height) = surfaces
            .first()
            .map(|(_, surface)| {
                let state = surface.borrow();
                (state.width, state.height)
            })
            .unwrap_or(super::display::DEFAULT_PANEL);
        while surfaces.len() <= index {
            // 名字只发一次、从不重用：回来的名字会撞上表里仍然留着的那个窗口。
            let id = format!(
                "gpui_surface_{}",
                NEXT_SURFACE.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            );
            surfaces.push((
                id.clone(),
                Rc::new(RefCell::new(SurfaceState {
                    window: std::ptr::null_mut(),
                    width,
                    height,
                    valid: false,
                })),
            ));
            drop(surfaces);
            let payload = create_window_payload(&id, params, width, height);
            host::window_op(host::op::CREATE_WINDOW, &payload);
            // The theme report arrived before this window existed.
            host::window_op_for(&id, host::op::SET_APPEARANCE, self.theme_appearance.get());
            surfaces = self.registry.surfaces.borrow_mut();
        }
        let id = surfaces[index].0.clone();
        (id, surfaces[index].1.clone())
    }

    pub(crate) fn surface_resized(&self, id: &str, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        // Recorded, not applied: this is called from the ArkUI resize callback,
        // and the work below blocks on the GPU and rebuilds the swapchain.
        self.pending_surface_size
            .borrow_mut()
            .insert(id.to_string(), (width, height));
    }

    /// Apply the sizes the surfaces last reported. Leaving one behind would keep that
    /// window at its old size until it was resized again.
    fn apply_pending_surface_size(&self) {
        let pending: Vec<(String, u32, u32)> = self
            .pending_surface_size
            .borrow_mut()
            .drain()
            .map(|(id, (width, height))| (id, width, height))
            .collect();
        for (id, width, height) in pending {
            self.apply_surface_resized(&id, width, height);
        }
    }

    fn apply_surface_resized(&self, id: &str, width: u32, height: u32) {
        let surface = {
            let surfaces = self.registry.surfaces.borrow();
            surfaces
                .iter()
                .find(|(existing, _)| existing == id)
                .map(|(_, surface)| surface.clone())
        };
        let Some(surface) = surface else {
            return;
        };
        {
            let mut state = surface.borrow_mut();
            state.width = width;
            state.height = height;
            state.valid = true;
        }
        for window in self.registry.windows.borrow().iter() {
            if window.shares_surface(&surface) {
                window.on_surface_resized(width, height);
            }
        }
        self.request_frames();
    }

    pub(crate) fn surface_destroyed(&self, id: &str) {
        let surface = {
            let surfaces = self.registry.surfaces.borrow();
            surfaces
                .iter()
                .find(|(existing, _)| existing == id)
                .map(|(_, surface)| surface.clone())
        };
        let Some(surface) = surface else {
            // A second report about one window. The physical destruction is what
            // this stands for, and saying so twice must change nothing.
            super::vk::log(&format!("[gpui_ohos] surface destroyed again: {id}"));
            return;
        };
        {
            let mut state = surface.borrow_mut();
            state.valid = false;
            state.window = std::ptr::null_mut();
        }
        // The window is physically gone, and this is the only report the application
        // gets of it: its own close handling takes the workspace out of the session.
        let targets = self.route_targets(id);
        super::vk::log(&format!(
            "[gpui_ohos] surface gone {id}: {} window(s) matched",
            targets.len()
        ));
        for window in targets {
            window.notify_closed();
            window.mark_closed();
        }
        // 最后一个窗口的 surface 走了，这一轮就没有窗口了：它的 ability 实例也随之消失，
        // 不会再报 destroy，应用的关闭处理只能从这里起头。
        self.end_run_if_no_windows_left(id);
        forget_window(&self.registry.handles, id);
        self.registry
            .windows
            .borrow_mut()
            .retain(|window| !window.is_closed());
        // A window that closes never reports a blur, so the surface the host believes is
        // focused would keep naming it and the next focus request would look redundant.
        {
            let mut focused = self.registry.focused_surface.borrow_mut();
            if focused.as_deref() == Some(id) {
                *focused = None;
            }
        }
    }

    pub(crate) fn launch(&self) {
        let callback = self.pending_launch.borrow_mut().take();
        if let Some(callback) = callback {
            callback();
        }
    }

    pub(crate) fn retain_application(&self, handle: ApplicationHandle) {
        *self.application.borrow_mut() = Some(handle);
    }

    pub(crate) fn report_title_bar_height(&self) {
        let Some(logical) = self.title_bar_height() else {
            return;
        };
        for window in self.registry.windows.borrow().iter() {
            if !window.is_closed() {
                window.report_title_bar_height(logical);
            }
        }
    }

    /// 标题栏行高，逻辑像素。字号是用户可改的设置，所以在应用状态里读。
    pub(crate) fn title_bar_height(&self) -> Option<f32> {
        let application = self.application.borrow();
        let handle = application.as_ref()?;
        Some(handle.update(|cx| {
            let font_size = ThemeSettings::get_global(cx).ui_font_size(cx);
            (TITLE_BAR_HEIGHT_FACTOR * font_size.as_f32()).max(TITLE_BAR_HEIGHT_MIN)
        }))
    }

    /// 放弃没人应答的选择，把等它的调用方放开。
    ///
    /// 丢掉发送端就是唤醒的方式：调用方收到的是取消，与用户关掉选择器同一结果。
    fn expire_pending_picks(&self) {
        if self.pending_picks.borrow().is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        let expired: Vec<u64> = self
            .pending_picks
            .borrow()
            .iter()
            .filter(|(_, waiter)| waiter.deadline <= now)
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            if self.pending_picks.borrow_mut().remove(&id).is_some() {
                super::log_line(&format!(
                    "[gpui_ohos] picker {id} was never answered; releasing whoever waited for it"
                ));
            }
        }
    }

    /// One host frame: apply pending sizes, drain input and foreground tasks, fire
    /// due timers, then draw.
    pub(crate) fn tick(&self) {
        // A resize waited for this moment: it blocks on the GPU.
        self.apply_pending_surface_size();
        // Asking for the previous folder while the app is still creating its startup
        // window opens the workspace in a second window and leaves an empty one on top,
        // so wait until a window has actually drawn.
        if !self.restore_delivered.get()
            && self
                .registry
                .windows
                .borrow()
                .iter()
                .any(|window| window.has_rendered())
        {
            self.restore_delivered.set(true);
            self.deliver_restore_folder();
        }
        self.expire_pending_picks();
        // Input runs before the frame work: it arrives from other threads and the user
        // is waiting on it, while everything below is this thread's own schedule.
        super::run_queued_input(self);
        let mut receiver = self.main_receiver.clone();
        while let Ok(Some(runnable)) = receiver.try_pop() {
            runnable.run();
        }
        // The application installs its own panic handler while starting; take the
        // hook back so panics keep reaching hilog and the panic file.
        static HOOK_TICKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if HOOK_TICKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 30 {
            super::install_panic_hook();
        }
        // Focus changes reach gpui through a callback that updates the window, which
        // must not happen while gpui still holds the app borrow: doing it between the
        // frame requests produced "RefCell already borrowed" on every window activation.
        let frame_started = std::time::Instant::now();
        self.dispatcher.run_due_timers();
        // 一帧里真正提交绘制的那一段单独计时：它和整帧的差就是定时器、焦点、悬停这些
        // 应用逻辑。
        let draw_started = std::time::Instant::now();
        // 绘制起点落在请求之前：gpui 的布局与绘制就发生在这个调用里，到它把场景交给
        // 渲染器为止，那一段才是应用自己算的那部分。
        super::frame_probe::begin_paint();
        self.request_frames();
        super::frame_probe::note_part(super::frame_probe::Part::Draw, draw_started.elapsed());
        self.apply_pending_thermal();
        self.apply_pending_focus();
        self.apply_pending_hover();
        // The benchmark measures how fast frames can be produced, so keep drawing until
        // its budget runs out. The cap keeps a frame that never consumes budget from
        // hanging here.
        let mut burst = 0;
        while benchmark_enabled() && burst < Self::BENCHMARK_BURST {
            self.request_frames();
            burst += 1;
        }
        // How long a frame costs on this thread is the number the frame rate work is
        // judged by, so sample it.
        static TICK_SAMPLE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let sample = TICK_SAMPLE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if sample % 120 == 0 {
            super::vk::log(&format!(
                "[gpui_ohos] tick work {}us burst={burst}",
                frame_started.elapsed().as_micros()
            ));
        }
    }

    /// How many frames one tick may produce while the benchmark runs.
    const BENCHMARK_BURST: usize = 32;

    /// 把宿主报的热状态交给订阅者。
    ///
    /// 回调包着应用的状态，被调用方可能在回调里更新窗口，所以它不在收到事件的那次
    /// 更新里跑。
    fn apply_pending_thermal(&self) {
        if !self.pending_thermal.replace(false) {
            return;
        }
        let mut callback = self.on_thermal_change.borrow_mut().take();
        if let Some(callback) = callback.as_mut() {
            callback();
        }
        *self.on_thermal_change.borrow_mut() = callback;
    }

    /// Apply a focus change queued by `handle_host_event`. Only one window is active at
    /// a time; leaving the others active keeps the input method attached to a window the
    /// user already left.
    fn apply_pending_focus(&self) {
        let Some((id, active)) = self.pending_focus.borrow_mut().take() else {
            return;
        };
        // A focus change starts a new input generation: anything still queued from the
        // window that lost focus is dropped.
        let generation = super::input_queue::next_generation();
        super::log_line(&format!(
            "[gpui_ohos] input generation {generation} for {id}"
        ));
        self.apply_focus(&id, active);
    }

    /// Apply the hover changes queued by `handle_host_event`, in the order they arrived:
    /// several windows can report within one frame.
    fn apply_pending_hover(&self) {
        for (id, hovered) in self.pending_hover.borrow_mut().drain(..) {
            for window in self.route_targets(&id) {
                window.set_hovered(hovered);
            }
        }
    }

    pub(crate) fn request_frames(&self) {
        for window in self.registry.windows.borrow().iter() {
            if !window.is_closed() {
                window.request_frame();
            }
        }
    }

    pub(crate) fn window_count(&self) -> usize {
        self.registry
            .windows
            .borrow()
            .iter()
            .filter(|window| !window.is_closed())
            .count()
    }

    /// 每个窗口都是同一个 ability 的一个实例，而最先启动的那个实例在它自己的窗口关掉时
    /// 就报 destroy，此时应用里还有别的窗口在跑；它的关闭处理会把所有窗口一起清掉。所以
    /// 只有窗口真的一个不剩时才交给应用的关闭处理，最后归零由 surface_destroyed 报，那个
    /// 实例已经不在了，不会再报第二次。
    fn end_run_if_no_windows_left(&self, source: &str) {
        if self.quit_delivered.get() {
            return;
        }
        let remaining = self.window_count();
        if remaining > 0 {
            super::vk::log(&format!(
                "[gpui_ohos] {source}: {remaining} window(s) still open, the run continues"
            ));
            return;
        }
        self.quit_delivered.set(true);
        super::vk::log(&format!(
            "[gpui_ohos] {source}: no windows left, ending the run"
        ));
        let mut callback = self.on_quit.borrow_mut().take();
        if let Some(callback) = callback.as_mut() {
            let _ = callback();
        }
        *self.on_quit.borrow_mut() = callback;
    }

    /// 问这个 id 下的窗口能不能关。
    ///
    /// 没有意见的窗口一律放行，所以未知的、已经关掉的 id 不会一直把窗口留住。
    pub(crate) fn should_close_window(&self, id: &str) -> bool {
        // Not route_targets: that one skips windows already marked closed, and a window
        // whose surface has gone is exactly the one the application still needs to be
        // asked about, since its answer saves the workspace out of the session.
        let targets = self.targets_for_surface(id).len();
        let allowed = self
            .targets_for_surface(id)
            .iter()
            .all(|window| window.should_close());
        super::vk::log(&format!(
            "[gpui_ohos] asked to close {id}: {allowed} ({targets} window(s))"
        ));
        allowed
    }

    /// Every window bound to a surface, closed one included.
    fn targets_for_surface(&self, id: &str) -> Vec<Rc<WindowShared>> {
        if id.is_empty() {
            return self.registry.windows.borrow().clone();
        }
        let surface = {
            let surfaces = self.registry.surfaces.borrow();
            surfaces
                .iter()
                .find(|(existing, _)| existing == id)
                .map(|(_, surface)| surface.clone())
        };
        let Some(surface) = surface else {
            return Vec::new();
        };
        self.registry
            .windows
            .borrow()
            .iter()
            .filter(|window| window.shares_surface(&surface))
            .cloned()
            .collect()
    }

    /// Windows an input event from a surface should reach. An empty id keeps the
    /// legacy broadcast to every window.
    pub(crate) fn route_targets(&self, id: &str) -> Vec<Rc<WindowShared>> {
        if id.is_empty() {
            return self.windows();
        }
        let surface = {
            let surfaces = self.registry.surfaces.borrow();
            surfaces
                .iter()
                .find(|(existing, _)| existing == id)
                .map(|(_, surface)| surface.clone())
        };
        let Some(surface) = surface else {
            return Vec::new();
        };
        self.registry
            .windows
            .borrow()
            .iter()
            .filter(|window| !window.is_closed() && window.shares_surface(&surface))
            .cloned()
            .collect()
    }

    /// Snapshot of live window state, for input routing and frame ticks.
    pub(crate) fn windows(&self) -> Vec<Rc<WindowShared>> {
        self.registry
            .windows
            .borrow()
            .iter()
            .filter(|window| !window.is_closed())
            .cloned()
            .collect()
    }

    /// Text around the caret, the two UTF-16 indexes, and the absolute caret rect in
    /// physical pixels, for IME context notifications.
    pub(crate) fn ime_context(&self) -> Option<super::ImeContext> {
        let rects = self.window_rect.borrow();
        let scale = super::window::SCALE as f64;
        // The focused window first: with several windows open, the first one with an input
        // handler is not necessarily the one being typed into.
        let windows = self.windows();
        let ordered = windows
            .iter()
            .filter(|window| window.is_active())
            .chain(windows.iter().filter(|window| !window.is_active()));
        for window in ordered {
            if let Some(around) = window.ime_context() {
                let cursor = around.cursor;
                // This window's own origin, not whichever window reported last.
                let (rect_x, rect_y, _, _) = rects
                    .get(window.id())
                    .copied()
                    .unwrap_or_else(|| self.primary_window_rect.get());
                let left = rect_x as f64 + cursor.origin.x.as_f32() as f64 * scale;
                let top = rect_y as f64 + cursor.origin.y.as_f32() as f64 * scale;
                let width = cursor.size.width.as_f32() as f64 * scale;
                let height = cursor.size.height.as_f32() as f64 * scale;
                return Some(super::ImeContext {
                    left: around.left,
                    right: around.right,
                    cursor_index: around.cursor_index,
                    anchor_index: around.anchor_index,
                    cursor: (left, top, width, height),
                });
            }
        }
        None
    }

    /// 把一条输入法指令交给指定的窗口。
    ///
    /// 会话结束时对旧窗口的补交走这条路：那时焦点已经移走，按当前焦点去找窗口会把
    /// 文字插进用户刚切过去的那个。
    pub(crate) fn handle_ime_for(&self, id: &str, command: super::inputmethod::ImeCommand) {
        for window in self.route_targets(id) {
            window.handle_ime(&command);
        }
    }

    /// 把输入法指令交给正在输入的那个窗口。
    ///
    /// 交给每个窗口会把在别处输入的文字插进主窗口的编辑器，正在输入的就是那个活动的窗口。
    pub(crate) fn handle_ime(&self, command: super::inputmethod::ImeCommand) {
        let windows = self.windows();
        let active = windows.iter().find(|window| window.is_active());
        // Falling back to the first window sent text composed in another window into the
        // main one. The input method's own window is the only other legitimate target.
        let owner = super::inputmethod::owner();
        let target = active.or_else(|| {
            owner
                .as_deref()
                .and_then(|owner| windows.iter().find(|window| window.id() == owner))
        });
        let Some(window) = target else {
            super::vk::log("[gpui_ohos] ime command with no window to take it");
            return;
        };
        super::vk::log(&format!(
            "[gpui_ohos] ime -> {} ({})",
            window.id(),
            if active.is_some() { "active" } else { "owner" }
        ));
        window.handle_ime(&command);
    }

    /// 把修饰键状态的变化送给这个 surface 的窗口；焦点丢失时的复位用空 id 调用，把复位
    /// 之后的状态送到每个窗口。
    pub(crate) fn dispatch_modifiers(&self, id: &str, modifiers: Modifiers) {
        for window in self.route_targets(id) {
            window.dispatch_input(PlatformInput::ModifiersChanged(
                crate::ModifiersChangedEvent {
                    modifiers,
                    capslock: crate::Capslock::default(),
                },
            ));
        }
    }

    /// 把一次按下或抬起交给窗口；按键没有被消费时按需补投它的字符。
    ///
    /// 补投只在这次分派确实没有人消费时发生，判据是 GPUI 的返回值：绑定、多键前缀、
    /// 监听器只要要了它，顺序就停在它们那里。
    pub(crate) fn dispatch_key(
        &self,
        id: &str,
        down: bool,
        keystroke: crate::Keystroke,
        text_fallback: bool,
    ) {
        for window in self.route_targets(id) {
            if !down {
                window.dispatch_input(PlatformInput::KeyUp(crate::KeyUpEvent {
                    keystroke: keystroke.clone(),
                }));
                continue;
            }
            let result = window.dispatch_input(PlatformInput::KeyDown(crate::KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            }));
            if !text_fallback || !result.propagate {
                continue;
            }
            let Some(text) = keystroke
                .key_char
                .as_deref()
                .filter(|text| !text.chars().all(char::is_control))
            else {
                continue;
            };
            window.dispatch_text(text);
        }
    }

    /// Type text the input method left to the key path.
    pub(crate) fn dispatch_text(&self, id: &str, text: &str) {
        for window in self.route_targets(id) {
            window.dispatch_text(text);
        }
    }
}

/// 把选择器应答的 token 还原成编号。
///
/// token 是 "p<id>"（路径选择）或 "n<id>"（新建路径），宿主原样回显。别的形状说明
/// 这条应答不是本次请求发出去的。
fn pick_token_id(token: &str) -> anyhow::Result<u64> {
    let digits = token
        .strip_prefix('p')
        .or_else(|| token.strip_prefix('n'))
        .filter(|digits| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or_else(|| anyhow::anyhow!("token \"{token}\" names no picker"))?;
    digits
        .parse()
        .map_err(|error| anyhow::anyhow!("token \"{token}\" names no picker: {error}"))
}

/// Surface 名字的来源。名字只发一次、从不重用：回来的名字会撞上表里仍然留着的那个窗口。
static NEXT_SURFACE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

/// How the host should open the window. Auxiliary windows belong to the window that
/// opened them and float above it; only an editor window is a top-level one.
fn window_kind_name(kind: &WindowKind) -> &'static str {
    match kind {
        WindowKind::Normal => "normal",
        WindowKind::Floating => "floating",
        WindowKind::PopUp | WindowKind::AnchoredPopup(_) => "popup",
        WindowKind::Dialog => "dialog",
        // LayerShell only exists when gpui is built with its wayland feature,
        // which this crate does not turn on, so a host here never opens one. The
        // arm is unreachable in that configuration and required in the other one.
        #[allow(unreachable_patterns)]
        _ => "normal",
    }
}

/// CREATE_WINDOW 的载荷，字段见 schema；标题走已有的 SET_TITLE，能不能调整大小是窗口
/// 自己的属性。
fn create_window_payload(
    id: &str,
    params: &WindowParams,
    fallback_width: u32,
    fallback_height: u32,
) -> String {
    let scale = super::window::SCALE;
    let bounds = params.bounds;
    let left = (bounds.origin.x.as_f32() * scale).round() as i32;
    let top = (bounds.origin.y.as_f32() * scale).round() as i32;
    let width = (bounds.size.width.as_f32() * scale).round().max(0.0) as u32;
    let height = (bounds.size.height.as_f32() * scale).round().max(0.0) as u32;
    let (width, height) = if width == 0 || height == 0 {
        (fallback_width, fallback_height)
    } else {
        (width, height)
    };
    let kind = window_kind_name(&params.kind);
    json_object(vec![
        (fields::ID, serde_json::Value::String(id.to_string())),
        (fields::LEFT, serde_json::Value::Number(left.into())),
        (fields::TOP, serde_json::Value::Number(top.into())),
        (fields::WIDTH, serde_json::Value::Number(width.into())),
        (fields::HEIGHT, serde_json::Value::Number(height.into())),
        (fields::KIND, serde_json::Value::String(kind.to_string())),
    ])
}

/// Map a GPUI cursor style to the OHOS PointerStyle enum member name.
fn cursor_style_name(style: CursorStyle) -> &'static str {
    match style {
        CursorStyle::Arrow => "DEFAULT",
        CursorStyle::IBeam => "TEXT_CURSOR",
        CursorStyle::Crosshair => "CROSS",
        CursorStyle::ClosedHand => "HAND_GRABBING",
        CursorStyle::OpenHand => "HAND_OPEN",
        CursorStyle::PointingHand => "HAND_POINTING",
        CursorStyle::ResizeLeft => "WEST",
        CursorStyle::ResizeRight => "EAST",
        CursorStyle::ResizeLeftRight => "WEST_EAST",
        CursorStyle::ResizeUp => "NORTH",
        CursorStyle::ResizeDown => "SOUTH",
        CursorStyle::ResizeUpDown => "NORTH_SOUTH",
        CursorStyle::ResizeUpLeftDownRight => "NORTH_WEST_SOUTH_EAST",
        CursorStyle::ResizeUpRightDownLeft => "NORTH_EAST_SOUTH_WEST",
        CursorStyle::ResizeColumn => "RESIZE_LEFT_RIGHT",
        CursorStyle::ResizeRow => "RESIZE_UP_DOWN",
        CursorStyle::IBeamCursorForVerticalLayout => "HORIZONTAL_TEXT_CURSOR",
        CursorStyle::OperationNotAllowed => "CURSOR_FORBID",
        CursorStyle::DragLink => "MOVE",
        CursorStyle::DragCopy => "CURSOR_COPY",
        CursorStyle::ContextualMenu => "CURSOR_CIRCLE",
    }
}

/// 一个窗口事件：{"id": string, ...}。界面上的表现是「窗口没反应」，所以每类失败都要
/// 留下自己的一行日志。
fn window_event(arg: &str, what: &str) -> Option<(String, serde_json::Value)> {
    let value: serde_json::Value = match serde_json::from_str(arg) {
        Ok(value) => value,
        Err(error) => {
            super::vk::log(&format!(
                "[gpui_ohos] {what} event is not JSON: {error} in {arg}"
            ));
            return None;
        }
    };
    let Some(id) = value[fields::ID].as_str() else {
        super::vk::log(&format!(
            "[gpui_ohos] {what} event has no surface id: {arg}"
        ));
        return None;
    };
    Some((id.to_string(), value))
}

/// 选择器答复：{"token": "p12", "items": [...]}，元素的形状见 `PickedItem`。
fn parse_picks(arg: &str) -> Option<(String, Vec<PickedItem>)> {
    let value: serde_json::Value = match serde_json::from_str(arg) {
        Ok(value) => value,
        Err(error) => {
            super::vk::log(&format!(
                "[gpui_ohos] picker answer is not JSON: {error} in {arg}"
            ));
            return None;
        }
    };
    let Some(token) = value[fields::TOKEN].as_str() else {
        super::vk::log(&format!("[gpui_ohos] picker answer has no token: {arg}"));
        return None;
    };
    let Some(array) = value[fields::ITEMS].as_array() else {
        super::vk::log(&format!("[gpui_ohos] picker answer has no items: {arg}"));
        return None;
    };
    let mut items = Vec::with_capacity(array.len());
    for item in array {
        let kind = item[fields::KIND].as_str().unwrap_or_default();
        match kind {
            "file" => {
                let fd = match item[fields::FD].as_i64() {
                    Some(fd) => match i32::try_from(fd) {
                        Ok(fd) => Some(fd),
                        Err(_) => {
                            super::vk::log(&format!(
                                "[gpui_ohos] picker answer has a file whose descriptor does not fit: {item}"
                            ));
                            return None;
                        }
                    },
                    None => None,
                };
                // 名字不参与寻址，要求它存在是为了让改过的应答在这里就报错。
                if item[fields::NAME].as_str().is_none() {
                    super::vk::log(&format!(
                        "[gpui_ohos] picker answer has a file without a name: {item}"
                    ));
                    return None;
                }
                let Some(path) = item[fields::PATH].as_str() else {
                    super::vk::log(&format!(
                        "[gpui_ohos] picker answer has a file without a path: {item}"
                    ));
                    return None;
                };
                items.push(PickedItem::File {
                    fd,
                    path: path.to_string(),
                });
            }
            "dir" => {
                let Some(path) = item[fields::PATH].as_str() else {
                    super::vk::log(&format!(
                        "[gpui_ohos] picker answer has a folder without a path: {item}"
                    ));
                    return None;
                };
                // URI 只是为了让改过的应答在这里报错，真正用它的人在上面的页面里。
                if item[fields::URI].as_str().is_none() {
                    super::vk::log(&format!(
                        "[gpui_ohos] picker answer has a folder without a uri: {item}"
                    ));
                    return None;
                }
                items.push(PickedItem::Dir {
                    path: path.to_string(),
                });
            }
            other => {
                super::vk::log(&format!(
                    "[gpui_ohos] picker answer has an item of unknown kind {other:?}: {item}"
                ));
                return None;
            }
        }
    }
    Some((token.to_string(), items))
}

/// 把一条选择器记录变成 GPUI 传下去的那个句柄：绝对路径原样给出，否则退回 "fd:<fd>"，
/// 因为不带前缀的相对路径会被编辑器当成相对位置并拒绝信任整个工程。
fn picked_handle(item: &PickedItem) -> anyhow::Result<PathBuf> {
    match item {
        PickedItem::File { fd, path } => {
            if path.starts_with('/') {
                return Ok(PathBuf::from(path));
            }
            match fd {
                Some(fd) => Ok(PathBuf::from(format!("fd:{fd}"))),
                None => anyhow::bail!("a picked file has neither a path nor a descriptor"),
            }
        }
        PickedItem::Dir { path } => Ok(PathBuf::from(path)),
    }
}

/// 窗口矩形事件里的四个数（设备像素）。
fn parse_rect(value: &serde_json::Value) -> Option<(f32, f32, f32, f32)> {
    let number = |name: &str| value[name].as_f64().map(|number| number as f32);
    Some((
        number(fields::LEFT)?,
        number(fields::TOP)?,
        number(fields::WIDTH)?,
        number(fields::HEIGHT)?,
    ))
}

impl Platform for OhosPlatform {
    fn background_executor(&self) -> BackgroundExecutor {
        self.background_executor.clone()
    }

    fn foreground_executor(&self) -> ForegroundExecutor {
        self.foreground_executor.clone()
    }

    fn text_system(&self) -> Arc<dyn PlatformTextSystem> {
        self.text_system.clone()
    }

    fn run(&self, on_finish_launching: Box<dyn 'static + FnOnce()>) {
        // The ArkTS host owns the run loop, so the callback is recorded and invoked from
        // run_app_on_surface once the XComponent surface exists.
        *self.pending_launch.borrow_mut() = Some(on_finish_launching);
    }

    fn quit(&self) {
        // 结束进程只能由宿主做，但也不能从这里直接告诉它：这次调用返回之后的收尾工作排在
        // 同一个线程上，提前离开会把它丢掉，所以循环在队列空了之后才送出退出。
        super::window::QUITTING.store(true, std::sync::atomic::Ordering::Relaxed);
        super::request_quit();
    }

    fn restart(&self, _binary_path: Option<PathBuf>, _arguments: Vec<std::ffi::OsString>) {}

    fn activate(&self, _ignoring_other_apps: bool) {}

    fn hide_cursor_until_mouse_moves(&self) {}

    fn is_cursor_visible(&self) -> bool {
        true
    }

    fn hide(&self) {}

    fn hide_other_apps(&self) {}

    fn unhide_other_apps(&self) {}

    fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
        let (w, h) = {
            let surfaces = self.registry.surfaces.borrow();
            surfaces
                .first()
                .map(|(_, surface)| {
                    let state = surface.borrow();
                    (state.width, state.height)
                })
                .unwrap_or(super::display::DEFAULT_PANEL)
        };
        vec![Rc::new(OhosDisplay::new(w, h, super::window::SCALE)) as Rc<dyn PlatformDisplay>]
    }

    fn primary_display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        self.displays().into_iter().next()
    }

    fn active_window(&self) -> Option<AnyWindowHandle> {
        let windows = self.windows();
        // 宿主报的焦点是唯一由用户决定的来源，优先级最高。退回活动标志时，两个以上窗口
        // 同时自称活动就不报，按创建顺序挑一个会把动作送进第一个窗口。
        let focused = self.focused_surface();
        let active = match windows
            .iter()
            .find(|window| focused.as_deref() == Some(window.id()))
        {
            Some(window) => window,
            None => {
                let mut active_windows = windows.iter().filter(|window| window.is_active());
                let window = active_windows.next()?;
                active_windows.next().is_none().then_some(window)?
            }
        };
        self.registry
            .handles
            .borrow()
            .iter()
            .find(|(_, shared)| {
                shared
                    .upgrade()
                    .map_or(false, |shared| Rc::ptr_eq(&shared, &active))
            })
            .map(|(handle, _)| *handle)
    }

    fn window_stack(&self) -> Option<Vec<AnyWindowHandle>> {
        // 已经关掉的窗口不列进来：会话存的就是这张表，留着它下次启动会又冒出来。
        Some(
            self.registry
                .handles
                .borrow()
                .iter()
                .filter(|(_, shared)| shared.upgrade().map_or(false, |shared| !shared.is_closed()))
                .map(|(handle, _)| *handle)
                .collect(),
        )
    }

    fn is_screen_capture_supported(&self) -> bool {
        false
    }

    fn screen_capture_sources(
        &self,
    ) -> oneshot::Receiver<GpuiResult<Vec<Rc<dyn crate::ScreenCaptureSource>>>> {
        let (tx, rx) = oneshot::channel();
        tx.send(Err(anyhow::anyhow!("Screen capture not supported on OHOS")))
            .ok();
        rx
    }

    fn open_window(
        &self,
        handle: AnyWindowHandle,
        options: WindowParams,
    ) -> anyhow::Result<Box<dyn PlatformWindow>> {
        // The first window uses the primary surface; later windows get a fresh XComponent
        // the host creates on demand, whose surface is filled in when the host reports it.
        let (id, surface) = self.surface_for_window(&options);
        let surface_valid = surface.borrow().valid;
        let shared = WindowShared::new(id, surface, options);
        // The window holding the primary surface is the main one; nothing compares ids by
        // name.
        if self
            .registry
            .surfaces
            .borrow()
            .first()
            .map_or(false, |(first, _)| *first == shared.id())
        {
            shared.mark_primary();
        }
        // 应用启动时创建的第一个窗口就是用户眼前的那个：宿主还没报焦点事件之前，它是唯一
        // 可以算作活动窗口的窗口，否则启动阶段那些按活动窗口定向的动作会进入全局分派。
        if self.windows().is_empty() {
            shared.set_active(true);
        }
        self.registry.windows.borrow_mut().push(shared.clone());
        // 主题在窗口存在之前就报过一次，宿主对没有对应页面的操作直接丢掉，所以有 surface
        // 的窗口要再告诉一次。
        if surface_valid {
            host::window_op_for(
                shared.id(),
                host::op::SET_APPEARANCE,
                self.theme_appearance.get(),
            );
        }
        self.registry
            .handles
            .borrow_mut()
            .push((handle, Rc::downgrade(&shared)));
        Ok(Box::new(OhosWindow::new(shared)))
    }

    /// Zed reports which way round its theme is so that the native window chrome matches
    /// it. The chrome is drawn by the system, and a light theme needs dark buttons.
    fn set_window_appearance(&self, appearance: Option<WindowAppearance>) {
        let value = match appearance {
            Some(WindowAppearance::Dark) | Some(WindowAppearance::VibrantDark) => "dark",
            Some(WindowAppearance::Light) | Some(WindowAppearance::VibrantLight) => "light",
            None => "system",
        };
        // Zed reports this before any window exists, and each window is told again when
        // it is created.
        self.theme_appearance.set(value);
        for window in self.registry.windows.borrow().iter() {
            host::window_op_for(window.id(), host::op::SET_APPEARANCE, value);
        }
    }

    fn window_appearance(&self) -> WindowAppearance {
        self.appearance.get()
    }

    fn open_url(&self, url: &str) {
        host::window_op(host::op::OPEN_URL, url);
    }

    fn on_open_urls(&self, callback: Box<dyn FnMut(Vec<String>)>) {
        // Only remember the listener: the folder is delivered from tick once a window has
        // drawn.
        *self.open_urls.borrow_mut() = Some(callback);
    }

    fn register_url_scheme(&self, _url: &str) -> Task<Result<()>> {
        Task::ready(Err(anyhow::anyhow!(
            "URL scheme registration not supported on OHOS"
        )))
    }

    fn prompt_for_paths(
        &self,
        options: PathPromptOptions,
    ) -> oneshot::Receiver<Result<Option<Vec<PathBuf>>>> {
        let raw = self.pick_raw(options.files, options.directories, options.multiple);
        let (sender, receiver) = oneshot::channel();
        self.foreground_executor
            .spawn(async move {
                let answer = match raw.await {
                    Ok(items) => items
                        .iter()
                        .map(picked_handle)
                        .collect::<anyhow::Result<Vec<PathBuf>>>()
                        .map(|paths| if paths.is_empty() { None } else { Some(paths) }),
                    Err(_) => Ok(None),
                };
                // 应答被拒的原因必须出现在日志里：否则界面上只表现为没反应。
                if let Err(error) = &answer {
                    super::vk::log(&format!("[gpui_ohos] picker answer rejected: {error}"));
                }
                if sender.send(answer).is_err() {
                    super::vk::log("[gpui_ohos] nobody is waiting for the picker answer");
                }
            })
            .detach();
        receiver
    }

    fn prompt_for_new_path(
        &self,
        directory: &std::path::Path,
        suggested_name: Option<&str>,
    ) -> oneshot::Receiver<Result<Option<PathBuf>>> {
        let (sender, raw) = oneshot::channel();
        let id = self.next_pick_id.get();
        self.next_pick_id.set(id + 1);
        self.pending_picks
            .borrow_mut()
            .retain(|_, waiter| !waiter.sender.is_canceled());
        // 保存对话框占一个位置，这次请求只可能拿到一条记录。
        self.pending_picks.borrow_mut().insert(
            id,
            PickWaiter {
                sender,
                max_records: 1,
                deadline: std::time::Instant::now() + PICK_ANSWER_TIMEOUT,
            },
        );
        // 请求的载荷是 JSON，字段名见 schema（pick_new_path 的请求）。
        let payload = json_object(vec![
            (fields::TOKEN, serde_json::Value::String(format!("n{id}"))),
            (
                fields::DIRECTORY,
                serde_json::Value::String(directory.display().to_string()),
            ),
            (
                fields::SUGGESTED_NAME,
                serde_json::Value::String(suggested_name.unwrap_or("").to_string()),
            ),
        ]);
        host::window_op_for(&self.picker_window(), host::op::PICK_NEW_PATH, &payload);
        let (tx, rx) = oneshot::channel();
        self.foreground_executor
            .spawn(async move {
                let answer = match raw.await {
                    Ok(items) => items.first().map(picked_handle).transpose(),
                    Err(_) => Ok(None),
                };
                if let Err(error) = &answer {
                    super::vk::log(&format!("[gpui_ohos] picker answer rejected: {error}"));
                }
                if tx.send(answer).is_err() {
                    super::vk::log("[gpui_ohos] nobody is waiting for the picker answer");
                }
            })
            .detach();
        rx
    }

    fn can_select_mixed_files_and_dirs(&self) -> bool {
        false
    }

    fn reveal_path(&self, path: &std::path::Path) {
        host::window_op(host::op::REVEAL_PATH, &path.display().to_string());
    }

    fn open_with_system(&self, path: &std::path::Path) {
        host::window_op(host::op::OPEN_WITH, &path.display().to_string());
    }

    fn on_quit(&self, callback: Box<dyn FnMut() -> bool>) {
        *self.on_quit.borrow_mut() = Some(callback);
    }

    fn on_reopen(&self, callback: Box<dyn FnMut()>) {
        *self.on_reopen.borrow_mut() = Some(callback);
    }

    fn on_system_wake(&self, callback: Box<dyn FnMut()>) {
        *self.on_system_wake.borrow_mut() = Some(callback);
    }

    /// The host reports no sleep notification, so this never fires.
    fn on_system_sleep(&self, _callback: Box<dyn FnMut()>) {}

    /// OHOS reports one display, whose bounds come from the surface size, so there is
    /// nothing to notify about.
    fn on_displays_changed(&self, _callback: Box<dyn FnMut()>) {}

    fn platform_info(&self) -> crate::PlatformInfo {
        crate::PlatformInfo {
            os: crate::OperatingSystem::Linux,
            target: crate::PlatformTarget::Native,
        }
    }

    /// The ability owns the screen, and gpui keeps repainting only while it is
    /// visible, so there is nothing to inhibit.
    fn prevent_idle_sleep(&self, reason: &str) -> Task<Result<crate::ActivityGuard>> {
        Task::ready(Err(anyhow::anyhow!(
            "Idle sleep prevention for {reason:?} is not supported on OHOS"
        )))
    }

    fn set_menus(&self, menus: Vec<Menu>, _keymap: &Keymap) {
        // OHOS has no system menu bar for application windows; the menus are kept so
        // the application can render its own (see get_menus).
        *self.menus.borrow_mut() = menus.into_iter().map(Menu::owned).collect();
    }

    fn get_menus(&self) -> Option<Vec<OwnedMenu>> {
        Some(self.menus.borrow().clone())
    }

    fn set_dock_menu(&self, _menu: Vec<MenuItem>, _keymap: &Keymap) {}

    fn on_app_menu_action(&self, callback: Box<dyn FnMut(&dyn Action)>) {
        *self.app_menu_action.borrow_mut() = Some(callback);
    }

    fn on_will_open_app_menu(&self, callback: Box<dyn FnMut()>) {
        *self.app_menu_will_open.borrow_mut() = Some(callback);
    }

    fn on_validate_app_menu_command(&self, callback: Box<dyn FnMut(&dyn Action) -> bool>) {
        *self.app_menu_validate.borrow_mut() = Some(callback);
    }

    fn compositor_name(&self) -> &'static str {
        "OHOS"
    }

    fn app_path(&self) -> Result<PathBuf> {
        Err(anyhow::anyhow!("app_path not available on OHOS"))
    }

    fn path_for_auxiliary_executable(&self, _name: &str) -> Result<PathBuf> {
        Err(anyhow::anyhow!(
            "path_for_auxiliary_executable not available on OHOS"
        ))
    }

    fn set_cursor_style(&self, style: CursorStyle) {
        // Cursor updates follow the mouse, so logging each one would drown the log.
        host::window_op_quiet(host::op::SET_CURSOR, cursor_style_name(style));
    }

    fn should_auto_hide_scrollbars(&self) -> bool {
        false
    }

    fn read_from_clipboard(&self) -> Option<ClipboardItem> {
        super::clipboard::read_text().map(ClipboardItem::new_string)
    }

    fn write_to_clipboard(&self, item: ClipboardItem) {
        if let Some(text) = item.text() {
            super::clipboard::write_text(&text);
        }
    }

    fn read_from_primary(&self) -> Option<ClipboardItem> {
        self.read_from_clipboard()
    }

    fn write_to_primary(&self, item: ClipboardItem) {
        self.write_to_clipboard(item)
    }

    fn write_credentials(&self, url: &str, username: &str, password: &[u8]) -> Task<Result<()>> {
        let url = url.to_string();
        let username = username.to_string();
        let password = password.to_vec();
        self.background_executor
            .spawn(async move { Ok(super::credentials::write(&url, &username, &password).await?) })
    }

    fn read_credentials(&self, url: &str) -> Task<Result<Option<(String, Vec<u8>)>>> {
        let url = url.to_string();
        self.background_executor
            .spawn(async move { Ok(super::credentials::read(&url).await?) })
    }

    fn delete_credentials(&self, url: &str) -> Task<Result<()>> {
        let url = url.to_string();
        self.background_executor
            .spawn(async move { Ok(super::credentials::delete(&url).await?) })
    }

    fn keyboard_layout(&self) -> Box<dyn PlatformKeyboardLayout> {
        Box::new(OhosKeyboardLayout)
    }

    fn keyboard_mapper(&self) -> Rc<dyn PlatformKeyboardMapper> {
        Rc::new(OhosKeyboardMapper)
    }

    fn on_keyboard_layout_change(&self, _callback: Box<dyn FnMut()>) {}

    fn thermal_state(&self) -> ThermalState {
        self.thermal.get()
    }

    fn on_thermal_state_change(&self, callback: Box<dyn FnMut()>) {
        *self.on_thermal_change.borrow_mut() = Some(callback);
    }
}
