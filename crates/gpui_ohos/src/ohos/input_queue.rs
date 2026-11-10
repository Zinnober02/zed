//! 有序输入队列：三条输入路径在这里汇合成一条，由平台线程逐条执行。
//!
//! 按键来自 ArkUI 线程，输入法回调来自输入法线程，文本提交来自它们两侧。它们最终都
//! 作用到同一份文档，所以「谁先谁后」必须是入口收到它们的顺序，而不是各自由一个队列
//! 在自己的时机取走。这里按入口顺序线性化，此后不再发生二次乱序。
//!
//! 统一排序，不统一类型：每条信封保留自己的语义，执行时各自走原本的入口。

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// 一条排队中的输入。
///
/// `window_id` 与 `generation` 一起决定它还有没有效：焦点换了窗口或者输入法重新绑定
/// 之后，旧会话排进来的那些必须丢掉，否则文字会插进用户已经离开的那个窗口。
pub(crate) enum Input {
    /// 一次按键，交给 GPUI 的按键分派。
    ///
    /// 修饰键随它一起入队，不在执行时现读：排队期间用户可能已经松开或按下别的修饰键，
    /// 执行时现读到的就不一定还是这次按键发生时的状态。
    Key {
        window_id: String,
        down: bool,
        code: i32,
        modifiers: crate::Modifiers,
        /// 没有命中绑定、也没有监听器要它时，是否把这个键的字符补投成文本。
        ///
        /// 打开这一项的是应用接管的数字键：输入法把它们取走却不交回文本，只能由应用
        /// 自己补。字母不开这一项，它们的文本由输入法的提交回调负责。
        text_fallback: bool,
        /// 事件自己带来的字符，用它代替映射表里的默认字符。
        typed: Option<char>,
    },
    /// 一段文字，进窗口的输入处理器。按键打出的字符与输入法提交的文字都是这一种。
    Text { window_id: String, text: String },
    /// 修饰键状态变了。
    Modifiers { window_id: String },
    /// 输入法的一次编辑指令。
    ///
    /// 它不伪装成按键重新进按键路由，也不直接改文档：排在它前面的输入先执行完，
    /// 排在它后面的等它执行完。
    Ime {
        command: super::inputmethod::ImeCommand,
    },
    /// 输入法指令，明确指定交给哪个窗口。
    ///
    /// 用它的是会话结束时对旧窗口的补交：那时焦点已经换到别处，按「当前焦点」去找
    /// 窗口会把文字插进用户刚切过去的那个。
    ImeFor {
        window_id: String,
        command: super::inputmethod::ImeCommand,
    },
}

/// 一条信封：输入内容加上它来自哪次会话。
pub(crate) struct Envelope {
    /// 排查用的序号。它不参与排序，排序由队列本身保证。
    pub sequence: u64,
    pub generation: u64,
    pub input: Input,
}

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// 输入法会话的代数。
///
/// 焦点换窗口、重新绑定输入法时加一。排队中的输入带着它进队列时的那一代，执行时与
/// 当前代对不上就丢掉——那些是旧会话发出的，落到新窗口上会把文字插进用户已经离开的
/// 地方。
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// 当前这一代。
pub(crate) fn generation() -> u64 {
    GENERATION.load(Ordering::SeqCst)
}

/// 换一代，返回新的那一代。
pub(crate) fn next_generation() -> u64 {
    GENERATION.fetch_add(1, Ordering::SeqCst) + 1
}

/// 从别的线程投进来的那些，等平台线程来取。
static PENDING: Mutex<VecDeque<Envelope>> = Mutex::new(VecDeque::new());

/// 入口收到一条输入时调它。调用方给出它认为这条属于哪个窗口、哪一代会话。
///
/// 这里不判有效性：调用点各自知道它手里那条是不是已经过时，把判断放在一处只会让每
/// 个调用点都要再想一遍顺序。
pub(crate) fn submit(_window: impl Into<String>, generation: u64, input: Input) {
    let envelope = Envelope {
        sequence: SEQUENCE.fetch_add(1, Ordering::Relaxed),
        generation,
        input,
    };
    PENDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push_back(envelope);
}

/// 取走这一拍该执行的全部输入，按入口顺序。
pub(crate) fn drain() -> Vec<Envelope> {
    PENDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .drain(..)
        .collect()
}
