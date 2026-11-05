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

use crate::napi::ffi::{self, Env, ValueRaw};
use crate::napi::log;

/// 一帧里能把这一行写满才算异常；限频是为了让坏掉的队列不把日志冲干净。
const CALL_FAILURE_WINDOW: Duration = Duration::from_millis(5000);
static CALL_FAILURE: RateLimit = RateLimit::new(CALL_FAILURE_WINDOW);

/// 一个时间窗口内最多放行一次。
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
    log::error(log::GLUE, &format!("the engine refused to build {what}"));
    std::process::abort()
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
        if CALL_FAILURE.allow() {
            log::warn(
                log::GLUE,
                &format!("op={op}: no global object to call the page from"),
            );
        }
        return None;
    }
    let mut result: ValueRaw = std::ptr::null_mut();
    // SAFETY: 指针与长度都取自 args 这一个切片，调用期间它一直活着。
    let status = unsafe {
        ffi::napi_call_function(
            env,
            global,
            page,
            args.len(),
            args.as_ptr(),
            &mut result,
        )
    };
    if status != ffi::NAPI_OK {
        if CALL_FAILURE.allow() {
            log::warn(
                log::GLUE,
                &format!("op={op}: callback was not delivered (status {status})"),
            );
        }
        return None;
    }
    Some(result)
}

// ---- JavaScript 句柄 -----------------------------------------------------------
//
// 引用、线程安全队列、promise 与 deferred 这四格在 host_bridge 的记录里都是不透明指针：
// 这一侧造、这一侧释放，那个模块只管转手。失败一律给空指针或 false，由调用点决定是
// 记一行日志继续跑还是按没建成处理。

/// 建一个引用，计数为 1。失败时给空指针。
pub fn ref_create(env: Env, value: ValueRaw) -> *mut c_void {
    let mut reference: *mut c_void = std::ptr::null_mut();
    // SAFETY: env 与 value 由调用方给出，reference 是本地的一块。
    if unsafe { ffi::napi_create_reference(env, value, 1, &mut reference) } != ffi::NAPI_OK {
        return std::ptr::null_mut();
    }
    reference
}

/// 释放一个引用。删除引用要给出它所属的环境。
pub fn ref_free(env: Env, reference: *mut c_void) {
    if env.is_null() || reference.is_null() {
        return;
    }
    // SAFETY: 引用由这条记录的拥有者给出，只释放一次。
    unsafe { ffi::napi_delete_reference(env, reference) };
}

/// 建一条线程安全队列。名字是 C 字符串，callback 由引擎在这个环境的线程上执行。
///
/// 队列自带一份对 page 的引用：最后一个队列释放之前，页面回调不会被回收。
pub fn queue_create(
    env: Env,
    page: ValueRaw,
    name: &[u8],
    callback: ffi::ThreadsafeCallback,
) -> *mut c_void {
    let Ok(queue_name) = CString::new(name) else {
        return std::ptr::null_mut();
    };
    let mut name_value: ValueRaw = std::ptr::null_mut();
    // SAFETY: 名字是本进程里刚建好的 C 字符串，调用期间一直活着。
    if unsafe {
        ffi::napi_create_string_utf8(
            env,
            queue_name.as_ptr(),
            usize::MAX,
            &mut name_value,
        )
    } != ffi::NAPI_OK
    {
        return std::ptr::null_mut();
    }
    let mut queue: *mut c_void = std::ptr::null_mut();
    // SAFETY: 队列名是随便起的，它只为引擎的调试输出服务；initial_thread_count 是 1，
    // 释放一次就关掉这条队列。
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
            &mut queue,
        )
    };
    if status != ffi::NAPI_OK {
        return std::ptr::null_mut();
    }
    queue
}

/// 释放一条队列。
pub fn queue_free(queue: *mut c_void) {
    if queue.is_null() {
        return;
    }
    // SAFETY: 队列由这条记录的拥有者给出，只释放一次。
    unsafe { ffi::napi_release_threadsafe_function(queue, ffi::NAPI_TSFN_RELEASE) };
}

/// 投递一份载荷。成功之后队列拥有它，失败时仍归调用方。
pub fn queue_post(queue: *mut c_void, payload: *mut c_void) -> bool {
    if queue.is_null() || payload.is_null() {
        return false;
    }
    // SAFETY: 队列由调用方给出，载荷的所有权随这次投递交给它。
    let status = unsafe {
        ffi::napi_call_threadsafe_function(queue, payload, ffi::NAPI_TSFN_NONBLOCKING)
    };
    status == ffi::NAPI_OK
}

/// 一个永远不会被调用的 JavaScript 函数，给关窗答复那条队列围着：队列的回调顶替它。
pub fn unused_function(env: Env) -> ValueRaw {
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
        return std::ptr::null_mut();
    }
    function
}

/// 那个函数本身：引擎永远不会执行它。
unsafe extern "C" fn unused_close_answer(_env: Env, _info: ffi::CallbackInfo) -> ValueRaw {
    std::ptr::null_mut()
}

/// 建一对 promise 与 deferred。失败时两格都不写。
pub fn promise_create(env: Env, deferred: *mut *mut c_void, promise: *mut *mut c_void) -> bool {
    if deferred.is_null() || promise.is_null() {
        return false;
    }
    let mut out_deferred: *mut c_void = std::ptr::null_mut();
    let mut out_promise: ValueRaw = std::ptr::null_mut();
    // SAFETY: env 由调用方给出，两格是它自己那两个指针。
    if unsafe { ffi::napi_create_promise(env, &mut out_deferred, &mut out_promise) } != ffi::NAPI_OK
    {
        return false;
    }
    // SAFETY: 调用方保证两个指针都指向可写的一格。
    unsafe {
        *deferred = out_deferred;
        *promise = out_promise;
    }
    true
}

/// 用布尔值结算一个 deferred。只 resolve，从不 reject。
pub fn resolve_boolean(env: Env, deferred: *mut c_void, value: bool) -> bool {
    if env.is_null() || deferred.is_null() {
        return false;
    }
    let mut boolean: ValueRaw = std::ptr::null_mut();
    // SAFETY: env 由调用方给出，boolean 是本地的一块。
    if unsafe { ffi::napi_get_boolean(env, value, &mut boolean) } != ffi::NAPI_OK {
        return false;
    }
    // SAFETY: deferred 由调用方给出，只结算一次。
    let status = unsafe { ffi::napi_resolve_deferred(env, deferred, boolean) };
    status == ffi::NAPI_OK
}
