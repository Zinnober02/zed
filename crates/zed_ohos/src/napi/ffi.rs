//! N-API 与 C++ 侧剩下的那些入口的声明。
//!
//! 这一层不引第三方 crate：需要的 N-API 函数不到四十个，手写声明与用生成的绑定一样短，
//! 而生成的绑定会把「只要链接 libace_napi.z」这条约束藏起来。C++ 侧剩下的入口只剩
//! platform/napi_bridge.cpp 里的那一行日志。

use core::ffi::{c_char, c_int, c_void};
use std::ffi::CString;

pub type Env = *mut c_void;
pub type ValueRaw = *mut c_void;
pub type CallbackInfo = *mut c_void;

/// napi_status：napi_ok 是 0。
pub const NAPI_OK: c_int = 0;

/// napi_valuetype 里这一层用到的两个。
pub const NAPI_NUMBER: c_int = 3;
pub const NAPI_STRING: c_int = 4;

unsafe impl Sync for NapiModule {}
unsafe impl Send for NapiModule {}

/// napi_module 的布局：与 NDK 的 node_api.h 一致。
#[repr(C)]
pub struct NapiModule {
    pub version: c_int,
    pub flags: u32,
    pub filename: *const c_char,
    pub register_func: Option<unsafe extern "C" fn(Env, ValueRaw) -> ValueRaw>,
    pub modname: *const c_char,
    pub priv_data: *mut c_void,
    pub reserved: [*mut c_void; 4],
}

/// napi_property_descriptor 的布局：与 NDK 的 js_native_api_types.h 一致。
#[repr(C)]
pub struct PropertyDescriptor {
    pub utf8name: *const c_char,
    pub name: ValueRaw,
    pub method: Option<unsafe extern "C" fn(Env, CallbackInfo) -> ValueRaw>,
    pub getter: Option<unsafe extern "C" fn(Env, CallbackInfo) -> ValueRaw>,
    pub setter: Option<unsafe extern "C" fn(Env, CallbackInfo) -> ValueRaw>,
    pub value: ValueRaw,
    pub attributes: c_int,
    pub data: *mut c_void,
}

/// 属性的标志：napi_default 是 0，与导出层原来交的一样。
pub const NAPI_DEFAULT_ATTRIBUTES: c_int = 0;

/// napi_threadsafe_function_call_mode：非阻塞投递。
pub const NAPI_TSFN_NONBLOCKING: c_int = 0;
/// napi_threadsafe_function_release_mode：交还这个线程的引用。
pub const NAPI_TSFN_RELEASE: c_int = 0;

/// 线程安全队列的回调：引擎在这个环境的线程上执行它。
pub type ThreadsafeCallback = unsafe extern "C" fn(Env, ValueRaw, *mut c_void, *mut c_void);

unsafe extern "C" {
    pub fn napi_module_register(module: *const NapiModule);
    pub fn napi_create_int32(env: Env, value: i32, result: *mut ValueRaw) -> c_int;
    pub fn napi_create_string_utf8(
        env: Env,
        text: *const c_char,
        length: usize,
        result: *mut ValueRaw,
    ) -> c_int;
    pub fn napi_get_global(env: Env, result: *mut ValueRaw) -> c_int;
    pub fn napi_call_function(
        env: Env,
        recv: ValueRaw,
        function: ValueRaw,
        argc: usize,
        argv: *const ValueRaw,
        result: *mut ValueRaw,
    ) -> c_int;
    pub fn napi_create_reference(
        env: Env,
        value: ValueRaw,
        count: u32,
        result: *mut *mut c_void,
    ) -> c_int;
    pub fn napi_delete_reference(env: Env, reference: *mut c_void) -> c_int;
    pub fn napi_create_threadsafe_function(
        env: Env,
        function: ValueRaw,
        async_resource: ValueRaw,
        async_resource_name: ValueRaw,
        max_queue_size: usize,
        initial_thread_count: usize,
        thread_finalize_data: *mut c_void,
        thread_finalize_cb: *mut c_void,
        context: *mut c_void,
        call_js_cb: *mut c_void,
        result: *mut *mut c_void,
    ) -> c_int;
    pub fn napi_release_threadsafe_function(queue: *mut c_void, mode: c_int) -> c_int;
    pub fn napi_call_threadsafe_function(
        queue: *mut c_void,
        data: *mut c_void,
        mode: c_int,
    ) -> c_int;
    pub fn napi_create_function(
        env: Env,
        name: *const c_char,
        length: usize,
        callback: Option<unsafe extern "C" fn(Env, CallbackInfo) -> ValueRaw>,
        data: *mut c_void,
        result: *mut ValueRaw,
    ) -> c_int;
    pub fn napi_create_promise(
        env: Env,
        deferred: *mut *mut c_void,
        promise: *mut ValueRaw,
    ) -> c_int;
    pub fn napi_resolve_deferred(env: Env, deferred: *mut c_void, value: ValueRaw) -> c_int;
    pub fn napi_define_properties(
        env: Env,
        object: ValueRaw,
        count: usize,
        descriptors: *const PropertyDescriptor,
    ) -> c_int;
    pub fn napi_get_cb_info(
        env: Env,
        info: CallbackInfo,
        argc: *mut usize,
        argv: *mut ValueRaw,
        this_arg: *mut ValueRaw,
        data: *mut *mut c_void,
    ) -> c_int;
    pub fn napi_typeof(env: Env, value: ValueRaw, result: *mut c_int) -> c_int;
    pub fn napi_get_value_int32(env: Env, value: ValueRaw, result: *mut i32) -> c_int;
    pub fn napi_get_value_uint32(env: Env, value: ValueRaw, result: *mut u32) -> c_int;
    pub fn napi_get_value_string_utf8(
        env: Env,
        value: ValueRaw,
        buffer: *mut c_char,
        size: usize,
        copied: *mut usize,
    ) -> c_int;
    pub fn napi_get_undefined(env: Env, result: *mut ValueRaw) -> c_int;
    pub fn napi_get_boolean(env: Env, value: bool, result: *mut ValueRaw) -> c_int;
    pub fn napi_throw_error(env: Env, code: *const c_char, message: *const c_char) -> c_int;
    pub fn napi_throw_type_error(env: Env, code: *const c_char, message: *const c_char) -> c_int;
}

/// dladdr 在 libc.so 里；Dl_info 的布局与 NDK 的 dlfcn.h 一致。
#[repr(C)]
pub struct DlInfo {
    pub filename: *const c_char,
    pub base: *mut c_void,
    pub symbol_name: *const c_char,
    pub symbol_address: *mut c_void,
}

pub const R_OK: c_int = 4;

unsafe extern "C" {
    pub fn dladdr(address: *const c_void, info: *mut DlInfo) -> c_int;
    pub fn access(path: *const c_char, mode: c_int) -> c_int;
    pub fn getenv(name: *const c_char) -> *const c_char;
    pub fn setenv(name: *const c_char, value: *const c_char, overwrite: c_int) -> c_int;
}

/// 就地终止进程。只有 fatal::stop 该调它：其余失败都还能继续。
pub fn abort_now() -> ! {
    std::process::abort()
}

/// 一个环境变量的值；没有时给 None。
pub fn environment(name: &[u8]) -> Option<String> {
    let Ok(key) = CString::new(name) else {
        return None;
    };
    // SAFETY: key 是本进程里刚建好的 C 字符串。
    let value = unsafe { getenv(key.as_ptr()) };
    if value.is_null() {
        return None;
    }
    // SAFETY: 非空时指向进程环境里那一格的 C 字符串。
    Some(
        unsafe { std::ffi::CStr::from_ptr(value) }
            .to_string_lossy()
            .into_owned(),
    )
}

/// 写一个环境变量，覆盖已有的那个。
pub fn set_environment(name: &[u8], value: &[u8]) -> bool {
    let (Ok(key), Ok(text)) = (CString::new(name), CString::new(value)) else {
        return false;
    };
    // SAFETY: 两个名字都是本进程里刚建好的 C 字符串。
    unsafe { setenv(key.as_ptr(), text.as_ptr(), 1) == 0 }
}
