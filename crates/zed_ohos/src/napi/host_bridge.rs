//! 宿主桥：后端从这里调回 ArkTS，做窗口管理、选择器、光标、生命周期这些操作。
//!
//! 每个窗口一条记录：它自己的环境、它持有的页面回调，以及三条线程安全队列（窗口操作、
//! 查询、关窗答复）。记录不能是全局一份，因为每个 ability 实例有自己的 JavaScript 上下文。
//! 平台线程也不能直接调页面：napi_call_function 只在同一条线程上成立，所以窗口操作经线程
//! 安全队列投递。判定（retired）与投递处在记录自己那把锁的同一段临界区里，一条命令因此
//! 不可能被投进一条已经释放的队列。

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use crate::napi::backend::{self, HostOps};
use crate::napi::ffi::ValueRaw;
use crate::napi::wrap::RateLimit;
use crate::napi::{log, protocol, surface, wrap};

// ---- 队列里的载荷 --------------------------------------------------------------

/// 一个排队中的窗口操作：op 在窗口自己的 JavaScript 线程上跑。
struct OpCall {
    op: i32,
    id: Vec<u8>,
    arg: Vec<u8>,
}

struct QueryCall {
    request: i32,
    op: i32,
    id: Vec<u8>,
    arg: Vec<u8>,
}

struct CloseAnswer {
    deferred: wrap::Deferred,
    allows: bool,
}

/// 一条队列。两条队列的差别只在名字与那个回调。关窗答复那条队列不在这里，它只在关窗
/// 询问的路径上投递。
#[derive(Clone, Copy)]
enum QueueKind {
    Op,
    Query,
}

// ---- 每个窗口一条记录 ----------------------------------------------------------

/// 这条记录持有的几个 JavaScript 句柄，以及它是否已经退场。句柄与 retired 在同一把锁里
/// 改动，投递也在同一把锁里判定。
struct SinkState {
    reference: Option<wrap::Reference>,
    op_queue: Option<wrap::Queue>,
    query_queue: Option<wrap::Queue>,
    answer_queue: Option<wrap::Queue>,
    retired: bool,
}

impl SinkState {
    const fn empty() -> Self {
        SinkState {
            reference: None,
            op_queue: None,
            query_queue: None,
            answer_queue: None,
            retired: false,
        }
    }

    fn queue(&self, kind: QueueKind) -> Option<&wrap::Queue> {
        match kind {
            QueueKind::Op => self.op_queue.as_ref(),
            QueueKind::Query => self.query_queue.as_ref(),
        }
    }
}

struct Sink {
    env: *mut c_void,
    state: Mutex<SinkState>,
}

// 记录本身可以在任何线程上被读到，内容由 state 那把锁保护。
unsafe impl Send for Sink {}
unsafe impl Sync for Sink {}

/// 记录自己那把锁。锁里只做几个指针与标志的读写；真中毒也要继续用这份记录。
fn locked(sink: &Sink) -> MutexGuard<'_, SinkState> {
    sink.state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---- 跨事件存活的状态 ----------------------------------------------------------

/// 这一层拥有的全部跨事件状态。宿主是一个进程一个，所以只有一份实例。
struct Host {
    pending_queries: Mutex<HashMap<i32, Arc<Sink>>>,
    sinks: Mutex<Registry>,
    /// 正在等答复的关窗询问，按窗口 id 分。
    close_questions: Mutex<HashMap<Vec<u8>, Vec<PendingClose>>>,
    /// 重复出现的宿主失败不能把日志冲干净。
    failure: RateLimit,
    /// 查询应答的出口只报一次。
    query_answer_reported: AtomicBool,
    /// 后端回调宿主的四件事。
    ops: HostOps,
}

static HOST: LazyLock<Host> = LazyLock::new(|| Host {
    pending_queries: Mutex::new(HashMap::new()),
    sinks: Mutex::new(Registry {
        by_id: HashMap::new(),
        main: Vec::new(),
    }),
    close_questions: Mutex::new(HashMap::new()),
    failure: RateLimit::new(HOST_FAILURE_WINDOW),
    query_answer_reported: AtomicBool::new(false),
    ops: HostOps {
        window_op: Some(window_op),
        begin_query: Some(begin_query),
        answer_close: Some(answer_close),
        forget_query: Some(forget_query),
    },
});

fn host() -> &'static Host {
    &HOST
}

fn pending_queries() -> MutexGuard<'static, HashMap<i32, Arc<Sink>>> {
    host()
        .pending_queries
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 记下一个请求号，以及欠它答案的那个窗口。false 表示这个号已经有人用了。
fn register_pending_query(request: i32, sink: &Arc<Sink>) -> bool {
    let mut table = pending_queries();
    if table.contains_key(&request) {
        return false;
    }
    table.insert(request, Arc::clone(sink));
    true
}

fn forget_pending_query(request: i32) -> bool {
    pending_queries().remove(&request).is_some()
}

/// 页面还欠着的每一个请求号，从表里取走。
fn abandon_pending_queries(sink: &Arc<Sink>) -> Vec<i32> {
    let mut table = pending_queries();
    let abandoned: Vec<i32> = table
        .iter()
        .filter(|(_, owes)| Arc::as_ptr(owes) == Arc::as_ptr(sink))
        .map(|(request, _)| *request)
        .collect();
    for request in &abandoned {
        table.remove(request);
    }
    abandoned
}

// ---- 登记表 --------------------------------------------------------------------

/// 按窗口 id 存的记录，以及主窗口的 id。
struct Registry {
    by_id: HashMap<Vec<u8>, Arc<Sink>>,
    /// 拥有进程里第一个 surface 的那个页面。不指名窗口的命令都作用于它，所以只有它能替
    /// 它们作答。
    main: Vec<u8>,
}

fn sinks() -> MutexGuard<'static, Registry> {
    host()
        .sinks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 一条命令属于哪个登记点：它命名的那个窗口的，或者主窗口的。两者都不在表里时给 None，
/// 由调用方报错：退回到随便一个窗口会让选择器的调用者等一个永远不来的答案。
fn sink_for(id: &[u8]) -> Option<Arc<Sink>> {
    let registry = sinks();
    if !id.is_empty() {
        if let Some(found) = registry.by_id.get(id) {
            return Some(Arc::clone(found));
        }
        // 窗口可能在命令发出与处理之间关掉了；退到主窗口让这次调用不至于整个丢掉。
    }
    if registry.main.is_empty() {
        return None;
    }
    registry.by_id.get(&registry.main).cloned()
}

/// 一个环境登记过的那个窗口。
///
/// 关窗答复结算的是一个 JavaScript promise，只有创建它的那个环境可以结算。
fn sink_for_env(env: *mut c_void) -> Option<Arc<Sink>> {
    sinks().by_id.values().find(|sink| sink.env == env).cloned()
}

// ---- 关窗询问 ------------------------------------------------------------------

/// 一个等着答复的关窗询问，以及会结算它的那条记录。
struct PendingClose {
    deferred: wrap::Deferred,
    sink: Arc<Sink>,
}

fn close_questions() -> MutexGuard<'static, HashMap<Vec<u8>, Vec<PendingClose>>> {
    host()
        .close_questions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---- 日志限频 ------------------------------------------------------------------

/// 重复出现的宿主失败不能把日志冲干净：平台会重试投不出去的调用，一个已经不在的窗口
/// 每帧都能产生一条。
const HOST_FAILURE_WINDOW: Duration = Duration::from_millis(5000);
const HOST_FAILURE_WINDOW_SECONDS: u64 = HOST_FAILURE_WINDOW.as_secs();

fn log_host_failure(what: &str, op: i32, code: i32) {
    if !host().failure.allow() {
        return;
    }
    log::warn(
        log::Component::Host,
        &format!(
            "{what} op={op} code={code} (repeats suppressed for {HOST_FAILURE_WINDOW_SECONDS}s)"
        ),
    );
}

fn refuse(what: &str, op: i32, code: i32) -> i32 {
    log_host_failure(what, op, code);
    code
}

// ---- 投递 ----------------------------------------------------------------------

/// 一个 C 字符串的可选值：空指针给空串。队列里的调用持有自己的副本。
fn text(value: *const c_char) -> Vec<u8> {
    if value.is_null() {
        return Vec::new();
    }
    // SAFETY: 调用方给的是 NUL 结尾的 C 字符串。
    unsafe { CStr::from_ptr(value) }.to_bytes().to_vec()
}

fn shown(id: &[u8]) -> String {
    String::from_utf8_lossy(id).into_owned()
}

/// 投递一份载荷，除非窗口已经不在。判定与投递在同一段临界区里。
fn post(sink: &Arc<Sink>, kind: QueueKind, payload: *mut c_void) -> bool {
    let state = locked(sink);
    if state.retired {
        return false;
    }
    let Some(queue) = state.queue(kind) else {
        return false;
    };
    queue.post(payload)
}

/// 投递一份载荷；投递失败时把那份载荷收回并释放。
fn post_owned<T>(sink: &Arc<Sink>, kind: QueueKind, payload: Box<T>) -> bool {
    let raw = Box::into_raw(payload).cast::<c_void>();
    if post(sink, kind, raw) {
        return true;
    }
    // SAFETY: 投递失败，所有权回到这里；这个指针是上面刚交出去的那一个。
    drop(unsafe { Box::from_raw(raw.cast::<T>()) });
    false
}

// ---- 队列回调：引擎在窗口自己的线程上执行它们 --------------------------------

/// 一条窗口操作到了页面。
unsafe extern "C" fn op_on_js(
    env: *mut c_void,
    js_callback: *mut c_void,
    _context: *mut c_void,
    data: *mut c_void,
) {
    if data.is_null() {
        return;
    }
    // SAFETY: 队列交回的就是投递时那一个指针，这里取回它的所有权。
    let call = unsafe { Box::from_raw(data.cast::<OpCall>()) };
    if call.op == DRAG_OP {
        // 发起拖拽只能在拥有 ArkUI 节点的那条线程上做，这条回调跑的正是那条线程，所以它
        // 不走页面：页面上没有能建 DragAction 的入口。
        let (x, y) = drag_point(&call.arg);
        crate::napi::drag::start(&call.id, &call.arg, x, y);
        return;
    }
    if !env.is_null() && !js_callback.is_null() {
        // 窗口操作不看页面的答复，而没有发生的调用由 call_js 自己记。
        call_page(env, js_callback, call.op, &call.id, &call.arg);
    }
}

/// 发起一次拖拽的命令号，与 `gpui_ohos::host::op::START_DRAG` 是同一个。
const DRAG_OP: i32 = 22;

/// 拖拽起点。载荷是 `{"entries": [...], "x": number, "y": number}`，系统的拖拽预览从这里
/// 长出来。取不到就按原点：预览的位置不对，拖拽本身仍然成立。
fn drag_point(arg: &[u8]) -> (f32, f32) {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(arg) else {
        return (0.0, 0.0);
    };
    let x = value.get("x").and_then(|x| x.as_f64()).unwrap_or(0.0) as f32;
    let y = value.get("y").and_then(|y| y.as_f64()).unwrap_or(0.0) as f32;
    (x, y)
}

/// 把一次窗口操作或查询交给页面，参数固定是 (op, id, arg)。两个文本按字节原样交过去：
/// 载荷里真有 NUL 时页面拿到的仍是投递时那一份。
fn call_page(
    env: *mut c_void,
    page: *mut c_void,
    op: i32,
    id: &[u8],
    arg: &[u8],
) -> Option<ValueRaw> {
    let args = [
        wrap::int32(env, op),
        wrap::string(env, id),
        wrap::string(env, arg),
    ];
    wrap::call_js(env, page, &args, op)
}

/// 一条查询到了页面。
unsafe extern "C" fn query_on_js(
    env: *mut c_void,
    js_callback: *mut c_void,
    _context: *mut c_void,
    data: *mut c_void,
) {
    if data.is_null() {
        return;
    }
    // SAFETY: 同上。
    let call = unsafe { Box::from_raw(data.cast::<QueryCall>()) };
    if env.is_null() || js_callback.is_null() {
        // 队列正在释放，不会去调页面。仍然作答是让调用方不至于一直等一个已经不在的页面；
        // 文档是 null，因为没有一个答案可以带。
        send_query_answer(
            call.request,
            protocol::status::PAGE_GONE,
            protocol::NULL_ANSWER,
        );
        return;
    }
    let Some(result) = call_page(env, js_callback, call.op, &call.id, &call.arg) else {
        log_host_failure(
            "query was not answered",
            call.op,
            protocol::status::CALL_MISSING,
        );
        send_query_answer(
            call.request,
            protocol::status::CALL_MISSING,
            protocol::NULL_ANSWER,
        );
        return;
    };
    // 页面用非文本回答查询等于没回答；call_js 不会报错，因为调用确实发生了。
    match wrap::get_string(env, result) {
        Some(found) => send_query_answer(call.request, protocol::status::OK, &found),
        None => {
            log_host_failure(
                "query was not answered",
                call.op,
                protocol::status::NO_RESULT,
            );
            send_query_answer(
                call.request,
                protocol::status::NO_RESULT,
                protocol::NULL_ANSWER,
            );
        }
    }
}

/// 一次关窗询问的答复到了这个窗口的线程。
unsafe extern "C" fn close_answer_on_js(
    env: *mut c_void,
    _js_callback: *mut c_void,
    _context: *mut c_void,
    data: *mut c_void,
) {
    if data.is_null() {
        return;
    }
    // SAFETY: 同上。
    let answer = unsafe { Box::from_raw(data.cast::<CloseAnswer>()) };
    if env.is_null() || !answer.deferred.resolve_boolean(answer.allows) {
        log::warn(
            log::Component::Host,
            "no environment left to settle a close question",
        );
    }
}

// ---- 查询应答 ------------------------------------------------------------------

/// 把一份答案送上路。登记那一半由调用方决定，所以表里已经没有这个号时也能作答。
fn emit_query_answer(request: i32, code: i32, text: &[u8]) {
    if !host().query_answer_reported.swap(true, Ordering::Relaxed) {
        log::info(
            log::Component::Host,
            &format!(
                "query answers travel as host event {}",
                protocol::event::QUERY_ANSWER
            ),
        );
    }
    let payload = protocol::answer_payload(request, code, text);
    send(protocol::event::QUERY_ANSWER, &payload);
}

/// 给一次查询作答，只作一次；这个号本来不在表里时记一行。
fn send_query_answer(request: i32, code: i32, text: &[u8]) {
    if !forget_pending_query(request) {
        log::warn(
            log::Component::Host,
            &format!("answer for query {request} which was not pending (status {code})"),
        );
    }
    emit_query_answer(request, code, text);
}

// ---- 后端的四个回调 ------------------------------------------------------------

/// 后端要操作某个窗口。id 为空表示不指名窗口，由登记表退到主窗口。
unsafe extern "C" fn window_op(op: i32, id: *const c_char, arg: *const c_char) -> i32 {
    let id_text = text(id);
    let Some(sink) = sink_for(&id_text) else {
        return refuse(
            "no window is registered to take the operation",
            op,
            protocol::status::NO_WINDOW,
        );
    };
    // 队列里的调用持有两个字符串的副本：执行时调用方的那两个早就没了。
    let call = OpCall {
        op,
        id: id_text,
        arg: text(arg),
    };
    if !post_owned(&sink, QueueKind::Op, Box::new(call)) {
        // 窗口不在了，或者它的队列不再收活。丢掉这次调用是对的：它要作用的窗口已经
        // 不存在。
        return refuse("window operation dropped", op, protocol::status::NO_RESULT);
    }
    0
}

/// 从后端接过一次查询，交给页面。调用方已经登记好了请求号，所以答案可以在这次调用返回
/// 之前就到。负的返回值表示查询没有被受理、也不会有答案。
unsafe extern "C" fn begin_query(
    op: i32,
    id: *const c_char,
    arg: *const c_char,
    request: i32,
) -> i32 {
    if request <= 0 {
        return refuse(
            "a query came without a request number",
            op,
            protocol::status::BAD_REQUEST,
        );
    }
    let id_text = text(id);
    let Some(sink) = sink_for(&id_text) else {
        return refuse(
            "no window is registered to answer the query",
            op,
            protocol::status::NO_WINDOW,
        );
    };
    if !register_pending_query(request, &sink) {
        // 两个查询共用一个号：第一份答案会用错误的文本放走另一个调用者。
        return refuse(
            "query request number is already in use",
            op,
            protocol::status::BAD_REQUEST,
        );
    }
    let call = QueryCall {
        request,
        op,
        id: id_text,
        arg: text(arg),
    };
    if !post_owned(&sink, QueueKind::Query, Box::new(call)) {
        forget_pending_query(request);
        return refuse("query dropped", op, protocol::status::DROPPED);
    }
    0
}

/// 平台对一次关窗询问作出答复。跑在平台自己的线程上，所以答复经窗口自己的队列回去。
unsafe extern "C" fn answer_close(id: *const c_char, allows: bool) {
    let id_text = text(id);
    // 结算端不能复制，所以整条询问从表里取走：这个窗口若收不下答复，它留在表里的那一份
    // 会在退场时被清扫，而不是在这里另开一处结算。
    let waiting: Vec<PendingClose> = {
        let mut table = close_questions();
        match table.remove(&id_text) {
            Some(waiting) if !waiting.is_empty() => waiting,
            _ => {
                drop(table);
                log::warn(
                    log::Component::Host,
                    &format!(
                        "a close answer arrived for {}, which no question named",
                        shown(&id_text)
                    ),
                );
                return;
            }
        }
    };
    for pending in waiting {
        let state = locked(&pending.sink);
        if state.retired {
            // 窗口已经退场。表里已经没有这一条了（上面 remove 取走），退场清扫兜不住它，
            // 所以在这里当场放行：不放的话页面那个 promise 只能等宿主超时。
            drop(state);
            settle_unreachable(pending.deferred, &id_text, "the window is already gone");
            continue;
        }
        let answer = CloseAnswer {
            deferred: pending.deferred,
            allows,
        };
        let raw = Box::into_raw(Box::new(answer)).cast::<c_void>();
        // 队列句柄在 state 这把锁里建好、释放时清空。
        let queued = state
            .answer_queue
            .as_ref()
            .is_some_and(|queue| queue.post(raw));
        if !queued {
            // SAFETY: 投递失败，所有权回到这里。
            let answer = unsafe { *Box::from_raw(raw.cast::<CloseAnswer>()) };
            drop(state);
            // 同上：这条已经不在表里，退场清扫不会再见到它。
            settle_unreachable(answer.deferred, &id_text, "no queue to answer it");
        }
    }
}

/// 一条答复送不到页面时，在本线程把它结算掉。
///
/// 结算端本该只在创建它的那条环境线程上；这条路跑在平台线程，所以只用于窗口已经退场与
/// 队列没能建起来这两种情况，那时放行是安全的方向。
fn settle_unreachable(deferred: wrap::Deferred, id: &[u8], why: &str) {
    log::warn(
        log::Component::Host,
        &format!("close question for {} settled here: {why}", shown(id)),
    );
    if !deferred.resolve_boolean(true) {
        log::warn(
            log::Component::Host,
            "a close question could not be settled at all",
        );
    }
}

/// 调用方放弃了这次查询：它选的号不能一直留到进程结束，而后来的答案必须看得出来是一个
/// 没人要的答案。
unsafe extern "C" fn forget_query(request: i32) {
    let pending = forget_pending_query(request);
    log::info(
        log::Component::Host,
        &format!(
            "query {request} forgotten by its caller ({})",
            if pending {
                "was still pending"
            } else {
                "was no longer pending"
            }
        ),
    );
}

/// 后端的回调表，供加载时登记。字段顺序由 backend::HostOps 的同一份声明约束。
pub fn host_ops() -> *const HostOps {
    &host().ops
}

// ---- 释放 ----------------------------------------------------------------------

/// 交还一条记录持有的 JavaScript 句柄，先把退场标记置真：投递在同一把锁里检查这个标记，
/// 所以一条队列不会在释放之后还被投递。
fn retire(sink: &Arc<Sink>) {
    let mut state = locked(sink);
    state.retired = true;
    // 四件句柄各自由自己的 Drop 释放，这里只把槽清空。
    state.reference = None;
    state.op_queue = None;
    state.query_queue = None;
    state.answer_queue = None;
    // 这个窗口还欠着的每一个答案都当场作答，否则调用者会一直等一个已经不在的窗口。
    let abandoned = abandon_pending_queries(sink);
    for request in &abandoned {
        emit_query_answer(*request, protocol::status::PAGE_GONE, protocol::NULL_ANSWER);
    }
    if !abandoned.is_empty() {
        log::info(
            log::Component::Host,
            &format!(
                "{} unanswered queries dropped with their window",
                abandoned.len()
            ),
        );
    }
    // 页面还握着的那些 promise 在这里结算，宿主的关窗处理因此不会一直等这个窗口。
    let unanswered = take_close_questions(sink);
    let answered = unanswered.len();
    for deferred in unanswered {
        // 窗口正在销毁，这次询问已经没有意义：放行是安全的方向，交回 false 会让宿主的
        // 这次关闭被取消，窗口便再也关不掉。
        if !deferred.resolve_boolean(true) {
            log::warn(
                log::Component::Host,
                "a close question could not be settled as its window went away",
            );
        }
    }
    if answered > 0 {
        log::info(
            log::Component::Host,
            &format!(
                "{} close questions settled as their window went away",
                answered
            ),
        );
    }
}

/// 取走记在这个窗口名下的全部关窗询问。
fn take_close_questions(sink: &Arc<Sink>) -> Vec<wrap::Deferred> {
    let mut table = close_questions();
    let mut unanswered = Vec::new();
    table.retain(|_, waiting| {
        // 结算端要按值移出去（resolve 会取走它），所以这里 drain 之后再分拣。
        let (mine, theirs): (Vec<PendingClose>, Vec<PendingClose>) = waiting
            .drain(..)
            .partition(|pending| Arc::as_ptr(&pending.sink) == Arc::as_ptr(sink));
        unanswered.extend(mine.into_iter().map(|pending| pending.deferred));
        waiting.extend(theirs);
        !waiting.is_empty()
    });
    unanswered
}

// ---- 导出层调用的那几件事 ------------------------------------------------------

/// 记下由 id 指名的窗口的交回点，并建好它的三条队列。
pub fn set_host_ops(env: *mut c_void, id: &[u8], ops: *mut c_void) {
    if id.is_empty() {
        return;
    }
    let sink = Arc::new(Sink {
        env,
        state: Mutex::new(SinkState::empty()),
    });
    let name = shown(id);
    let Some(reference) = wrap::Reference::create(env, ops) else {
        log::error(
            log::Component::Host,
            &format!("the page handle for {name} cannot be held"),
        );
        return;
    };
    // 没有队列，平台线程发的每条命令都会失败。
    let op_queue = wrap::Queue::create(env, ops, c"gpui_window_op".to_bytes(), op_on_js);
    if op_queue.is_none() {
        log::error(
            log::Component::Host,
            &format!("no operation queue for {name}"),
        );
    }
    // 查询的答案只能在这个窗口自己的线程上产生。
    let query_queue = wrap::Queue::create(env, ops, c"gpui_window_query".to_bytes(), query_on_js);
    if query_queue.is_none() {
        log::error(log::Component::Host, &format!("no query queue for {name}"));
    }
    // 关窗答复要在这个窗口自己的线程上结算一个 promise；队列围着的那函数永远不会被调用。
    let answer_queue = wrap::unused_function(env).and_then(|answer_fn| {
        let queue = wrap::Queue::create(
            env,
            answer_fn,
            c"gpui_close_answer".to_bytes(),
            close_answer_on_js,
        );
        if queue.is_none() {
            log::error(
                log::Component::Host,
                &format!("no close answer queue for {name}"),
            );
        }
        queue
    });
    {
        let mut state = locked(&sink);
        state.reference = Some(reference);
        state.op_queue = op_queue;
        state.query_queue = query_queue;
        state.answer_queue = answer_queue;
    }
    let previous = {
        let mut registry = sinks();
        let previous = registry.by_id.insert(id.to_vec(), Arc::clone(&sink));
        // 主窗口是页面拥有进程中第一个 surface 的那个，先登记的页面拿走这个角色。
        if id == surface::main_id().to_bytes() {
            registry.main = id.to_vec();
        }
        previous
    };
    if let Some(previous) = previous {
        // 记录自己那把锁才决定释放与还在路上的投递之间的先后，所以不握着表的那把锁做。
        retire(&previous);
    }
    let main = sinks().main.clone();
    log::info(
        log::Component::Host,
        &format!(
            "host ops registered for {name} (main {})",
            if main.is_empty() {
                String::from("(none)")
            } else {
                shown(&main)
            }
        ),
    );
}

/// 丢掉这个窗口的记录。
pub fn release_host(id: &[u8]) {
    let released = sinks().by_id.remove(id);
    if let Some(released) = released {
        retire(&released);
    }
    // 窗口不在了；请求一帧把还剩下的东西重画一遍。
    backend::ohos_gpui_tick();
    let main = sinks().main.clone();
    log::info(
        log::Component::Host,
        &format!(
            "host ops released for {} (main {})",
            shown(id),
            if main.is_empty() {
                String::from("(none)")
            } else {
                shown(&main)
            }
        ),
    );
}

/// 应用让不让这个窗口关闭。
///
/// 这里不能等平台的结论：这段代码跑在宿主的关窗处理里，而那条线程还得继续跑窗口。所以
/// 问题入队，promise 用平台的答复结算：允许关闭 resolve true，取消这次关闭 resolve false。
/// 这个 deferred 只被 resolve，从不 reject。
pub fn should_close_window(env: *mut c_void, id: &[u8]) -> Result<*mut c_void, &'static str> {
    let Some((deferred, promise)) = wrap::promise_create(env) else {
        // 没有 promise 就没有能交回去的东西，让导出层把它变成 JavaScript 错误。
        return Err("no promise for the close question");
    };
    let name = shown(id);
    let sink = sink_for_env(env).filter(|_| !id.is_empty());
    let Some(sink) = sink else {
        // 没有窗口，或者没有能回答的通道：放行这次关闭，否则会留下一个关不掉的窗口。
        log::warn(
            log::Component::Host,
            &format!("close question for {name} cannot be asked; the window may close"),
        );
        // true 才是可以关：这一侧把这个值交给 windowWillClose 的 promise，那边
        // resolve(true) 是取消这次关闭。
        if !deferred.resolve_boolean(true) {
            // 交不回去就等于这次关闭没人回答，ArkTS 那边只能等超时。
            log::warn(
                log::Component::Host,
                &format!("the close question for {name} could not be answered"),
            );
        }
        return Ok(promise);
    };
    {
        let mut table = close_questions();
        table.entry(id.to_vec()).or_default().push(PendingClose {
            deferred,
            sink: Arc::clone(&sink),
        });
    }
    let Ok(asked) = CString::new(id) else {
        return Ok(promise);
    };
    // 平台线程回答，并且在这期间继续跑队列、输入与帧。
    let queued = backend::ohos_gpui_should_close_window(asked.as_ptr());
    log::info(
        log::Component::Host,
        &format!(
            "close question for {name} ({})",
            if queued { "queued" } else { "answered" }
        ),
    );
    Ok(promise)
}

/// 把一条宿主事件交给后端，种类取自 protocol::event。
pub fn send(kind: i32, payload: &[u8]) {
    // 载荷里出现 NUL 时按 C 字符串的规矩在它那里截断：这条通道对面一直收的是 C 字符串，
    // 整条丢掉会让一次查询永远等不到答案。
    let end = payload
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(payload.len());
    let Ok(text) = CString::new(&payload[..end]) else {
        return;
    };
    backend::ohos_gpui_host_event(kind, text.as_ptr());
}

#[cfg(test)]
mod checks {
    use super::*;

    #[test]
    fn the_failure_limit_lets_one_line_through() {
        let limit = RateLimit::new(HOST_FAILURE_WINDOW);
        assert!(limit.allow());
        assert!(!limit.allow());
    }
}
