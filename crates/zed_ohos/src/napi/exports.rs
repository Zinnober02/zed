//! 12 个导出，以及它们背后的调用体。
//!
//! 每一行只写一次 C++ 名：JavaScript 名由 glue::js_name 从它派生（首字母小写，其余原样），
//! 现有 ArkTS 代码按那些名字调用。表里的顺序即引擎读到的顺序，与旧导出表一致。

use std::ffi::CStr;
use std::os::raw::c_void;

use crate::napi::ffi::{Env, ValueRaw};
use crate::napi::glue::{self, Answer, Argument, Export, Outcome, Role};
use crate::napi::log;

/// 空串，给"这个位置的实参不是文本"那条走不到的分支用。
static EMPTY: &CStr = unsafe { CStr::from_bytes_with_nul_unchecked(b"\0") };

/// 一个实参的 C 字符串。
///
/// 角色表与调用体在同一条表项里，位置对不上就是表写错了；走到另一条分支时留下日志，
/// 而不是把一个凭空的值交给 C++。
fn text<'a>(argument: &'a Argument, index: usize, caller: &str) -> &'a CStr {
    match argument {
        Argument::Text(value) => value,
        _ => {
            log::error(
                log::GLUE,
                &format!("{caller}: argument {index} is not text; the export table is wrong"),
            );
            EMPTY
        }
    }
}

fn integer(argument: &Argument, index: usize, caller: &str) -> i32 {
    match argument {
        Argument::Int32(value) => *value,
        _ => {
            log::error(
                log::GLUE,
                &format!("{caller}: argument {index} is not an int32; the export table is wrong"),
            );
            0
        }
    }
}

fn unsigned(argument: &Argument, index: usize, caller: &str) -> u32 {
    match argument {
        Argument::UInt32(value) => *value,
        _ => {
            log::error(
                log::GLUE,
                &format!("{caller}: argument {index} is not a uint32; the export table is wrong"),
            );
            0
        }
    }
}

fn value(argument: &Argument) -> ValueRaw {
    match argument {
        Argument::Value(raw) => *raw,
        _ => std::ptr::null_mut(),
    }
}

fn environment(argument: &Argument) -> Env {
    match argument {
        Argument::Environment(env) => *env,
        _ => std::ptr::null_mut(),
    }
}

// ---- 各导出的调用体 --------------------------------------------------------

fn set_root_dir(_env: Env, arguments: &[Argument], _out: &mut Outcome) -> Option<&'static str> {
    let path = text(&arguments[0], 0, "SetRootDir");
    crate::napi::app_env::set_root_dir(path);
    None
}

fn home_exec_usable(_env: Env, _arguments: &[Argument], out: &mut Outcome) -> Option<&'static str> {
    out.flag = i32::from(crate::napi::app_env::home_exec_usable());
    None
}

fn set_frame_rate_range(
    _env: Env,
    arguments: &[Argument],
    _out: &mut Outcome,
) -> Option<&'static str> {
    let min = integer(&arguments[0], 0, "SetFrameRateRange");
    let max = integer(&arguments[1], 1, "SetFrameRateRange");
    let expected = integer(&arguments[2], 2, "SetFrameRateRange");
    crate::napi::frame::set_rate_range(min, max, expected);
    None
}

fn main_surface_taken(
    _env: Env,
    _arguments: &[Argument],
    out: &mut Outcome,
) -> Option<&'static str> {
    out.flag = i32::from(crate::napi::surface::main_taken());
    None
}

fn surface_resized(_env: Env, arguments: &[Argument], _out: &mut Outcome) -> Option<&'static str> {
    let id = text(&arguments[0], 0, "SurfaceResized");
    let width = unsigned(&arguments[1], 1, "SurfaceResized");
    let height = unsigned(&arguments[2], 2, "SurfaceResized");
    crate::napi::surface::resized(id, width, height);
    None
}

fn release_surface(_env: Env, arguments: &[Argument], _out: &mut Outcome) -> Option<&'static str> {
    let id = text(&arguments[0], 0, "ReleaseSurface");
    crate::napi::surface::release(id);
    None
}

fn create_surface(_env: Env, arguments: &[Argument], _out: &mut Outcome) -> Option<&'static str> {
    let id = text(&arguments[2], 2, "CreateSurface");
    crate::napi::surface::create(environment(&arguments[0]), value(&arguments[1]), id);
    None
}

fn set_host_ops(_env: Env, arguments: &[Argument], _out: &mut Outcome) -> Option<&'static str> {
    let id = text(&arguments[1], 1, "SetHostOps");
    crate::napi::host_bridge::set_host_ops(
        environment(&arguments[0]),
        id.to_bytes(),
        value(&arguments[2]),
    );
    None
}

fn release_host(_env: Env, arguments: &[Argument], _out: &mut Outcome) -> Option<&'static str> {
    let id = text(&arguments[0], 0, "ReleaseHost");
    crate::napi::host_bridge::release_host(id.to_bytes());
    None
}

fn host_event(_env: Env, arguments: &[Argument], _out: &mut Outcome) -> Option<&'static str> {
    let kind = integer(&arguments[0], 0, "HostEvent");
    let arg = text(&arguments[1], 1, "HostEvent");
    crate::napi::host_bridge::send(kind, arg.to_bytes());
    None
}

fn set_probe_file(_env: Env, arguments: &[Argument], _out: &mut Outcome) -> Option<&'static str> {
    let path = text(&arguments[0], 0, "SetProbeFile");
    crate::napi::probe::inkstone_probe_set_output_file(path.as_ptr());
    None
}

/// 关窗询问：交回的是一个 promise，答复由平台线程经这个窗口自己的队列结算。
fn should_close_window(
    _env: Env,
    arguments: &[Argument],
    out: &mut Outcome,
) -> Option<&'static str> {
    let id = text(&arguments[1], 1, "ShouldCloseWindow");
    match crate::napi::host_bridge::should_close_window(environment(&arguments[0]), id.to_bytes()) {
        Ok(promise) => {
            out.value = promise;
            None
        }
        Err(message) => Some(message),
    }
}

// ---- 导出表 ----------------------------------------------------------------

/// 角色表：C++ 函数的参数顺序，napi_env 首参也算一格。
const TEXT: Role = Role::Text;
const INT32: Role = Role::Int32;
const UINT32: Role = Role::UInt32;
const RAW: Role = Role::RawValue;
const ENV: Role = Role::Environment;

/// 一次导出的登记项。四个名字都从同一个 C++ 标识符派生。
macro_rules! export {
    ($cpp:ident, $roles:expr, $answer:expr, $call:path) => {
        Export {
            cpp_name: stringify!($cpp),
            js_name: glue::js_name(stringify!($cpp)),
            roles: $roles,
            answer: $answer,
            call: $call,
        }
    };
}

/// 顺序即引擎读到的顺序，与旧导出表逐行一致。
pub static EXPORTS: &[Export] = &[
    export!(SetRootDir, &[TEXT], Answer::Nothing, set_root_dir),
    export!(
        SetFrameRateRange,
        &[INT32, INT32, INT32],
        Answer::Nothing,
        set_frame_rate_range
    ),
    export!(SetHostOps, &[ENV, TEXT, RAW], Answer::Nothing, set_host_ops),
    export!(ReleaseHost, &[TEXT], Answer::Nothing, release_host),
    export!(HostEvent, &[INT32, TEXT], Answer::Nothing, host_event),
    export!(
        ShouldCloseWindow,
        &[ENV, TEXT],
        Answer::Value,
        should_close_window
    ),
    export!(ReleaseSurface, &[TEXT], Answer::Nothing, release_surface),
    export!(
        CreateSurface,
        &[ENV, RAW, TEXT],
        Answer::Nothing,
        create_surface
    ),
    export!(MainSurfaceTaken, &[], Answer::Boolean, main_surface_taken),
    export!(HomeExecUsable, &[], Answer::Boolean, home_exec_usable),
    export!(
        SurfaceResized,
        &[TEXT, UINT32, UINT32],
        Answer::Nothing,
        surface_resized
    ),
    export!(SetProbeFile, &[TEXT], Answer::Nothing, set_probe_file),
];

/// 表项的 data 是 Export 的裸指针；这个名字在这个单元里被提到一次。
const _: fn(*mut c_void) = |_pointer| {};
