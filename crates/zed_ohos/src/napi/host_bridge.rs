//! 宿主桥：后端从这里调回 ArkTS，做窗口管理、选择器、光标、生命周期这些操作。
//!
//! 每个窗口一条记录：它自己的环境、它持有的页面回调，以及三条线程安全队列（窗口操作、
//! 查询、关窗答复）。记录按窗口 id 存在下面几张表里，投递、查询、关窗答复与两端的释放
//! 都在这个模块。
//!
//! ## 为什么每个窗口一套
//!
//! 每个 ability 实例有自己的 JavaScript 上下文，所以记录不能是一份全局的：那样最后登记的
//! 那个窗口会静默收到本该属于其他所有窗口的回调，而它关闭之后，那份记录指向一个已经销毁
//! 的环境。
//!
//! ## 为什么平台线程不直接调页面
//!
//! 平台有自己的线程，直接调 napi_call_function 只在同一条线程上成立。所以窗口操作经线程
//! 安全队列投递，call_js 由引擎在这个窗口自己的线程上执行。
//!
//! ## 两张表和一把锁的关系
//!
//! 记录由页面在自己的线程上写（登记或离开），由平台线程在每发一条命令时读，所以交出去的
//! 是共享指针：一条命令从表里拷出来之后，记录在它投递期间一直活着，而关闭那一侧要等已经
//! 上路的命令投递完。判定（retired）与投递落在记录自己那把锁的同一段临界区里，一条命令
//! 因此不可能被投进一条已经释放的队列。

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Instant;

use crate::napi::backend::{self, HostOps};
use crate::napi::ffi::ValueRaw;
use crate::napi::{log, protocol, surface, wrap};

// ---- 队列里的载荷 --------------------------------------------------------------

/// 一个排队中的窗口操作：op 在窗口自己的 JavaScript 线程上跑。
struct OpCall {
    op: i32,
    id: Vec<u8>,
    arg: Vec<u8>,
}

/// 一个正在去页面路上的查询。请求号属于后端，随答案回来，调用者由此找到。
struct QueryCall {
    request: i32,
    op: i32,
    id: Vec<u8>,
    arg: Vec<u8>,
}

/// 一个正在去窗口自己线程的答复。
struct CloseAnswer {
    deferred: *mut c_void,
    allows: bool,
}

/// 一条队列。三条队列的差别只在名字与那个回调，所以按它选。
#[derive(Clone, Copy)]
enum QueueKind {
    Op,
    Query,
    Answer,
}

// ---- 每个窗口一条记录 ----------------------------------------------------------

/// 这条记录持有的四个 JavaScript 句柄，以及它是否已经退场。
///
/// 四个句柄与 retired 在同一把锁里改动，投递也在同一把锁里判定：一条已经从表里拷出来的
/// 命令因此不可能投进一条已经释放的队列。
struct SinkState {
    /// 页面交来的那个回调函数。引用计数为 1，退场时释放。
    reference: *mut c_void,
    op_queue: *mut c_void,
    query_queue: *mut c_void,
    answer_queue: *mut c_void,
    retired: bool,
}

// 槽里存的是引擎的句柄，不是 Rust 对象；访问全在下面那把锁里。
unsafe impl Send for SinkState {}

impl SinkState {
    const fn empty() -> Self {
        SinkState {
            reference: std::ptr::null_mut(),
            op_queue: std::ptr::null_mut(),
            query_queue: std::ptr::null_mut(),
            answer_queue: std::ptr::null_mut(),
            retired: false,
        }
    }

    fn queue(&self, kind: QueueKind) -> *mut c_void {
        match kind {
            QueueKind::Op => self.op_queue,
            QueueKind::Query => self.query_queue,
            QueueKind::Answer => self.answer_queue,
        }
    }
}

/// 一个窗口的记录：它的环境与上面那四个句柄。
struct Sink {
    /// 登记这个窗口的环境。只在能确定处于该环境线程的路径上使用：结算关窗 promise 时，
    /// 而那条路径（登记与释放）都是 ArkTS 直接调进来的导出。
    env: *mut c_void,
    state: Mutex<SinkState>,
}

// 记录本身可以在任何线程上被读到（平台线程发命令时），内容由 state 那把锁保护。
unsafe impl Send for Sink {}
unsafe impl Sync for Sink {}

/// 记录自己那把锁。锁里只做几个指针与标志的读写，没有会 panic 的代码；真出现了也要继续
/// 用这份记录，而不是把一次投递变成一次进程终止。
fn locked(sink: &Sink) -> MutexGuard<'_, SinkState> {
    sink.state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---- 跨事件存活的状态 ----------------------------------------------------------

/// 这一层拥有的全部跨事件状态。
///
/// 它们原来是一串散在各处的 static：三张表、一个时钟原点、两个只报一次/限频的出口，
/// 以及交给后端的那张回调表。收进来之后"这一层持有什么"只在一处可见。宿主是一个进程
/// 一个，所以下面那个 `HOST` 是唯一的实例。
struct Host {
    /// 后端问过、这一侧还欠一个答案的查询，以及欠答案的那个窗口。
    pending_queries: Mutex<HashMap<i32, Arc<Sink>>>,
    /// 按窗口 id 存的记录。
    sinks: Mutex<Registry>,
    /// 正在等答复的关窗询问，按窗口 id 分。
    close_questions: Mutex<HashMap<Vec<u8>, Vec<PendingClose>>>,
    /// 限频器的时间基准。
    clock_start: Instant,
    /// 重复出现的宿主失败不能把日志冲干净。
    failure: FailureLimit,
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
    clock_start: Instant::now(),
    failure: FailureLimit::new(),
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

/// 记下一个请求号，以及欠它答案的那个窗口。
///
/// false 表示这个号已经有人用了，调用方不能继续：第一份答案会用错误的文本放走另一个
/// 调用者。
fn register_pending_query(request: i32, sink: &Arc<Sink>) -> bool {
    let mut table = pending_queries();
    if table.contains_key(&request) {
        return false;
    }
    table.insert(request, Arc::clone(sink));
    true
}

/// 抹掉一个请求号，返回它原本是否还在表里。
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

/// 一条命令属于哪个登记点：它命名的那个窗口的，或者主窗口的。
///
/// 两者都不在表里时给 None，由调用方报错。退回到表里随便剩下的一个窗口，会让窗口操作
/// 进一个答不了它的轻量页面：选择器的调用者于是等一个永远不来的答案。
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
/// 关窗答复结算的是一个 JavaScript promise，只有创建它的那个环境可以结算；一个还没挂载
/// 页面的 ability 实例没有自己的记录，把答复交给另一个窗口的环境会在错误的线程上结算。
fn sink_for_env(env: *mut c_void) -> Option<Arc<Sink>> {
    sinks().by_id.values().find(|sink| sink.env == env).cloned()
}

// ---- 关窗询问 ------------------------------------------------------------------

/// 一个等着答复的关窗询问，以及会结算它的那条记录。握着页面的那一份让队列活到答复到达。
struct PendingClose {
    deferred: *mut c_void,
    sink: Arc<Sink>,
}

// 槽里存的是引擎的句柄与记录本身，不指向 Rust 的借用。
unsafe impl Send for PendingClose {}

fn close_questions() -> MutexGuard<'static, HashMap<Vec<u8>, Vec<PendingClose>>> {
    host()
        .close_questions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 把一次询问从表里取走，答复已经在路上。
fn forget_close_question(id: &[u8], deferred: *mut c_void) {
    let mut table = close_questions();
    let Some(waiting) = table.get_mut(id) else {
        return;
    };
    waiting.retain(|pending| pending.deferred != deferred);
    if waiting.is_empty() {
        table.remove(id);
    }
}

// ---- 日志限频 ------------------------------------------------------------------

/// 重复出现的宿主失败不能把日志冲干净：平台会重试投不出去的调用，一个已经不在的窗口
/// 每帧都能产生一条。5 秒一个窗口放行一条。
const HOST_FAILURE_WINDOW_MS: i64 = 5000;
/// 日志里印出的秒数出自同一个窗口常量，改窗口时那句话跟着改。
const HOST_FAILURE_WINDOW_SECONDS: i64 = HOST_FAILURE_WINDOW_MS / 1000;

/// 自进程内这次统计开始以来的毫秒数。
fn now_ms() -> i64 {
    // 限频只需要"两次之间隔了多久"，绝对时刻没有意义，所以基准取第一次用到的那一刻。
    i64::try_from(host().clock_start.elapsed().as_millis()).unwrap_or(i64::MAX)
}

/// 还没放行过任何一次。
///
/// 用负数而不是 0 当这个标记：进程刚起来的那一毫秒里 now_ms() 就是 0，拿 0 兼作"没放过"
/// 会让头两行都过。
const NEVER_ALLOWED: i64 = -1;

/// 一个时间窗口内最多放行一次。
struct FailureLimit {
    last_ms: AtomicI64,
}

impl FailureLimit {
    const fn new() -> Self {
        FailureLimit {
            last_ms: AtomicI64::new(NEVER_ALLOWED),
        }
    }

    fn allow(&self) -> bool {
        let now = now_ms();
        let previous = self.last_ms.load(Ordering::Relaxed);
        if previous != NEVER_ALLOWED && now - previous < HOST_FAILURE_WINDOW_MS {
            return false;
        }
        self.last_ms.store(now, Ordering::Relaxed);
        true
    }
}

fn log_host_failure(what: &str, op: i32, code: i32) {
    if !host().failure.allow() {
        return;
    }
    log::warn(
        log::HOST,
        &format!(
            "{what} op={op} code={code} (repeats suppressed for {HOST_FAILURE_WINDOW_SECONDS}s)"
        ),
    );
}

/// 记一行受限频的日志，再把这个状态码交给调用方：每条拒绝路径都是这两步。
fn refuse(what: &str, op: i32, code: i32) -> i32 {
    log_host_failure(what, op, code);
    code
}

// ---- 投递 ----------------------------------------------------------------------

/// 一个 C 字符串的可选值：空指针给空串。队列里的调用持有自己的副本，调用方的指针到那时
/// 早就没了。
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

/// 投递一份载荷，除非窗口已经不在。
///
/// 判定与投递在同一段临界区里，所以一条命令不可能被投进它窗口刚释放掉的队列。投递成功
/// 之后队列拥有那份载荷，失败时仍归调用方。
fn post(sink: &Arc<Sink>, kind: QueueKind, payload: *mut c_void) -> bool {
    let state = locked(sink);
    if state.retired {
        return false;
    }
    let queue = state.queue(kind);
    if queue.is_null() {
        return false;
    }
    wrap::queue_post(queue, payload)
}

/// 投递一份载荷；投递失败时把那份载荷收回并释放。
///
/// 三种载荷的释放方式相同，所以这一步只写一次：谁投递谁负责失败时的回收。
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
    if !env.is_null() && !js_callback.is_null() {
        // 窗口操作不看页面的答复，而没有发生的调用由 call_js 自己记。
        call_page(env, js_callback, call.op, &call.id, &call.arg);
    }
}

/// 把一次窗口操作或查询交给页面，参数固定是 (op, id, arg)，顺序也固定。
///
/// 两个文本按字节原样交过去：这一层不再经过 C 字符串，载荷里真有 NUL 时页面拿到的仍是
/// 投递时那一份。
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
    if env.is_null() || !wrap::resolve_boolean(env, answer.deferred, answer.allows) {
        log::warn(log::HOST, "no environment left to settle a close question");
    }
}

// ---- 查询应答 ------------------------------------------------------------------

/// 把一份答案送上路。登记那一半由调用方决定，所以表里已经没有这个号时也能作答。
fn emit_query_answer(request: i32, code: i32, text: &[u8]) {
    if !host().query_answer_reported.swap(true, Ordering::Relaxed) {
        log::info(
            log::HOST,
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
            log::HOST,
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

/// 从后端接过一次查询，交给页面。
///
/// 调用方已经登记好了它的请求号，所以答案可以在这次调用返回之前就到。负的返回值表示
/// 查询没有被受理、也不会有答案：调用方就此停止等待，而不是一直等下去。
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
    // 先把出口取出来：没有出口，把查询接下来只会让它欠着的那个调用者一直等。
    if backend::host_event().is_none() {
        return refuse(
            "no channel to answer a query",
            op,
            protocol::status::NO_CHANNEL,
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
    let waiting: Vec<PendingClose> = {
        let table = close_questions();
        match table.get(&id_text) {
            Some(waiting) if !waiting.is_empty() => waiting
                .iter()
                .map(|pending| PendingClose {
                    deferred: pending.deferred,
                    sink: Arc::clone(&pending.sink),
                })
                .collect(),
            _ => {
                drop(table);
                log::warn(
                    log::HOST,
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
            // 窗口已经退场：清扫在同一把锁里、retired 置位之后跑完，这份已经按"可以关"
            // 放行。
            continue;
        }
        let answer = CloseAnswer {
            deferred: pending.deferred,
            allows,
        };
        let raw = Box::into_raw(Box::new(answer)).cast::<c_void>();
        // 队列句柄在 state 这把锁里建好、释放时清空。
        let queued = !state.answer_queue.is_null() && wrap::queue_post(state.answer_queue, raw);
        if !queued {
            // SAFETY: 投递失败，所有权回到这里。
            drop(unsafe { Box::from_raw(raw.cast::<CloseAnswer>()) });
            // 这个窗口收不下答复（它的队列没能建起来）：询问留在表里，等它退场时统一
            // 放行，不在这里另开一处结算。
            log::warn(
                log::HOST,
                &format!(
                    "no queue to answer the close question for {}",
                    shown(&id_text)
                ),
            );
            continue;
        }
        // 投递与"从表里取走"落在同一段临界区里。分两步做的话，中间失败的那份既不在表里，
        // 也赶不上退场时的清扫，它的 promise 只能等宿主超时，deferred 一起漏掉。
        forget_close_question(&id_text, pending.deferred);
    }
}

/// 调用方放弃了这次查询。
///
/// 后端的看门狗给那个调用者一个错误并停止等待；它选的号不能一直留到进程结束，而后来的
/// 答案必须看得出来是一个没人要的答案。
unsafe extern "C" fn forget_query(request: i32) {
    let pending = forget_pending_query(request);
    log::info(
        log::HOST,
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

/// 交还一条记录持有的 JavaScript 句柄，先把退场标记置真。
///
/// 只有环境自己的线程可以释放它们，两个调用方都跑在那条线程上。先标记是命令所依赖的：
/// 它在同一把锁里检查这个标记才投递，所以一条队列不会在释放之后还被投递。
fn retire(sink: &Arc<Sink>) {
    let mut state = locked(sink);
    state.retired = true;
    if !state.reference.is_null() {
        // 引用由这条记录拥有，只在这里释放一次；sink.env 是它的环境。
        wrap::ref_free(sink.env, state.reference);
        state.reference = std::ptr::null_mut();
    }
    for kind in [QueueKind::Op, QueueKind::Query, QueueKind::Answer] {
        let queue = state.queue(kind);
        if !queue.is_null() {
            wrap::queue_free(queue);
        }
    }
    state.op_queue = std::ptr::null_mut();
    state.query_queue = std::ptr::null_mut();
    state.answer_queue = std::ptr::null_mut();
    // 这个窗口还欠着的每一个答案都当场作答：本来要作答的页面正在离开，而它的调用者会
    // 一直等一个已经不在的窗口。
    let abandoned = abandon_pending_queries(sink);
    for request in &abandoned {
        emit_query_answer(*request, protocol::status::PAGE_GONE, protocol::NULL_ANSWER);
    }
    if !abandoned.is_empty() {
        log::info(
            log::HOST,
            &format!(
                "{} unanswered queries dropped with their window",
                abandoned.len()
            ),
        );
    }
    // 页面还握着的那些 promise：在这里结算，就在允许结算的那条线程上，宿主的关窗处理
    // 因此不会一直等这个窗口。
    let unanswered = take_close_questions(sink);
    for deferred in &unanswered {
        // 窗口正在销毁，这次询问已经没有意义；放行是安全的方向，而"可以关"是 true。
        // 交回 false 等于让宿主的这次关闭被取消，窗口便再也关不掉。
        // deferred 属于这个环境，本函数跑在那条线程上。
        if !wrap::resolve_boolean(sink.env, *deferred, true) {
            log::warn(
                log::HOST,
                "a close question could not be settled as its window went away",
            );
        }
    }
    if !unanswered.is_empty() {
        log::info(
            log::HOST,
            &format!(
                "{} close questions settled as their window went away",
                unanswered.len()
            ),
        );
    }
}

/// 取走记在这个窗口名下的全部关窗询问。
fn take_close_questions(sink: &Arc<Sink>) -> Vec<*mut c_void> {
    let mut table = close_questions();
    let mut unanswered = Vec::new();
    table.retain(|_, waiting| {
        waiting.retain(|pending| {
            if Arc::as_ptr(&pending.sink) == Arc::as_ptr(sink) {
                unanswered.push(pending.deferred);
                false
            } else {
                true
            }
        });
        !waiting.is_empty()
    });
    unanswered
}

// ---- 导出层调用的那几件事 ------------------------------------------------------

/// 记下由 id 指名的窗口的交回点，并建好它收窗口操作、查询与关窗答复的三条队列。
pub fn set_host_ops(env: *mut c_void, id: &[u8], ops: *mut c_void) {
    if id.is_empty() {
        return;
    }
    let sink = Arc::new(Sink {
        env,
        state: Mutex::new(SinkState::empty()),
    });
    let name = shown(id);
    let reference = wrap::ref_create(env, ops);
    if reference.is_null() {
        log::error(
            log::HOST,
            &format!("the page handle for {name} cannot be held"),
        );
        return;
    }
    {
        let mut state = locked(&sink);
        state.reference = reference;
    }
    // 没有队列，每个窗口操作就只能从这个窗口自己的线程发起，而平台线程不是那条线程：
    // 它的命令都会失败。下面那几行日志是唯一的报告。
    let op_queue = wrap::queue_create(env, ops, c"gpui_window_op".to_bytes(), op_on_js);
    if op_queue.is_null() {
        log::error(log::HOST, &format!("no operation queue for {name}"));
    }
    // 查询要一份答案，答案只能在这个窗口自己的线程上产生，所以走自己的队列。
    let query_queue = wrap::queue_create(env, ops, c"gpui_window_query".to_bytes(), query_on_js);
    if query_queue.is_null() {
        log::error(log::HOST, &format!("no query queue for {name}"));
    }
    // 关窗答复要在这个窗口自己的线程上结算一个 promise。队列围着的那函数永远不会被调用：
    // close_answer_on_js 顶替它。
    let mut answer_queue = std::ptr::null_mut();
    let answer_fn = wrap::unused_function(env);
    if answer_fn.is_null() {
        log::error(
            log::HOST,
            &format!("no function for the close answer queue of {name}"),
        );
    } else {
        answer_queue = wrap::queue_create(
            env,
            answer_fn,
            c"gpui_close_answer".to_bytes(),
            close_answer_on_js,
        );
        if answer_queue.is_null() {
            log::error(log::HOST, &format!("no close answer queue for {name}"));
        }
    }
    {
        let mut state = locked(&sink);
        state.op_queue = op_queue;
        state.query_queue = query_queue;
        state.answer_queue = answer_queue;
    }
    let previous = {
        let mut registry = sinks();
        let previous = registry.by_id.insert(id.to_vec(), Arc::clone(&sink));
        // 主窗口是页面拥有进程中第一个 surface 的那个。让最先登记的页面拿走这个角色，
        // 不指名窗口的命令于是落进最先启动的那个窗口。
        if id == surface::main_id().to_bytes() {
            registry.main = id.to_vec();
        }
        previous
    };
    if let Some(previous) = previous {
        // 记录自己那把锁才决定释放与还在路上的投递之间的先后；握着表的那把锁把它做完，
        // 只会让其他窗口的命令在这一整段时间里排在后面。
        retire(&previous);
    }
    let main = sinks().main.clone();
    log::info(
        log::HOST,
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

/// 丢掉这个窗口的记录：它的队列与 JavaScript 句柄都在这里释放。
pub fn release_host(id: &[u8]) {
    let released = sinks().by_id.remove(id);
    if let Some(released) = released {
        retire(&released);
    }
    // 窗口不在了；请求一帧把还剩下的东西重画一遍。
    backend::tick();
    let main = sinks().main.clone();
    log::info(
        log::HOST,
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
/// 这里不能等平台的结论：这段代码跑在宿主的关窗处理里，而那条线程还得继续跑窗口，等下去
/// 只能等到一个超时。所以问题入队，promise 用平台的答复结算：允许关闭时 resolve true，
/// 取消这次关闭时 resolve false。这个 deferred 只被 resolve，从不 reject——查询失败走
/// "用错误状态码作答"，不是 reject，这个不对称是有意的。
pub fn should_close_window(env: *mut c_void, id: &[u8]) -> Result<*mut c_void, &'static str> {
    let mut deferred: *mut c_void = std::ptr::null_mut();
    let mut promise: *mut c_void = std::ptr::null_mut();
    // 环境由这次调用给出，两格都是本地的。
    if !wrap::promise_create(env, &mut deferred, &mut promise) {
        // 没有 promise 就没有能交回去的东西，让导出层把它变成 JavaScript 错误。
        return Err("no promise for the close question");
    }
    let name = shown(id);
    let sink = sink_for_env(env);
    let ask = backend::should_close();
    if id.is_empty() || sink.is_none() || ask.is_none() {
        // 没有窗口，或者没有能回答的通道：放行这次关闭。拒绝会把一个关不掉的窗口留在
        // 用户面前，而这条路径上已经没有应用状态可问。
        log::warn(
            log::HOST,
            &format!("close question for {name} cannot be asked; the window may close"),
        );
        // true 才是"可以关"：这一侧把这个值交回去给 windowWillClose 的 promise，那边
        // resolve(true) 是取消。写成 false 会让启动期间的关窗请求变成永远关不掉。
        if !wrap::resolve_boolean(env, deferred, true) {
            // 交不回去就等于这次关闭没人回答；ArkTS 那边只能等超时，所以先留下记录。
            log::warn(
                log::HOST,
                &format!("the close question for {name} could not be answered"),
            );
        }
        return Ok(promise);
    }
    let (sink, ask) = (sink.unwrap(), ask.unwrap());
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
    // SAFETY: 名字是本地建好的、活到调用结束。
    let queued = unsafe { ask(asked.as_ptr()) };
    log::info(
        log::HOST,
        &format!(
            "close question for {name} ({})",
            if queued { "queued" } else { "answered" }
        ),
    );
    Ok(promise)
}

/// 把一条宿主事件交给后端：种类取自 protocol::event，载荷是这条事件的正文。
pub fn send(kind: i32, payload: &[u8]) {
    let Some(host_event) = backend::host_event() else {
        // 宿主事件的出口是可选符号，没有它这条事件就无处可送。事件里既有每帧都可能来的
        // 悬停，也有一次查询的答案，所以这一行与其它宿主失败共用同一个限频器。
        if host().failure.allow() {
            log::warn(
                log::HOST,
                &format!("host event {kind} went nowhere: no backend channel"),
            );
        }
        return;
    };
    // 载荷里出现 NUL 时按 C 字符串的规矩在它那里截断：这条通道对面一直收的是 C 字符串，
    // 整条丢掉会让一次查询永远等不到答案。
    let end = payload
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(payload.len());
    let Ok(text) = CString::new(&payload[..end]) else {
        return;
    };
    // SAFETY: 文本是本地建好的、活到调用结束。
    unsafe { host_event(kind, text.as_ptr()) };
}

/// 把一条宿主事件交给后端，入口形状与 C++ 侧的 host_bridge::Send 相同。
#[unsafe(no_mangle)]
pub extern "C" fn inkstone_host_send(kind: i32, payload: *const c_char) {
    send(kind, &text(payload));
}

/// 这条入口收的第二个参数是 c_int，只是为了与导出层的 Boolean 形态一致。
const _: fn(c_int) -> i32 = |value| value;

#[cfg(test)]
mod checks {
    use super::*;

    #[test]
    fn the_rate_limit_lets_one_line_through() {
        let limit = RateLimit::new();
        assert!(limit.allow());
        assert!(!limit.allow());
    }
}
