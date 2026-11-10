//! 物理按键通道。
//!
//! ArkUI 把一个按键分发三次，任一环消费就跳过后续：先给应用（`onKeyPreIme`），再给
//! 输入法，最后再给应用（`onKeyEvent`）。
//!
//! 第一次分发必须在输入法看到按键之前定下归属，原因是数字键：非组字状态下按数字，
//! 输入法会把按下与抬起都取走，既不回调文本也不留第三次分发的事件，事后没有可以补
//! 救的东西。判定依据是数字在非组字时属于普通文本键，在组字时属于候选词控制键，而
//! 组字与否由输入法的真实回调决定，不靠推断。
//!
//! 第三次分发只说明输入法没有消费这个按键，转给 GPUI 即可。

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};

use super::{input_queue, vk};

/// 修饰键的状态位。
const CONTROL: u8 = 1 << 0;
const ALT: u8 = 1 << 1;
const SHIFT: u8 = 1 << 2;
const PLATFORM: u8 = 1 << 3;

/// 键盘修饰键的状态。
///
/// 按键事件到达的是 ArkUI 线程，窗口在平台线程上分派，所以这里是进程级共享的状态：
/// 任意一侧改成线程局部，另一侧读到的就是自己的默认值。
static MODIFIERS: AtomicU8 = AtomicU8::new(0);

thread_local! {
    /// 被应用截走的键码。
    ///
    /// 一个键的按下归了应用，它的抬起也必须归应用：只放抬起过去，输入法会收到半个它
    /// 从没见过的按键周期。
    static CAPTURED: RefCell<HashSet<i32>> = RefCell::new(HashSet::new());
    /// 已经交给 GPUI 的按下，用来判断一次抬起该不该转发。
    static DELIVERED: RefCell<HashSet<i32>> = RefCell::new(HashSet::new());
}

/// 当前的修饰键状态。
pub(crate) fn modifiers() -> crate::Modifiers {
    let bits = MODIFIERS.load(Ordering::SeqCst);
    crate::Modifiers {
        control: bits & CONTROL != 0,
        alt: bits & ALT != 0,
        shift: bits & SHIFT != 0,
        platform: bits & PLATFORM != 0,
        // 这个平台没有把功能键当成修饰键上报。
        function: false,
    }
}

/// 丢掉累积的修饰键状态。
///
/// 焦点离开之后，按下的修饰键不会再有抬起事件送达，状态卡在按下会让此后的输入全部
/// 被当成快捷键。
pub(crate) fn forget() {
    CAPTURED.with(|captured| captured.borrow_mut().clear());
    DELIVERED.with(|delivered| delivered.borrow_mut().clear());
    if MODIFIERS.swap(0, Ordering::SeqCst) != 0 {
        vk::log("[gpui_ohos] modifiers reset after focus loss");
    }
}

fn is_modifier_key(code: i32) -> bool {
    matches!(code, 2072 | 2073 | 2047 | 2048 | 2045 | 2046 | 2076 | 2077)
}

fn update_modifiers(code: i32, down: bool) -> crate::Modifiers {
    let bit = match code {
        2072 | 2073 => CONTROL,
        2047 | 2048 => SHIFT,
        2045 | 2046 => ALT,
        2076 | 2077 => PLATFORM,
        _ => return modifiers(),
    };
    if down {
        MODIFIERS.fetch_or(bit, Ordering::SeqCst);
    } else {
        MODIFIERS.fetch_and(!bit, Ordering::SeqCst);
    }
    modifiers()
}

/// 第一次分发。返回值表示这次事件是否被应用截走。
///
/// 只有两类键在这里截走：修饰键（转发成状态变更后放行，输入法要靠它们识别自己的切换
/// 组合）与带 Ctrl/Alt/Meta 的快捷键。其余全部放行，输入法不要的会从第三次分发回来。
pub(crate) fn pre_ime(
    window_id: &str,
    action: i32,
    code: i32,
    unicode: i32,
    generation: u64,
) -> bool {
    let down = action == 0;
    let modifiers = update_modifiers(code, down);
    // 取消组字的键走输入法，取消之后它不再欠着答复。
    if down && is_cancel_key(code) && is_composing() {
        note_ime_responded();
    }
    if is_modifier_key(code) {
        input_queue::submit(
            window_id,
            generation,
            input_queue::Input::Modifiers {
                window_id: window_id.to_string(),
            },
        );
        return false;
    }
    // 系统的输入法切换：这一组归系统，应用两条路都不走。
    if modifiers.control && is_space(code) {
        return false;
    }
    // 组字中的数字属于候选词控制键，必须留给输入法。这个判断排在数字判断之前，
    // 否则中文状态下按数字会被应用插进正文。
    let composing = super::inputmethod::is_composing();
    let captured = CAPTURED.with(|captured| {
        let mut captured = captured.borrow_mut();
        if captured.contains(&code) {
            if !down {
                captured.remove(&code);
            }
            true
        } else if down && (modifiers.control || modifiers.alt || modifiers.platform) {
            captured.insert(code);
            true
        } else if down && !composing && is_decimal_digit(code) {
            // 非组字数字由应用接管。这一路之后事件不再进入输入法，也就不可能重复。
            captured.insert(code);
            true
        } else {
            if down && is_composable_key(code) {
                // 放给输入法了。它要么交回文本，要么把这次按键留在自己那里继续组字；
                // 两种结果下面的提交回调都会告诉我们。
                note_passed_to_ime(code);
            }
            false
        }
    });
    if captured {
        // 快捷键与命令键的字符不补投：它们本来就该由绑定消费。数字则相反，输入法
        // 不会交回它们的文本，未命中绑定时必须补一次。
        let text_fallback =
            !modifiers.control && !modifiers.alt && !modifiers.platform && is_decimal_digit(code);
        input_queue::submit(
            window_id,
            generation,
            input_queue::Input::Key {
                window_id: window_id.to_string(),
                down,
                code,
                modifiers,
                text_fallback,
                typed: typed_character(unicode),
            },
        );
    }
    captured
}

fn is_space(code: i32) -> bool {
    code == 2050
}

/// 事件自己带来的字符。
///
/// 表里存的是按键在无修饰状态下的字符，Shift 会把数字变成括号一类的符号，所以有
/// 事件的字符时以它为准。
fn typed_character(unicode: i32) -> Option<char> {
    u32::try_from(unicode)
        .ok()
        .filter(|value| *value > 0)
        .and_then(char::from_u32)
        .filter(|character| !character.is_control())
}

/// 输入法收走、还没交回文本的那个键。零表示没有。
///
/// 组字状态没有查询接口：预上屏那条路要输入法调用 `SetPreviewText`，而这条输入法
/// 直接提交，从不调用。能观测到的只有它按键的去向——收走的按下不会回到第三次分发，
/// 交回的文本走提交回调。把这两件事合起来，就是「输入法欠着一个键的答复」：它收了键
/// 却还没给出文本，说明它正在组字。
static EXPECTING: AtomicI32 = AtomicI32::new(0);

/// 记下这个键交给了输入法，等它的答复。
fn note_passed_to_ime(code: i32) {
    EXPECTING.store(code, Ordering::SeqCst);
}

/// 输入法给出了答复：交回文本，或者执行了编辑动作。
pub(crate) fn note_ime_responded() {
    EXPECTING.store(0, Ordering::SeqCst);
}

/// 输入法是否欠着一个键的答复，也就是正在组字。
pub(crate) fn is_composing() -> bool {
    EXPECTING.load(Ordering::SeqCst) != 0
}

/// 会走到输入法那里产生文字或组字的键。
fn is_composable_key(code: i32) -> bool {
    (2017..=2042).contains(&code) || code == 2050
}

/// 取消组字的那一个键。
fn is_cancel_key(code: i32) -> bool {
    code == 2071
}

/// 十进制数字键，主键盘与小键盘都算。
fn is_decimal_digit(code: i32) -> bool {
    (2000..=2009).contains(&code) || (2103..=2112).contains(&code)
}

/// 第三次分发。收到的键直接交给 GPUI。
///
/// 不判断它是命令键还是字符键，也不判断输入法是否在组字：组字中的键根本不会到这儿。
/// 抬起只在对应的按下曾经交给过 GPUI 时才转发，孤立的抬起丢掉——它可能来自一次按下
/// 被输入法取走的按键，据此执行任何动作都会重复。
pub(crate) fn post_ime(window_id: &str, action: i32, code: i32, generation: u64) {
    let down = action == 0;
    let modifiers = update_modifiers(code, down);
    if down {
        DELIVERED.with(|delivered| delivered.borrow_mut().insert(code));
    } else {
        let paired = DELIVERED.with(|delivered| delivered.borrow_mut().remove(&code));
        if !paired {
            vk::log(&format!(
                "[gpui_ohos] orphan key release for code={code}, dropped"
            ));
            return;
        }
    }
    input_queue::submit(
        window_id,
        generation,
        input_queue::Input::Key {
            window_id: window_id.to_string(),
            down,
            code,
            modifiers,
            // 输入法没有消费这个键，说明它不打算为此交回文本。会话不在时这是唯一的
            // 文本来源；会话在时留给 InputText，否则字母会被插两次。
            text_fallback: !super::inputmethod::is_attached(),
            typed: None,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 修饰键的键码。判错会让它们走进按键分派，编辑器于是收到一个没有字符的 Ctrl。
    #[test]
    fn modifier_keys_are_recognised() {
        for code in [2072, 2073, 2047, 2048, 2045, 2046, 2076, 2077] {
            assert!(is_modifier_key(code), "modifier {code}");
        }
        assert!(!is_modifier_key(2017), "a letter is not a modifier");
        assert!(!is_modifier_key(2012), "an arrow is not a modifier");
    }

    /// 数字的范围。多算会连小键盘的运算符一起接管，少算会让那些数字消失。
    #[test]
    fn decimal_digits_exclude_numpad_operators() {
        for code in 2000..=2009 {
            assert!(is_decimal_digit(code), "main row {code}");
        }
        for code in 2103..=2112 {
            assert!(is_decimal_digit(code), "numpad {code}");
        }
        for code in [2113, 2114, 2115, 2116] {
            assert!(!is_decimal_digit(code), "numpad operator {code}");
        }
        assert!(!is_decimal_digit(2017), "a letter is not a digit");
    }

    /// 组字状态跟着输入法的答复走。收了键不答复就是组字中，答复了就退出。
    #[test]
    fn composition_follows_the_answer() {
        note_ime_responded();
        assert!(!is_composing());
        note_passed_to_ime(2017);
        assert!(
            is_composing(),
            "a key held by the input method means composing"
        );
        note_ime_responded();
        assert!(!is_composing(), "an answer ends the composition");
    }

    /// 会进入组字的键。数字不在其中：它们在非组字时归应用。
    #[test]
    fn composable_keys_cover_letters_and_space() {
        assert!(is_composable_key(2017), "a");
        assert!(is_composable_key(2042), "z");
        assert!(is_composable_key(2050), "space");
        assert!(!is_composable_key(2000), "digit zero");
        assert!(!is_composable_key(2054), "enter");
    }
}
