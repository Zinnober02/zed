//! NAPI 的短名字：值的构造与读取、JavaScript 句柄的建立与释放，以及调页面回调的唯一入口。
//!
//! 平台 API 的失败判定都收在这里：造一个值失败就地终止，调页面失败记一行日志并交回
//! None，调用点不再逐处判 napi_status。
//!
//! call_js 是这条边界上调页面的唯一入口，也是 `check-napi-argv.py` 的 R3 查的那一处：
//! 交给引擎的个数与那批值是同一个切片，"声明几个槽、告诉引擎几个"这种漂移因此不存在。
//! 读回调参数的另一半在 glue.rs 的 dispatch 里，R2 查那一处。两处都在被扫描的 .rs 里，
//! 规则的对象因此不会随语言一起消失。

use std::ffi::CString;
use std::os::raw::{c_int, c_void};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::napi::fatal;
use crate::napi::ffi::{self, Env, ValueRaw};
use crate::napi::log;

/// 一帧里能把这一行写满才算异常；限频是为了让坏掉的队列不把日志冲干净。
const CALL_FAILURE_WINDOW: Duration = Duration::from_millis(5000);

/// 这一层拥有的唯一状态：调页面失败时的日志限频。
struct Calls {
    failure: RateLimit,
}

static CALLS: Calls = Calls {
    failure: RateLimit::new(CALL_FAILURE_WINDOW),
};

/// 一个时间窗口内最多放行一次。
///
/// 三个用限频的地方（调页面失败、宿主失败、拖动日志）共用这一份实现：它们要的都是
/// "同一个窗口里只放一条"，各自写一遍只会让窗口长度在那几处漂移。
pub struct RateLimit {
    window: Duration,
    last: Mutex<Option<Instant>>,
}

impl RateLimit {
    pub const fn new(window: Duration) -> RateLimit {
        RateLimit {
            window,
            last: Mutex::new(None),
        }
    }

    pub fn allow(&self) -> bool {
        let now = Instant::now();
        // 锁里只有一次比较与一次写入，没有会 panic 的代码；真出现了也要继续跑，而不是把
        // 一行日志变成一次进程终止。
        let mut last = self
            .last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match *last {
            Some(previous) if now.duration_since(previous) < self.window => false,
            _ => {
                *last = Some(now);
                true
            }
        }
    }
}

// ---- 值的构造与读取 ------------------------------------------------------------

/// 引擎拒绝造一个值。调用方没有替代值可用，也没有可修的余地，就此终止进程。
fn terminate(what: &str) -> ! {
    fatal::stop(
        fatal::Where::Glue,
        &format!("the engine refused to build {what}"),
    )
}

/// 造一个 JavaScript 数字。
pub fn int32(env: Env, value: i32) -> ValueRaw {
    let mut out: ValueRaw = std::ptr::null_mut();
    // SAFETY: env 由调用方给出，out 是本地的一块。
    if unsafe { ffi::napi_create_int32(env, value, &mut out) } != ffi::NAPI_OK {
        terminate("a number");
    }
    out
}

/// 造一个 JavaScript 字符串。长度显式给出，所以文本里的 NUL 原样带过去。
pub fn string(env: Env, text: &[u8]) -> ValueRaw {
    let mut out: ValueRaw = std::ptr::null_mut();
    // SAFETY: 指针与长度都取自这个切片，调用期间它一直活着。
    if unsafe { ffi::napi_create_string_utf8(env, text.as_ptr().cast(), text.len(), &mut out) }
        != ffi::NAPI_OK
    {
        terminate("a string");
    }
    out
}

/// 一个值的 napi_valuetype。引擎读不出来时给 -1，与任何一个取值都不相等。
pub fn value_type(env: Env, value: ValueRaw) -> i32 {
    let mut kind: c_int = -1;
    // SAFETY: env 与 value 由调用方给出，kind 是本地的一块。
    if unsafe { ffi::napi_typeof(env, value, &mut kind) } != ffi::NAPI_OK {
        return -1;
    }
    kind
}

/// 读出一个值的文本；不是文本或读不出来时给 None。
pub fn get_string(env: Env, value: ValueRaw) -> Option<Vec<u8>> {
    if value_type(env, value) != ffi::NAPI_STRING {
        return None;
    }
    let mut length: usize = 0;
    // SAFETY: 先只问长度，缓冲区给空指针。
    if unsafe { ffi::napi_get_value_string_utf8(env, value, std::ptr::null_mut(), 0, &mut length) }
        != ffi::NAPI_OK
    {
        return None;
    }
    // 引擎按这个长度写 length 个字节再加终止符，缓冲区因此要留出终止符那一格。
    let mut buffer = vec![0u8; length + 1];
    let mut copied: usize = 0;
    // SAFETY: buffer 有 length + 1 个字节，正好装下引擎要写的那些与终止符。
    let read = unsafe {
        ffi::napi_get_value_string_utf8(
            env,
            value,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut copied,
        )
    };
    if read != ffi::NAPI_OK {
        return None;
    }
    buffer.truncate(copied);
    Some(buffer)
}

// ---- 调页面 --------------------------------------------------------------------

/// 调用一个页面回调；参数个数就是这份切片的长度。
///
/// op 只在失败日志里给这次调用一个名字，JavaScript 看不到它。环境或页面回调缺失时给
/// None 且不记日志：那两个条件调用点在更早的地方就已经知道。
pub fn call_js(env: Env, page: ValueRaw, args: &[ValueRaw], op: i32) -> Option<ValueRaw> {
    if env.is_null() || page.is_null() {
        return None;
    }
    let mut global: ValueRaw = std::ptr::null_mut();
    // SAFETY: env 由调用方给出，global 是本地的一块。
    if unsafe { ffi::napi_get_global(env, &mut global) } != ffi::NAPI_OK || global.is_null() {
        if CALLS.failure.allow() {
            log::warn(
                log::Component::Glue,
                &format!("op={op}: no global object to call the page from"),
            );
        }
        return None;
    }
    let mut result: ValueRaw = std::ptr::null_mut();
    // SAFETY: 指针与长度都取自 args 这一个切片，调用期间它一直活着。
    let status = unsafe {
        ffi::napi_call_function(env, global, page, args.len(), args.as_ptr(), &mut result)
    };
    if status != ffi::NAPI_OK {
        if CALLS.failure.allow() {
            log::warn(
                log::Component::Glue,
                &format!("op={op}: callback was not delivered (status {status})"),
            );
        }
        return None;
    }
    Some(result)
}

// ---- JavaScript 句柄 -----------------------------------------------------------
//
// 引用、线程安全队列与 deferred 各有一个类型，构造失败给 None。句柄的释放写在各自的
// Drop 里，只有 deferred 例外：结算与丢弃是两件事，它的结算取走 self。

/// 页面交来的那个回调函数的一份引用。
///
/// 引擎的四种句柄（引用、线程安全队列、deferred、值）都是 `*mut c_void`，在类型上毫无
/// 区别。各自包一层之后，混用其中两个是编译错误，而不是运行时的一次越界。
///
/// 环境随句柄一起存：释放与结算都要它在场，而句柄本来就只属于一个环境。
pub struct Reference {
    env: Env,
    raw: *mut c_void,
}

impl Reference {
    /// 给一个值建一份引用，计数为 1。
    pub fn create(env: Env, value: ValueRaw) -> Option<Reference> {
        let mut raw: *mut c_void = std::ptr::null_mut();
        // SAFETY: env 与 value 由调用方给出，raw 是本地的一块。
        if unsafe { ffi::napi_create_reference(env, value, 1, &mut raw) } != ffi::NAPI_OK {
            return None;
        }
        Some(Reference { env, raw })
    }
}

impl Drop for Reference {
    fn drop(&mut self) {
        // SAFETY: 句柄由 create 交出，只在这一处释放。
        unsafe { ffi::napi_delete_reference(self.env, self.raw) };
    }
}

// 引擎的句柄随记录在窗口之间交接，而记录本身住在 Mutex 里；句柄只在那把锁的保护下
// 使用，所以跨线程传递是安全的。
unsafe impl Send for Reference {}

/// 一条线程安全队列：别的线程把载荷投进来，引擎在页面自己的线程上执行回调。
///
/// 队列自带一份对 page 的引用：最后一个队列释放之前，页面回调不会被回收。
pub struct Queue {
    raw: *mut c_void,
}

impl Queue {
    /// 建一条队列。名字只为引擎的调试输出服务。
    pub fn create(
        env: Env,
        page: ValueRaw,
        name: &[u8],
        callback: ffi::ThreadsafeCallback,
    ) -> Option<Queue> {
        let queue_name = CString::new(name).ok()?;
        let mut name_value: ValueRaw = std::ptr::null_mut();
        // SAFETY: 名字是本进程里刚建好的 C 字符串，调用期间一直活着。
        if unsafe {
            ffi::napi_create_string_utf8(env, queue_name.as_ptr(), usize::MAX, &mut name_value)
        } != ffi::NAPI_OK
        {
            return None;
        }
        let mut raw: *mut c_void = std::ptr::null_mut();
        // SAFETY: initial_thread_count 是 1，释放一次就关掉这条队列。
        let status = unsafe {
            ffi::napi_create_threadsafe_function(
                env,
                page,
                std::ptr::null_mut(),
                name_value,
                0,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                callback as *mut c_void,
                &mut raw,
            )
        };
        if status != ffi::NAPI_OK {
            return None;
        }
        Some(Queue { raw })
    }

    /// 投递一份载荷。成功之后队列拥有它，失败时仍归调用方。
    pub fn post(&self, payload: *mut c_void) -> bool {
        if payload.is_null() {
            return false;
        }
        // SAFETY: 载荷的所有权随这次投递交给队列。
        let status = unsafe {
            ffi::napi_call_threadsafe_function(self.raw, payload, ffi::NAPI_TSFN_NONBLOCKING)
        };
        status == ffi::NAPI_OK
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        // SAFETY: 句柄由 create 交出，只在这一处释放。
        unsafe { ffi::napi_release_threadsafe_function(self.raw, ffi::NAPI_TSFN_RELEASE) };
    }
}

// SAFETY: 见 Reference。这条队列自己就是跨线程投递的入口。
unsafe impl Send for Queue {}

/// 一个永远不会被调用的 JavaScript 函数，给关窗答复那条队列围着：队列的回调顶替它。
pub fn unused_function(env: Env) -> Option<ValueRaw> {
    let mut function: ValueRaw = std::ptr::null_mut();
    // SAFETY: env 由调用方给出，function 是本地的一块。
    if unsafe {
        ffi::napi_create_function(
            env,
            c"gpuiCloseAnswer".as_ptr(),
            usize::MAX,
            Some(unused_close_answer),
            std::ptr::null_mut(),
            &mut function,
        )
    } != ffi::NAPI_OK
    {
        return None;
    }
    Some(function)
}

/// 那个函数本身：引擎永远不会执行它。
unsafe extern "C" fn unused_close_answer(_env: Env, _info: ffi::CallbackInfo) -> ValueRaw {
    std::ptr::null_mut()
}

/// 一个 promise 的结算端。
///
/// 它不实现 `Drop`：结算与丢弃是两件事，而"没有结算就丢掉"在引擎那边是一次泄漏。
/// 谁建它谁负责用一个值结算，这一点由类型名与本模块只有一条构造路径共同保证。
pub struct Deferred {
    env: Env,
    raw: *mut c_void,
}

impl Deferred {
    /// 用布尔值结算。只 resolve，从不 reject：拒绝会给页面抛一个它没有处理的异常。
    pub fn resolve_boolean(self, value: bool) -> bool {
        let mut boolean: ValueRaw = std::ptr::null_mut();
        // SAFETY: env 由调用方给出，boolean 是本地的一块。
        if unsafe { ffi::napi_get_boolean(self.env, value, &mut boolean) } != ffi::NAPI_OK {
            return false;
        }
        // SAFETY: 句柄来自下面那条构造路径，只结算一次（self 已经被取走）。
        let status = unsafe { ffi::napi_resolve_deferred(self.env, self.raw, boolean) };
        status == ffi::NAPI_OK
    }
}

// SAFETY: 结算端随 CloseAnswer 穿过线程安全队列，在页面自己的线程上结算。它成立的依据
// 是引擎允许在创建它的那条线程上结算，与包着它的那把锁无关——与 Reference 不是同一条理由。
unsafe impl Send for Deferred {}

/// 建一对 promise 与它的结算端。
pub fn promise_create(env: Env) -> Option<(Deferred, ValueRaw)> {
    let mut deferred: *mut c_void = std::ptr::null_mut();
    let mut promise: ValueRaw = std::ptr::null_mut();
    // SAFETY: env 由调用方给出，两格是本地的一块。
    if unsafe { ffi::napi_create_promise(env, &mut deferred, &mut promise) } != ffi::NAPI_OK {
        return None;
    }
    Some((Deferred { env, raw: deferred }, promise))
}
