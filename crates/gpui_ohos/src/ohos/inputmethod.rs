//! OHOS input-method bridge (native C API).
//!
//! The IME drives a TextEditorProxy from a non-UI thread, so callbacks only
//! enqueue commands or read a cursor-context snapshot; OhosPlatform::tick
//! drains the queue on the UI thread and pushes text/selection updates back to
//! the input method, which is what makes it enter composing mode.

use std::ffi::{CString, c_char, c_int, c_void};
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

unsafe extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

const RTLD_NOW: c_int = 2;

/// 输入法交下来的一个编辑动作。
///
/// 每一条都直接对应编辑器要执行的一件事，没有「这次归属谁」的判断：输入法组字时自己
/// 消化按键，不组字时才把这些交出来。参照 Qt 的 QOhosInputContext，它的每个代理回调
/// 也是这样一对一映射。
pub(crate) enum ImeCommand {
    /// 提交一段最终文本。
    Commit(String),
    /// 退格若干次。次数是输入法的重复计数，长按退格会给出大于一的数。
    Backspace(usize),
    /// 向前删除若干次。
    DeleteForward(usize),
    /// 一次输入法替应用接下的回车。
    Enter,
    /// 更新预上屏。
    Preview { text: String, start: i32, end: i32 },
    /// 结束预上屏，不提交也不删除。
    ClearPreview,
    /// 光标往某个方向移动。
    MoveCursor(i32),
}

static ATTACHED: Mutex<bool> = Mutex::new(false);
/// What the input method is doing, and for which window.
///
/// One client serves the whole process and the system binds it to whichever window
/// holds focus, so "asked for" and "showing" are genuinely different states: a
/// request made while another window had focus cannot be served until its own
/// window is focused, which is what the retry below waits for.
#[derive(Clone, PartialEq)]
enum ImeSession {
    /// Nobody asked, or the window that had is gone.
    Idle,
    /// A window's field asked; the input method is not showing for it yet.
    Wanted { owner: String, generation: u64 },
    /// Showing for this window.
    Showing { owner: String, generation: u64 },
}

static SESSION: Mutex<ImeSession> = Mutex::new(ImeSession::Idle);

impl ImeSession {
    fn owner(&self) -> Option<&str> {
        match self {
            ImeSession::Idle => None,
            ImeSession::Wanted { owner, .. } | ImeSession::Showing { owner, .. } => Some(owner),
        }
    }

    /// 这个会话服务的输入目标。
    ///
    /// 只有窗口与焦点代数都相同才算同一个目标：换了标签页之后窗口不变、代数变了，
    /// 那是另一个输入目标，它的候选窗与绑定都不能沿用。
    fn target(&self) -> Option<(&str, u64)> {
        match self {
            ImeSession::Idle => None,
            ImeSession::Wanted {
                owner, generation, ..
            }
            | ImeSession::Showing {
                owner, generation, ..
            } => Some((owner, *generation)),
        }
    }
}
/// Frames left before the next attempt, so a refusal is retried without asking
/// (and logging) on every single frame.
static RETRY_IN: AtomicU32 = AtomicU32::new(0);
const RETRY_FRAMES: u32 = 30;
/// 光标两侧的文本与它的位置，一次更新、同属一版。
///
/// 这是拉取型回调唯一能读的东西。它们可能跑在输入法线程上，而文档只在平台线程上改，
/// 所以它们不能去读编辑器，只能读这份由平台线程在每次文本、光标或选区变化后写下的
/// 快照。
///
/// 三个下标都以 UTF-16 计，坐标基于 `left + right`。左右文本、光标与锚点必须同源：
/// 分开读会让输入法拿到的文本与它的索引对不上，联想与候选词就选错位置。
#[derive(Default)]
struct TextAroundCursor {
    left: String,
    right: String,
    cursor_index: i32,
    anchor_index: i32,
    /// 光标矩形，供光标位置通知使用。
    cursor: (f64, f64, f64, f64),
}

static AROUND_CURSOR: Mutex<Option<TextAroundCursor>> = Mutex::new(None);

static PROXY: AtomicUsize = AtomicUsize::new(0);
type ConfigSetterBool = unsafe extern "C" fn(*mut c_void, bool) -> i32;

static SET_PREVIEW_SUPPORT: OnceLock<ConfigSetterBool> = OnceLock::new();
static NOTIFY_SELECTION: OnceLock<
    unsafe extern "C" fn(*mut c_void, *mut u16, usize, i32, i32) -> i32,
> = OnceLock::new();
static NOTIFY_CONFIGURATION: OnceLock<unsafe extern "C" fn(*mut c_void, i32, i32) -> i32> =
    OnceLock::new();
static NOTIFY_CURSOR: OnceLock<unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32> =
    OnceLock::new();
static CURSOR_CREATE: OnceLock<unsafe extern "C" fn(f64, f64, f64, f64) -> *mut c_void> =
    OnceLock::new();
static SHOW_TEXT_INPUT: OnceLock<unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32> =
    OnceLock::new();
static HIDE_TEXT_INPUT: OnceLock<unsafe extern "C" fn(*mut c_void) -> i32> = OnceLock::new();
static DETACH: OnceLock<unsafe extern "C" fn(*mut c_void) -> i32> = OnceLock::new();
static OPTIONS: AtomicUsize = AtomicUsize::new(0);

fn utf16_to_string(text: *const u16, length: usize) -> String {
    if text.is_null() || length == 0 {
        return String::new();
    }
    let slice = unsafe { std::slice::from_raw_parts(text, length) };
    String::from_utf16_lossy(slice)
}

unsafe extern "C" fn on_insert(_proxy: *mut c_void, text: *const u16, length: usize) {
    let value = utf16_to_string(text, length);
    if !value.is_empty() {
        super::vk::log(&format!(
            "[gpui_ohos] ime insert: {} char(s)",
            value.chars().count()
        ));
        push_text(value);
    }
}

unsafe extern "C" fn on_delete_backward(_proxy: *mut c_void, length: i32) {
    push(ImeCommand::Backspace(length.max(1) as usize));
}

unsafe extern "C" fn on_delete_forward(_proxy: *mut c_void, length: i32) {
    push(ImeCommand::DeleteForward(length.max(1) as usize));
}

unsafe extern "C" fn on_preview(
    _proxy: *mut c_void,
    text: *const u16,
    length: usize,
    start: i32,
    end: i32,
) -> i32 {
    let composing = utf16_to_string(text, length);
    *PREVIEW.lock().unwrap() = composing.clone();
    push(ImeCommand::Preview {
        text: composing,
        start,
        end,
    });
    0
}

unsafe extern "C" fn on_finish_preview(_proxy: *mut c_void) {
    // 结束预上屏等于把它定下来，不是把它丢掉。Qt 在这里调 commit()：缓存里有文本就
    // 提交成正文，没有就什么都不做。
    //
    // 没有缓存说明这段预上屏已经被 `InsertText` 提交过——那次提交已经把缓存清掉，
    // 这里再发一条清理会让刚写进正文的内容被抹掉。
    let composing = std::mem::take(&mut *PREVIEW.lock().unwrap());
    if !composing.is_empty() {
        push(ImeCommand::Commit(composing));
    }
}

/// Fill the config the input method asks about.
///
/// `OH_InputMethodController_Attach` calls this once, synchronously, before it
/// finishes binding; a later call happens whenever the input method needs the
/// configuration again. Everything it sets belongs to the object it is handed -
/// building a fresh config here would write into something the framework never
/// looks at.
unsafe extern "C" fn on_get_text_config(_proxy: *mut c_void, config: *mut c_void) {
    // 这一行在 C 回调里直接写，不经过队列也不等下一拍：它要回答的是「框架到底有没有
    // 问过配置」，经过任何缓冲都可能是缓冲里没有而不是没问过。
    super::vk::log(&format!(
        "[gpui_ohos] ime GetTextConfig called, config={}",
        !config.is_null()
    ));
    // 只设预上屏支持，其余全部留平台默认值。
    //
    // 预上屏是组字中的文字要画进编辑框的那项能力，支持它才能让输入法把拼音交过来。
    // 输入类型与按键消费两项 Qt 都不设：它们改变的是输入法对编辑框的假设，设错会把
    // 按键的委派策略带到另一个方向，而这条路上没有可对照的判据。
    // SAFETY: the framework passes a live config object, and the setter only
    // writes into it.
    unsafe {
        let preview = SET_PREVIEW_SUPPORT.get().map(|set| set(config, true));
        super::vk::log(&format!("[gpui_ohos] ime config preview={preview:?}"));
    }
}

unsafe extern "C" fn on_text_index_at_cursor(_proxy: *mut c_void) -> i32 {
    AROUND_CURSOR
        .lock()
        .unwrap()
        .as_ref()
        .map_or(0, |around| around.cursor_index)
}

unsafe extern "C" fn write_text_slice(number: i32, text: *mut u16, length: *mut usize, left: bool) {
    let around = AROUND_CURSOR.lock().unwrap();
    let Some(around) = around.as_ref() else {
        if !length.is_null() {
            unsafe { *length = 0 };
        }
        return;
    };
    // 光标两侧的文本各存一份，取尾部或头部若干单位即可，不必再算下标。
    let chars: Vec<u16> = if left {
        let chars: Vec<u16> = around.left.encode_utf16().collect();
        chars[chars.len().saturating_sub(around.left.len())..].to_vec()
    } else {
        around.right.encode_utf16().collect()
    };
    let count = number.max(0) as usize;
    let slice = if left {
        &chars[chars.len().saturating_sub(count)..]
    } else {
        &chars[..count.min(chars.len())]
    };
    if !text.is_null() && !length.is_null() {
        // SAFETY: both pointers are non-null and the capacity came from the
        // caller, which owns a buffer of that size.
        unsafe {
            let capacity = *length;
            let copied = slice.len().min(capacity);
            std::ptr::copy_nonoverlapping(slice.as_ptr(), text, copied);
            *length = copied;
        }
    }
}

unsafe extern "C" fn on_get_left_text(
    _proxy: *mut c_void,
    number: i32,
    text: *mut u16,
    length: *mut usize,
) {
    // SAFETY: the pointers come straight from the input method.
    unsafe { write_text_slice(number, text, length, true) };
}

unsafe extern "C" fn on_get_right_text(
    _proxy: *mut c_void,
    number: i32,
    text: *mut u16,
    length: *mut usize,
) {
    // SAFETY: the pointers come straight from the input method.
    unsafe { write_text_slice(number, text, length, false) };
}

/// The text the input method is composing right now.
///
/// Pressing enter confirms that composition, and the input method reports the
/// text only through the preview callbacks - the enter callback says nothing
/// about it. Committing a bare newline instead made the composition vanish in a
/// single-line field without ever being inserted.
static PREVIEW: Mutex<String> = Mutex::new(String::new());

unsafe extern "C" fn on_enter_key(_proxy: *mut c_void, _kind: i32) {
    let composing = std::mem::take(&mut *PREVIEW.lock().unwrap());
    super::vk::log(&format!(
        "[gpui_ohos] ime enter: composing {} char(s)",
        composing.chars().count()
    ));
    if !composing.is_empty() {
        push(ImeCommand::Commit(composing));
        return;
    }
    // 输入法把这次回车接走了，按键路径上不会再有它。这个回调就是应用唯一还能拿到它的
    // 地方，所以没有组字时也要把它交下去，否则回车在正文里什么也不做。
    push(ImeCommand::Enter);
}

unsafe extern "C" fn on_move_cursor(_proxy: *mut c_void, direction: i32) {
    push(ImeCommand::MoveCursor(direction));
}

/// Attach 成功之后立刻告诉输入法这个编辑框长什么样。
///
/// 回车键的类型与文本输入的类型都取编辑器最常见的那个：多行、没有特定回车含义。
/// 不推送的话输入法用默认值，回车键会被当成单行输入框的提交键。
fn notify_configuration(proxy: *mut c_void, enter_key: i32) {
    /// IME_TEXT_INPUT_TYPE_MULTILINE
    const MULTILINE: i32 = 1;
    let Some(notify) = NOTIFY_CONFIGURATION.get() else {
        return;
    };
    // SAFETY: proxy 是绑定成功时存下的那一个，通知函数只读它。
    let code = unsafe { notify(proxy, enter_key, MULTILINE) };
    super::vk::log(&format!(
        "[gpui_ohos] ime configuration change enter={enter_key} code={code}"
    ));
}


/// 编辑器要的确认键形态，最近一次由编辑器报上来的那个。
///
/// 编辑器每一帧算一次它想要的形态并交到这里，输入法只在变化时才需要知道，所以与上一次
/// 发出去的比，变了才推。绑定发生在任何一帧之前，那时还没有编辑器报过形态，先按未指定。
static ENTER_KEY: AtomicI32 = AtomicI32::new(ENTER_KEY_UNSPECIFIED);

/// IME_ENTER_KEY_UNSPECIFIED
const ENTER_KEY_UNSPECIFIED: i32 = 0;

/// 编辑器报了它想要的确认键形态。
///
/// 按语义映射：确认键提交这个输入框是 `Done`，换下一个是 `Next`，上一个是 `Previous`，
/// 发起搜索是 `Search`，发送消息是 `Send`，跳转是 `Go`，插入换行是 `Newline`。没有具体
/// 含义的交给输入法自己决定。
pub(crate) fn set_enter_key(action: crate::TextInputAction) {
    use crate::TextInputAction;
    let key = match action {
        TextInputAction::Unspecified => ENTER_KEY_UNSPECIFIED,
        TextInputAction::Enter => 8,
        TextInputAction::Done => 6,
        TextInputAction::Go => 2,
        TextInputAction::Next => 5,
        TextInputAction::Previous => 7,
        TextInputAction::Search => 3,
        TextInputAction::Send => 4,
    };
    if ENTER_KEY.swap(key, Ordering::SeqCst) == key {
        return;
    }
    let proxy = PROXY.load(Ordering::Relaxed) as *mut c_void;
    if proxy.is_null() {
        return;
    }
    notify_configuration(proxy, key);
}

/// 下一拍是否要把周围文本推一遍。
static PUSH_CONTEXT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 输入法是否已经绑定。
///
/// 绑定着的时候，字母与中文的文本由它的提交回调负责；没有绑定时那一路不存在，只能
/// 按键路径补投。
pub(crate) fn is_attached() -> bool {
    PROXY.load(Ordering::Relaxed) != 0
}

/// 输入法是否正在组字。
///
/// 判据是「输入法收了一个可打印键却还没交回文本」。预上屏缓存不能用：它要输入法调用
/// `SetPreviewText` 才会建立，而这条输入法直接提交，从不调用，缓存永远是空的。
pub(crate) fn is_composing() -> bool {
    super::key_router::is_composing()
}

/// 取走「需要推一次上下文」这个请求。
pub(crate) fn take_context_request() -> bool {
    PUSH_CONTEXT.swap(false, Ordering::SeqCst)
}

/// 丢掉记住的上下文，让下一次更新无条件推一遍。
pub(crate) fn forget_context() {
    *AROUND_CURSOR.lock().unwrap() = None;
}

/// 软键盘的可见状态变了。
///
/// 它说的是面板有没有弹出来，不是「输入法是否在组字」——物理键盘场景下它可能一直不
/// 变。所以它只用来记状态，不参与任何按键归属。
unsafe extern "C" fn on_keyboard_status(_proxy: *mut c_void, status: i32) {
    /// IME_KEYBOARD_STATUS_SHOW
    const SHOW: i32 = 2;
    /// IME_KEYBOARD_STATUS_HIDE
    const HIDE: i32 = 1;
    if status == SHOW || status == HIDE {
        super::vk::log(&format!(
            "[gpui_ohos] ime keyboard {}",
            if status == SHOW { "shown" } else { "hidden" }
        ));
    }
}

unsafe extern "C" fn on_noop_i32(_proxy: *mut c_void, _value: i32) {}
unsafe extern "C" fn on_noop_two(_proxy: *mut c_void, _a: i32, _b: i32) {}
unsafe extern "C" fn on_private_command(
    _proxy: *mut c_void,
    _command: *mut c_void,
    _size: usize,
) -> i32 {
    0
}

/// Attach the application to the system input method. Safe to call repeatedly.
pub(crate) fn attach() {
    let mut attached = ATTACHED.lock().unwrap();
    if *attached {
        return;
    }
    unsafe {
        let lib = dlopen(
            CString::new("libohinputmethod.so").unwrap().as_ptr(),
            RTLD_NOW,
        );
        if lib.is_null() {
            super::vk::log("[gpui_ohos] inputmethod library not found");
            return;
        }
        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let p = dlsym(lib, CString::new($name).unwrap().as_ptr());
                if p.is_null() {
                    super::vk::log(concat!("[gpui_ohos] missing IME symbol: ", $name));
                    return;
                }
                std::mem::transmute::<*mut c_void, $ty>(p)
            }};
        }

        type ProxyCreate = unsafe extern "C" fn() -> *mut c_void;
        type ProxySet = unsafe extern "C" fn(*mut c_void, *const c_void) -> i32;
        type OptionsCreate = unsafe extern "C" fn(bool) -> *mut c_void;
        type Attach = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> i32;
        type ShowTextInput = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
        type HideTextInput = unsafe extern "C" fn(*mut c_void) -> i32;
        type Detach = unsafe extern "C" fn(*mut c_void) -> i32;
        type NotifySelection = unsafe extern "C" fn(*mut c_void, *mut u16, usize, i32, i32) -> i32;
        type NotifyCursor = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
        type CursorCreate = unsafe extern "C" fn(f64, f64, f64, f64) -> *mut c_void;
        type NotifyConfiguration = unsafe extern "C" fn(*mut c_void, i32, i32) -> i32;

        let proxy_create: ProxyCreate = sym!("OH_TextEditorProxy_Create", ProxyCreate);
        let set_insert: ProxySet = sym!("OH_TextEditorProxy_SetInsertTextFunc", ProxySet);
        let set_backward: ProxySet = sym!("OH_TextEditorProxy_SetDeleteBackwardFunc", ProxySet);
        let set_forward: ProxySet = sym!("OH_TextEditorProxy_SetDeleteForwardFunc", ProxySet);
        let set_preview: ProxySet = sym!("OH_TextEditorProxy_SetSetPreviewTextFunc", ProxySet);
        let set_finish: ProxySet = sym!("OH_TextEditorProxy_SetFinishTextPreviewFunc", ProxySet);
        let set_config: ProxySet = sym!("OH_TextEditorProxy_SetGetTextConfigFunc", ProxySet);
        let set_status: ProxySet = sym!("OH_TextEditorProxy_SetSendKeyboardStatusFunc", ProxySet);
        let set_enter: ProxySet = sym!("OH_TextEditorProxy_SetSendEnterKeyFunc", ProxySet);
        let set_move: ProxySet = sym!("OH_TextEditorProxy_SetMoveCursorFunc", ProxySet);
        let set_selection: ProxySet =
            sym!("OH_TextEditorProxy_SetHandleSetSelectionFunc", ProxySet);
        let set_extend: ProxySet = sym!("OH_TextEditorProxy_SetHandleExtendActionFunc", ProxySet);
        let set_left: ProxySet = sym!("OH_TextEditorProxy_SetGetLeftTextOfCursorFunc", ProxySet);
        let set_right: ProxySet = sym!("OH_TextEditorProxy_SetGetRightTextOfCursorFunc", ProxySet);
        let set_index: ProxySet = sym!("OH_TextEditorProxy_SetGetTextIndexAtCursorFunc", ProxySet);
        let set_private: ProxySet =
            sym!("OH_TextEditorProxy_SetReceivePrivateCommandFunc", ProxySet);
        // Optional: an older image may not export it, and a config that omits it
        // still binds, just without preview text.
        let set_preview_support = dlsym(
            lib,
            CString::new("OH_TextConfig_SetPreviewTextSupport")
                .unwrap()
                .as_ptr(),
        );
        // The reason travels with the options so the system knows what asked for
        // the keyboard: a touch on a field reads differently from a keystroke.
        let options_create_with_reason = dlsym(
            lib,
            CString::new("OH_AttachOptions_CreateWithRequestKeyboardReason")
                .unwrap()
                .as_ptr(),
        );
        let options_create: OptionsCreate = sym!("OH_AttachOptions_Create", OptionsCreate);
        let attach: Attach = sym!("OH_InputMethodController_Attach", Attach);
        let detach_symbol: Detach = sym!("OH_InputMethodController_Detach", Detach);
        let show_text_input: ShowTextInput =
            sym!("OH_InputMethodProxy_ShowTextInput", ShowTextInput);
        // Optional: older system images do not export it, and a missing hide
        // must not abort the whole attach.
        let hide_raw = dlsym(
            lib,
            CString::new("OH_InputMethodProxy_HideKeyboard")
                .unwrap()
                .as_ptr(),
        );
        let hide_text_input: Option<HideTextInput> = if hide_raw.is_null() {
            super::vk::log("[gpui_ohos] missing IME symbol: OH_InputMethodProxy_HideKeyboard");
            None
        } else {
            Some(std::mem::transmute::<*mut c_void, HideTextInput>(hide_raw))
        };
        let notify_selection: NotifySelection =
            sym!("OH_InputMethodProxy_NotifySelectionChange", NotifySelection);
        let notify_config: NotifyConfiguration = sym!(
            "OH_InputMethodProxy_NotifyConfigurationChange",
            NotifyConfiguration
        );
        let notify_cursor: NotifyCursor =
            sym!("OH_InputMethodProxy_NotifyCursorUpdate", NotifyCursor);
        let cursor_create: CursorCreate = sym!("OH_CursorInfo_Create", CursorCreate);
        // The symbol is the one named above, whose C signature is this type.
        if !set_preview_support.is_null() {
            let setter: ConfigSetterBool = std::mem::transmute(set_preview_support);
            let _ = SET_PREVIEW_SUPPORT.set(setter);
        }
        let _ = DETACH.set(detach_symbol);
        let _ = NOTIFY_SELECTION.set(notify_selection);
        let _ = NOTIFY_CONFIGURATION.set(notify_config);
        let _ = NOTIFY_CURSOR.set(notify_cursor);
        let _ = CURSOR_CREATE.set(cursor_create);
        let _ = SHOW_TEXT_INPUT.set(show_text_input);
        if let Some(hide) = hide_text_input {
            let _ = HIDE_TEXT_INPUT.set(hide);
        }

        let proxy = proxy_create();
        if proxy.is_null() {
            super::vk::log("[gpui_ohos] OH_TextEditorProxy_Create failed");
            return;
        }
        // 每个 setter 都回报它的结果。装不上就是装不上，记一行比事后猜便宜。
        let mut failed = Vec::new();
        {
            let ref mut report = |name: &str, code: i32| {
                if code != 0 {
                    failed.push(format!("{name}={code}"));
                }
            };
            report("insert", set_insert(proxy, on_insert as *const c_void));
            report(
                "backward",
                set_backward(proxy, on_delete_backward as *const c_void),
            );
            report(
                "forward",
                set_forward(proxy, on_delete_forward as *const c_void),
            );
            report("preview", set_preview(proxy, on_preview as *const c_void));
            report(
                "finish",
                set_finish(proxy, on_finish_preview as *const c_void),
            );
            report(
                "config",
                set_config(proxy, on_get_text_config as *const c_void),
            );
            report(
                "status",
                set_status(proxy, on_keyboard_status as *const c_void),
            );
            report("enter", set_enter(proxy, on_enter_key as *const c_void));
            report("move", set_move(proxy, on_move_cursor as *const c_void));
            report(
                "selection",
                set_selection(proxy, on_noop_two as *const c_void),
            );
            report("extend", set_extend(proxy, on_noop_i32 as *const c_void));
            report("left", set_left(proxy, on_get_left_text as *const c_void));
            report(
                "right",
                set_right(proxy, on_get_right_text as *const c_void),
            );
            report(
                "index",
                set_index(proxy, on_text_index_at_cursor as *const c_void),
            );
            report(
                "private",
                set_private(proxy, on_private_command as *const c_void),
            );
        }
        super::vk::log(&format!(
            "[gpui_ohos] ime proxy setters: {}",
            if failed.is_empty() {
                "all accepted".to_string()
            } else {
                failed.join(" ")
            }
        ));

        // The reason travels with the options so the system knows what asked for the
        // keyboard. IME_REQUEST_KEYBOARD_REASON_OTHER = 0 when the older entry point is
        // all the image has.
        const REASON_OTHER: i32 = 0;
        type OptionsCreateWithReason = unsafe extern "C" fn(bool, i32) -> *mut c_void;
        let options = if options_create_with_reason.is_null() {
            options_create(true)
        } else {
            // The symbol is the one named above, whose C signature is this type.
            let create: OptionsCreateWithReason = std::mem::transmute(options_create_with_reason);
            create(true, REASON_OTHER)
        };
        OPTIONS.store(options as usize, Ordering::Relaxed);
        let mut proxy_out: *mut c_void = std::ptr::null_mut();
        let code = attach(proxy, options, &mut proxy_out);
        super::vk::log(&format!("[gpui_ohos] IME attach code={code}"));
        if code == 0 && !proxy_out.is_null() {
            PROXY.store(proxy_out as usize, Ordering::Relaxed);
            let show_code = show_text_input(proxy_out, options);
            super::vk::log(&format!("[gpui_ohos] IME showTextInput code={show_code}"));
            // 绑定成功之后立刻把编辑框的形态告诉输入法。它据此决定回车键长什么样、
            // 文本框能不能换行；不问它就一直用默认值。
            notify_configuration(proxy_out, ENTER_KEY.load(Ordering::SeqCst));
            // 周围文本要等编辑器把第一帧的文本读出来才有，所以放到下一拍再推。
            // 少这一推，输入法手里的上下文要等到用户第一次改动才会出现。
            PUSH_CONTEXT.store(true, Ordering::SeqCst);
            // Only a client the system accepted may count as attached: it refuses
            // while the window it would bind to is not focused yet (12800003), and
            // remembering that refusal as success stopped every later attempt.
            *attached = true;
        }
    }
}

/// Re-enter the editing state so the input method accepts keys again.
///
/// The IME leaves the editing state whenever its panel hides (window blur,
/// focus moving elsewhere), and only ShowTextInput restores it. Attaching
/// once at startup is not enough: the client must show again once the editor
/// actually holds focus, otherwise every key is dropped with "keyEvent is not
/// consumed by ime".
fn try_show() -> i32 {
    let proxy = PROXY.load(Ordering::Relaxed) as *mut c_void;
    let options = OPTIONS.load(Ordering::Relaxed) as *mut c_void;
    if proxy.is_null() || options.is_null() {
        return -1;
    }
    match SHOW_TEXT_INPUT.get() {
        Some(show) => unsafe { show(proxy, options) },
        None => -1,
    }
}

/// Move to a new state and say so.
///
/// The transitions are the whole story of a session, and the ones that go wrong
/// are the ones worth reading: a window that stays "wanted" is one the system has
/// not accepted yet.
fn set_session(next: ImeSession) {
    let mut session = SESSION.lock().unwrap();
    if *session == next {
        return;
    }
    let described = match &next {
        ImeSession::Idle => "idle".to_string(),
        ImeSession::Wanted { owner, .. } => format!("wanted for {owner}"),
        // Only the owner: the line below already says what happened to it.
        ImeSession::Showing { owner, .. } => owner.clone(),
    };
    let showing = matches!(next, ImeSession::Showing { .. });
    *session = next;
    if showing {
        super::vk::log(&format!("[gpui_ohos] IME showing for {described}"));
    } else {
        super::vk::log(&format!("[gpui_ohos] IME session: {described}"));
    }
}

fn session() -> ImeSession {
    SESSION.lock().unwrap().clone()
}

/// 一个窗口的输入目标请求输入法。
///
/// `generation` 是那次请求所属的焦点代数。窗口相同但代数不同，说明焦点换到了另一个
/// 输入目标上——切换标签页就是这种情形。旧目标的候选窗属于它自己，必须先解绑再为
/// 新目标绑定，否则它会跟着过去。
pub fn show(owner: &str, generation: u64) {
    if session().target() != Some((owner, generation)) {
        end_session();
        detach();
    }
    set_session(ImeSession::Wanted {
        owner: owner.to_string(),
        generation,
    });
    RETRY_IN.store(0, Ordering::Relaxed);
}

/// A window's text field gave the input method up.
///
/// Only the owner may end the session. A window that merely lost focus reported
/// this as well, and hiding there ended the session of the window that had just
/// taken focus over - the panel stayed, and everything typed went nowhere.
pub fn hide(owner: &str) {
    let current = session();
    if current.owner() != Some(owner) {
        return;
    }
    let was_showing = matches!(current, ImeSession::Showing { .. });
    end_session();
    if !was_showing {
        return;
    }
    let proxy = PROXY.load(Ordering::Relaxed) as *mut c_void;
    if proxy.is_null() {
        return;
    }
    if let Some(hide) = HIDE_TEXT_INPUT.get() {
        // SAFETY: proxy 是绑定成功时存下的那一个，隐藏只读它。
        let code = unsafe { hide(proxy) };
        super::vk::log(&format!("[gpui_ohos] IME hide code={code}"));
    }
    detach();
}

/// 解绑当前的输入法客户端。
///
/// 候选窗属于它的输入目标。焦点换到另一个目标、或者一个输入目标不再需要输入法时，
/// 只隐藏面板不够：客户端还绑在旧目标上，它的候选窗会跟着焦点过去。解绑是系统提供
/// 的结束方式——OpenHarmony 在 `Close` 里释放通道、结束预上屏、撤掉可编辑状态。
///
/// 解绑之后那个 proxy 一律不再使用，无论解绑本身返回什么。
fn detach() {
    let proxy = PROXY.swap(0, Ordering::SeqCst) as *mut c_void;
    if proxy.is_null() {
        return;
    }
    let Some(detach) = DETACH.get() else {
        return;
    };
    // SAFETY: proxy 是绑定成功时存下的那一个，解绑只读它，并且从此不再使用。
    let code = unsafe { detach(proxy) };
    if code != 0 {
        super::vk::log(&format!("[gpui_ohos] IME detach code={code}"));
    }
}

/// The window the input method is bound to, if one asked for it.
pub(crate) fn owner() -> Option<String> {
    session().owner().map(|owner| owner.to_string())
}

/// Forget a window that is gone: a dead owner would otherwise keep the retry
/// below asking the system about a window that no longer exists.
pub(crate) fn forget(id: &str) {
    {
        let session = SESSION.lock().unwrap();
        if session.owner() != Some(id) {
            return;
        }
    }
    super::vk::log(&format!(
        "[gpui_ohos] IME session: idle, window {id} is gone"
    ));
    end_session();
}

/// Replay a pending request once its window holds focus, and keep retrying.
///
/// The system binds the client to the focused window only: asking while another
/// window has focus answers 12800003 IME_ERR_IMCLIENT ("the edit box is not
/// focused"), and it detaches the client whenever focus moves (12800009). The
/// application asks exactly once per focus change, so a single refusal used to
/// leave that window without an input method for good.
pub(crate) fn apply(active: Option<&str>) {
    let (owner, generation) = match session() {
        ImeSession::Wanted { owner, generation } => (owner, generation),
        // A session that is idle has nothing to replay, and one that is already
        // showing must not be asked again: repeating show resets a composition.
        _ => return,
    };
    if active != Some(owner.as_str()) {
        return;
    }
    if RETRY_IN.load(Ordering::Relaxed) > 0 {
        RETRY_IN.fetch_sub(1, Ordering::Relaxed);
        return;
    }
    let code = show_now();
    if code == 0 {
        set_session(ImeSession::Showing { owner, generation });
    } else {
        RETRY_IN.store(RETRY_FRAMES, Ordering::Relaxed);
        log_refusal(code, &owner);
    }
}

/// Ask for the input method, attaching first when the system had detached the
/// client. Returns the code the system answered with.
fn show_now() -> i32 {
    let code = try_show();
    if code == 0 {
        return 0;
    }
    // 12800009 IME_ERR_DETACHED: the system unbinds the client when its window
    // loses focus, and a detached client rejects ShowTextInput. Bind again.
    *ATTACHED.lock().unwrap() = false;
    *AROUND_CURSOR.lock().unwrap() = None;
    attach();
    try_show()
}

/// Report a repeating refusal once per code, the way the context notifications do.
fn log_refusal(code: i32, owner: &str) {
    static LAST_REFUSAL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    if LAST_REFUSAL.swap(code, Ordering::Relaxed) == code {
        return;
    }
    super::vk::log(&format!(
        "[gpui_ohos] IME refused for {owner}: code={code}; retrying"
    ));
}

/// 一条编辑指令进主线程的有序队列。
///
/// 回调本身不改文档、不碰 GPUI 实体：它可能跑在输入法线程上，而文档只在平台线程改。
/// 把它排在队列里，与按键、文本共享同一个到达顺序。
fn push(command: ImeCommand) {
    // 输入法交下了编辑动作，它对那个键的答复到此为止。
    super::key_router::note_ime_responded();
    super::input_queue::submit(
        owner().unwrap_or_default(),
        super::input_queue::generation(),
        super::input_queue::Input::Ime { command },
    );
}

/// 一段最终文本。走与物理按键打出的字符同一条路。
///
/// 提交之后缓存里的预上屏就没有意义了：它已经被这段文本取代，留着会在下一次结束时
/// 再提交一遍。
fn push_text(text: String) {
    // 输入法交回了文本，它对那个键的答复到此为止。
    super::key_router::note_ime_responded();
    PREVIEW.lock().unwrap().clear();
    super::input_queue::submit(
        owner().unwrap_or_default(),
        super::input_queue::generation(),
        super::input_queue::Input::Text {
            window_id: owner().unwrap_or_default(),
            text,
        },
    );
}

/// 结束一个会话：清掉它的预上屏，换一代，让还在路上的回调失效。
///
/// 换代是关键。输入法的回调是异步到达的，一个附着在旧窗口上的输入法可能在我们已经
/// 换到新窗口之后才把文字交回来；代际对不上，那些文字在入队后执行时被丢掉，而不会
/// 插进用户此刻正在看的那个窗口。
fn end_session() -> u64 {
    // 未完成的预上屏先提交，再结束会话。
    //
    // 换焦点时输入法手里可能还压着一段正在组字的拼音。直接丢掉它，用户已经打出来的
    // 那几个字母就凭空消失了；提交之后它作为正文留在旧窗口里，这才是他看到的。
    //
    // 提交带着换代之后的代号入队，并且明确指定旧窗口。
    //
    // 带着旧代号入队会被执行时当成过期输入丢掉——换代发生在这次调用里，队列是在
    // 下一拍取的，那时代号已经变了。带新代号则不会，而窗口是条目自己指定的，所以
    // 文字仍然落在它该去的那个窗口里。
    let composing = std::mem::take(&mut *PREVIEW.lock().unwrap());
    let previous_owner = owner();
    *SESSION.lock().unwrap() = ImeSession::Idle;
    let generation = super::input_queue::next_generation();
    if let Some(owner) = previous_owner
        && !composing.is_empty()
    {
        super::input_queue::submit(
            owner.clone(),
            generation,
            super::input_queue::Input::ImeFor {
                window_id: owner,
                command: ImeCommand::Commit(composing),
            },
        );
    }
    generation
}

/// Most UTF-16 units one notification may carry, and therefore the width of the
/// window the platform reads around the caret. The input method replaces its text
/// with whatever it is given and rejects anything longer, so sending the whole
/// document silently disabled composition in every larger file.
pub(crate) const IME_TEXT_LIMIT: usize = 8192;

/// 把焦点编辑器光标两侧的文本、光标与选区推给输入法。
///
/// 三个量必须同源同刻：分开读会让输入法拿到的文本与它的索引对不上，联想与候选词就会
/// 选错位置。所以这里一次写入快照，再按同一份数据发选区通知。
///
/// 索引全部是 UTF-16，坐标基于 `left + right`。
pub(crate) fn update_context(
    left: String,
    right: String,
    cursor_index: i32,
    anchor_index: i32,
    cursor: (f64, f64, f64, f64),
) {
    {
        let around = AROUND_CURSOR.lock().unwrap();
        if let Some(around) = around.as_ref() {
            if around.left == left
                && around.right == right
                && around.cursor_index == cursor_index
                && around.anchor_index == anchor_index
                && around.cursor == cursor
            {
                return;
            }
        }
    }
    let proxy = PROXY.load(Ordering::Relaxed) as *mut c_void;
    if proxy.is_null() {
        return;
    }
    let mut surrounding: Vec<u16> = left.encode_utf16().chain(right.encode_utf16()).collect();
    let length = surrounding.len();
    let start = cursor_index.min(anchor_index).max(0) as usize;
    let end = cursor_index.max(anchor_index).max(0) as usize;
    let mut accepted = false;
    unsafe {
        if let Some(notify) = NOTIFY_SELECTION.get() {
            // 空文本同样会被拒，所以那种情况只发光标位置。
            if length > 0 {
                let code = notify(
                    proxy,
                    surrounding.as_mut_ptr(),
                    length,
                    start as i32,
                    end as i32,
                );
                accepted = code == 0;
                if !accepted {
                    log_notify_failure(code, length, start, 0);
                }
            }
        }
        if let (Some(create), Some(notify)) = (CURSOR_CREATE.get(), NOTIFY_CURSOR.get()) {
            let info = create(cursor.0, cursor.1, cursor.2, cursor.3);
            if !info.is_null() {
                notify(proxy, info);
            }
        }
    }
    // 只在输入法收下之后才记录：先记会让一次被拒的通知永远不再重试，编辑器的想法
    // 与输入法知道的东西从此对不上。
    if length == 0 || accepted {
        *AROUND_CURSOR.lock().unwrap() = Some(TextAroundCursor {
            left,
            right,
            cursor_index,
            anchor_index,
            cursor,
        });
    }
}

/// Report a rejected notification without letting a repeating failure flood the
/// log, which is what an unchanged refusal on every frame would do.
fn log_notify_failure(code: i32, length: usize, caret: usize, window_start: usize) {
    static LAST_CODE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    if LAST_CODE.swap(code, Ordering::Relaxed) == code {
        return;
    }
    crate::log_line(&format!(
        "input method rejected the context update: code={code} length={length} caret={caret} window_start={window_start}"
    ));
}

pub fn commit_text(text: &str) {
    push(ImeCommand::Commit(text.to_string()));
}

pub fn delete_backward(length: usize) {
    push(ImeCommand::Backspace(length.max(1)));
}

pub fn delete_forward(length: usize) {
    push(ImeCommand::DeleteForward(length.max(1)));
}

pub fn preview_text(text: &str) {
    push(ImeCommand::Preview {
        text: text.to_string(),
        start: -1,
        end: -1,
    });
}

pub fn finish_preview() {
    push(ImeCommand::ClearPreview);
}
