//! 把导出绑定成 JavaScript 函数。
//!
//! 每个导出是一条表项：C++ 名、由它派生出的 JavaScript 名、参数角色表，以及怎么把它们
//! 交给 C++。参数个数与转换规则都写在表里，所以「声明几个槽、告诉引擎几个」不会漂移；
//! 转换失败抛的是 JavaScript 类型错误，消息里指名导出与参数。
//!
//! 绑定层还兜住 C++ 的旧约束：C++ 抛出的异常必须停在包装层、不能越过引擎的帧，这里它
//! 变成一条 JavaScript 错误。

use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_void};

use crate::napi::ffi::{self, CallbackInfo, Env, ValueRaw};
use crate::napi::log;

/// 一次调用里各参数的角色，顺序即 C++ 函数的参数顺序。
///
/// 环境、NodeContent 与宿主回调对象不占 JavaScript 实参：它们由调用本身给出。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// napi_env：本次调用所在的环境。
    Environment,
    /// 原样透传的 JavaScript 值（NodeContent、宿主回调对象）。
    RawValue,
    /// 必须是 JavaScript string，读成 C 字符串交给 C++。
    Text,
    /// 必须是 JavaScript number，读成 int32。
    Int32,
    /// 必须是 JavaScript number，读成 uint32。
    UInt32,
}

/// 这次调用交回 JavaScript 的东西。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// 没有返回值：交回 undefined。
    Nothing,
    /// 布尔值：C++ 侧给 1 是 true。
    Boolean,
    /// 一个已经造好的 JavaScript 值（关窗询问的 promise）。
    Value,
}

/// 一个参数转换成的 C++ 侧实参。
///
/// Text 那条带着自己的 C 字符串，所以整张表在调用期间一直活着。
pub enum Argument {
    Environment(Env),
    Value(ValueRaw),
    Text(CString),
    Int32(i32),
    UInt32(u32),
}

/// C++ 侧的返回值。
#[derive(Clone, Copy)]
pub struct Outcome {
    /// 布尔结果的取值来源：非零是 true。
    pub flag: i32,
    /// 已经造好的 JavaScript 值。
    pub value: ValueRaw,
}

impl Outcome {
    const fn empty() -> Self {
        Outcome {
            flag: 0,
            value: std::ptr::null_mut(),
        }
    }
}

/// 一条导出。
pub struct Export {
    /// C++ 名：报错消息用它。
    pub cpp_name: &'static str,
    /// JavaScript 名：C++ 名首字母小写，其余原样，NUL 结尾。
    pub js_name: JsName,
    /// 角色表，顺序即 C++ 函数的参数顺序。
    pub roles: &'static [Role],
    /// 交给 C++ 之后怎么把结果交回 JavaScript。
    pub answer: Answer,
    /// 把转换好的实参交给 C++；返回一段文本表示失败（会成为 JavaScript 错误）。
    pub call: fn(Env, &[Argument], &mut Outcome) -> Option<&'static str>,
}

/// 名字的最长字节数，留足余量；导出名都在二十字节以内。
pub const NAME_CAPACITY: usize = 32;

/// NUL 结尾的 JavaScript 名，编译期算好，可以直接填进 napi_property_descriptor。
pub type JsName = [u8; NAME_CAPACITY];

/// JavaScript 名：C++ 名首字母小写，其余原样。这条规则只写在这里。
pub const fn js_name(raw: &'static str) -> JsName {
    let bytes = raw.as_bytes();
    assert!(
        bytes.len() < NAME_CAPACITY,
        "导出的名字超过了 JsName 的容量"
    );
    assert!(
        bytes[0].is_ascii_uppercase(),
        "导出的 C++ 名要以大写 ASCII 字母开头：JavaScript 名只把它的首字母改成小写，"
    );
    let mut out = [0u8; NAME_CAPACITY];
    let mut index = 1;
    while index < bytes.len() {
        out[index] = bytes[index];
        index += 1;
    }
    out[0] = bytes[0] + (b'a' - b'A');
    out
}

/// 参数里占 JavaScript 实参位置的那几种。
const fn takes_slot(role: Role) -> bool {
    !matches!(role, Role::Environment)
}

/// 一次调用要读几个 JavaScript 实参。
pub fn slot_count(export: &Export) -> usize {
    export
        .roles
        .iter()
        .filter(|role| takes_slot(**role))
        .count()
}

/// 引擎一次最多交给一个回调这么多个实参；本工程的导出里 3 个是上限，留足余量。
const MAX_SLOTS: usize = 8;

/// 交给引擎一条 JavaScript 错误，本次调用按失败返回。
fn throw_error(env: Env, message: &str) -> ValueRaw {
    let Ok(text) = CString::new(message) else {
        return std::ptr::null_mut();
    };
    // SAFETY: text 在这个调用期间一直活着。
    unsafe { ffi::napi_throw_error(env, std::ptr::null(), text.as_ptr()) };
    std::ptr::null_mut()
}

/// 交给引擎一条 JavaScript 类型错误，本次调用按失败返回。
fn throw_type_error(env: Env, message: &str) -> ValueRaw {
    let Ok(text) = CString::new(message) else {
        return std::ptr::null_mut();
    };
    // SAFETY: text 在这个调用期间一直活着。
    unsafe { ffi::napi_throw_type_error(env, std::ptr::null(), text.as_ptr()) };
    std::ptr::null_mut()
}

/// 消息的形状：`<名>: argument <序号> must be <期望>`，序号从 1 起。
fn type_error(name: &str, index: usize, expected: &str) -> String {
    format!("{name}: argument {} must be {expected}", index + 1)
}

fn read_text(env: Env, raw: ValueRaw, index: usize, name: &str) -> Result<Argument, String> {
    let mut kind: c_int = 0;
    // SAFETY: env 与 raw 都来自这次回调。
    let typed = unsafe { ffi::napi_typeof(env, raw, &mut kind) };
    if typed != ffi::NAPI_OK || kind != ffi::NAPI_STRING {
        return Err(type_error(name, index, "a string"));
    }
    let mut length: usize = 0;
    // SAFETY: 先只问长度，缓冲区给空指针。
    let sized =
        unsafe { ffi::napi_get_value_string_utf8(env, raw, std::ptr::null_mut(), 0, &mut length) };
    if sized != ffi::NAPI_OK {
        return Err(type_error(name, index, "a string"));
    }
    // 引擎按这个长度写 length 个字节再加终止符，缓冲区因此要留出终止符那一格。
    let mut buffer = vec![0u8; length + 1];
    let mut copied: usize = 0;
    // SAFETY: buffer 有 length + 1 个字节，正好装下引擎要写的那些。
    let copied_ok = unsafe {
        ffi::napi_get_value_string_utf8(
            env,
            raw,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut copied,
        )
    };
    if copied_ok != ffi::NAPI_OK {
        return Err(type_error(name, index, "a string"));
    }
    buffer.truncate(copied);
    match CString::new(buffer) {
        Ok(text) => Ok(Argument::Text(text)),
        // 文本里有 NUL：C++ 侧收的是 C 字符串，截断比报错更难查。
        Err(_) => Err(format!("{name}: argument {} holds a NUL byte", index + 1)),
    }
}

fn read_int32(env: Env, raw: ValueRaw, index: usize, name: &str) -> Result<Argument, String> {
    let mut kind: c_int = 0;
    // SAFETY: env 与 raw 都来自这次回调。
    let typed = unsafe { ffi::napi_typeof(env, raw, &mut kind) };
    if typed != ffi::NAPI_OK || kind != ffi::NAPI_NUMBER {
        return Err(type_error(name, index, "a number"));
    }
    let mut out: i32 = 0;
    // SAFETY: env 与 raw 都来自这次回调。
    if unsafe { ffi::napi_get_value_int32(env, raw, &mut out) } != ffi::NAPI_OK {
        return Err(type_error(name, index, "a 32-bit integer"));
    }
    Ok(Argument::Int32(out))
}

fn read_uint32(env: Env, raw: ValueRaw, index: usize, name: &str) -> Result<Argument, String> {
    let mut kind: c_int = 0;
    // SAFETY: env 与 raw 都来自这次回调。
    let typed = unsafe { ffi::napi_typeof(env, raw, &mut kind) };
    if typed != ffi::NAPI_OK || kind != ffi::NAPI_NUMBER {
        return Err(type_error(name, index, "a number"));
    }
    let mut out: u32 = 0;
    // SAFETY: env 与 raw 都来自这次回调。
    if unsafe { ffi::napi_get_value_uint32(env, raw, &mut out) } != ffi::NAPI_OK {
        return Err(type_error(name, index, "an unsigned 32-bit integer"));
    }
    Ok(Argument::UInt32(out))
}

/// 把第 index 个 JavaScript 实参按 role 转换。
fn convert(
    env: Env,
    raw: ValueRaw,
    role: Role,
    index: usize,
    name: &str,
) -> Result<Argument, String> {
    match role {
        Role::Environment => Ok(Argument::Environment(env)),
        Role::RawValue => Ok(Argument::Value(raw)),
        Role::Text => read_text(env, raw, index, name),
        Role::Int32 => read_int32(env, raw, index, name),
        Role::UInt32 => read_uint32(env, raw, index, name),
    }
}

/// 一个导出的回调体。
///
/// 表项里的 data 指向它的 Export，所以一个函数服务整张表。
pub unsafe extern "C" fn dispatch(env: Env, info: CallbackInfo) -> ValueRaw {
    // 第一趟只问个数与表项：不给 argv 时引擎只回报实参个数。表项先拿到，失败消息里才写
    // 得出是哪个导出。
    let mut argc = 0usize;
    let mut data: *mut c_void = std::ptr::null_mut();
    // SAFETY: 这一趟不提供缓冲区，引擎不写任何值。
    let probed = unsafe {
        ffi::napi_get_cb_info(
            env,
            info,
            &mut argc,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut data,
        )
    };
    if probed != ffi::NAPI_OK || data.is_null() {
        return throw_error(env, "the arguments could not be read");
    }
    // SAFETY: 表项里的 data 从登记起就是指向 'static Export 的指针。
    let export = unsafe { &*(data as *const Export) };
    // 第二趟把实参填进来；引擎只填它有的那些，也不写出缓冲区。
    let mut slots: [ValueRaw; MAX_SLOTS] = [std::ptr::null_mut(); MAX_SLOTS];
    let mut filled = slots.len();
    // SAFETY: slots 有 MAX_SLOTS 格，引擎至多填这么多。
    let read = unsafe {
        ffi::napi_get_cb_info(
            env,
            info,
            &mut filled,
            slots.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if read != ffi::NAPI_OK {
        let message = format!("{}: the arguments could not be read", export.cpp_name);
        log::warn(log::GLUE, &message);
        return throw_error(env, &message);
    }
    let wanted = slot_count(export);
    if argc < wanted {
        let message = format!("{} needs {wanted} argument(s), got {argc}", export.cpp_name);
        log::warn(log::GLUE, &format!("{}: {message}", export.cpp_name));
        return throw_type_error(env, &message);
    }
    let mut arguments: [Argument; MAX_SLOTS] = [const { Argument::Int32(0) }; MAX_SLOTS];
    let mut filled = 0usize;
    let mut slot = 0usize;
    for role in export.roles {
        let raw = if takes_slot(*role) {
            let value = slots[slot];
            slot += 1;
            value
        } else {
            std::ptr::null_mut()
        };
        match convert(env, raw, *role, filled, export.cpp_name) {
            Ok(argument) => {
                arguments[filled] = argument;
                filled += 1;
            }
            Err(message) => {
                log::warn(log::GLUE, &format!("{}: {message}", export.cpp_name));
                return throw_type_error(env, &message);
            }
        }
    }
    let mut outcome = Outcome::empty();
    if let Some(message) = (export.call)(env, &arguments[..filled], &mut outcome) {
        log::warn(log::GLUE, &format!("{} threw: {message}", export.cpp_name));
        return throw_error(env, message);
    }
    match export.answer {
        Answer::Nothing => {
            let mut empty: ValueRaw = std::ptr::null_mut();
            // SAFETY: env 来自这次回调。
            if unsafe { ffi::napi_get_undefined(env, &mut empty) } != ffi::NAPI_OK {
                return throw_error(env, "the engine refused to build an empty value");
            }
            empty
        }
        Answer::Boolean => {
            let mut out: ValueRaw = std::ptr::null_mut();
            // SAFETY: env 来自这次回调。
            if unsafe { ffi::napi_get_boolean(env, outcome.flag != 0, &mut out) } != ffi::NAPI_OK {
                return throw_error(env, "the engine refused to build a boolean");
            }
            out
        }
        Answer::Value => {
            if outcome.value.is_null() {
                return throw_error(env, "the glue was given no value to answer with");
            }
            outcome.value
        }
    }
}

/// 把一张导出表登记到 exports 上。
///
/// 登记不上时返回 false：一个入口都没有的模块只会表现成没反应，调用方据此终止进程。
pub fn register(env: Env, exports: ValueRaw, table: &'static [Export]) -> bool {
    let mut descriptors = Vec::with_capacity(table.len());
    for export in table {
        descriptors.push(ffi::PropertyDescriptor {
            utf8name: export.js_name.as_ptr().cast::<c_char>(),
            name: std::ptr::null_mut(),
            method: Some(dispatch),
            getter: None,
            setter: None,
            value: std::ptr::null_mut(),
            attributes: ffi::NAPI_DEFAULT_ATTRIBUTES,
            data: (export as *const Export).cast_mut().cast::<c_void>(),
        });
    }
    // SAFETY: 描述符表与表项里的名字都活到进程结束（js_name 是 'static 的那份）。
    let status = unsafe {
        ffi::napi_define_properties(env, exports, descriptors.len(), descriptors.as_ptr())
    };
    status == ffi::NAPI_OK
}
