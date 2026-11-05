//! 应用的环境：沙箱根目录、家目录的持久化授权，以及家目录里能不能执行程序。
//!
//! 三件事都在页面报上根目录的那一刻完成，因为平台线程还没起来：家目录的授权要在那之前
//! 生效，否则页面就绪前的几秒里家目录的工具全都不可用。

use std::ffi::CStr;
use std::os::raw::{c_char, c_int};

use crate::napi::backend;
use crate::napi::log;

/// 家目录里那份 node。它是应用真正要用的东西，也是"能不能从这里执行"这个问题的答案。
const HOME_NODE: &CStr = c"/storage/Users/currentUser/.harmonybrew/opt/node/bin/node";

/// 授权记录的名字：页面把拿到的 URI 写在这个文件里。
const GRANT_RECORD: &str = "/.home-grant-uri";

/// 授权记录的上限。读到这个长度说明记录比它长，到手的只是一段半截 URI。
const RECORD_LIMIT: usize = 511;

const O_RDWR: c_int = 2;
const STDOUT_FILENO: c_int = 1;
const STDERR_FILENO: c_int = 2;
const WNOHANG: c_int = 1;
const SIGKILL: c_int = 9;
/// 子进程最多等这么久：一个起不来的程序在 exec 就失败了，等它是短的。
const WAIT_STEPS: c_int = 300;
const WAIT_STEP_US: u32 = 10 * 1000;

/// 授权的两项操作：读与写。两个位相加就是 FileShare_OperationMode 的 READ_MODE |
/// WRITE_MODE，头文件里那两个值是 1 与 2。
const MODE_READ_WRITE: u32 = 3;

/// 一个 URI 的授权请求。布局与 filemanagement/fileshare/oh_file_share.h 里的
/// FileShare_PolicyInfo 逐字段相同。
#[repr(C)]
struct PolicyInfo {
    uri: *mut c_char,
    length: u32,
    operation_mode: u32,
}

/// 一条没有被采纳的授权。布局与同一个头里的 FileShare_PolicyErrorResult 相同。
#[repr(C)]
struct PolicyError {
    uri: *mut c_char,
    code: c_int,
    message: *mut c_char,
}

unsafe extern "C" {
    // ---- 授权的激活（libohfileshare.so） ----
    fn OH_FileShare_ActivatePermission(
        policies: *const PolicyInfo,
        policy_num: u32,
        result: *mut *mut PolicyError,
        result_num: *mut u32,
    ) -> c_int;
    fn OH_FileShare_ReleasePolicyErrorResult(errors: *mut PolicyError, error_num: u32);

    // ---- 进程：真跑一次才知道能不能从这里执行 ----
    fn fork() -> c_int;
    fn execv(path: *const c_char, argv: *const *const c_char) -> c_int;
    fn _exit(status: c_int) -> !;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn kill(pid: c_int, signal: c_int) -> c_int;
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn dup2(from: c_int, to: c_int) -> c_int;
    fn usleep(micros: u32) -> c_int;
}

/// 一条记录里的 URI：末尾的空白不属于 URI，页面写的是一行。
fn trim_trailing(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    while end > 0 {
        match line[end - 1] {
            b'\n' | b'\r' | b' ' => end -= 1,
            _ => break,
        }
    }
    &line[..end]
}

/// 打开页面留下的那份家目录授权。
///
/// 持久化的授权存在系统数据库里，重启之后并没有加载进内存：在它被激活之前，那个目录下
/// 的程序起不来，而平台的每一项检查都还报着"已授权"。页面记下了它拿到的 URI，这里把它
/// 激活，就是让授权在应用还没有窗口的时候就能用。
fn activate_home_grant(root: &CStr) {
    let record = format!("{}{}", root.to_string_lossy(), GRANT_RECORD);
    let bytes = match std::fs::read(&record) {
        Ok(bytes) => bytes,
        Err(_) => {
            log::info(
                log::ENV,
                &format!("nothing to activate (no record at {record})"),
            );
            return;
        }
    };
    if bytes.is_empty() {
        log::warn(log::ENV, "the home grant record is empty; not activating");
        return;
    }
    // 记录比缓冲区长说明到手的只是前半段：拿它去激活，要么给一个不存在的路径上了授权，
    // 要么给错了目录，两种都不该悄悄发生。整份读出来之后这个判定仍然按同一个上限做，
    // 因为下游那条入口收的就是定长的一段。
    if bytes.len() > RECORD_LIMIT {
        log::error(
            log::ENV,
            &format!("the home grant record is longer than {RECORD_LIMIT} bytes; not activating"),
        );
        return;
    }
    let mut uri = Vec::with_capacity(bytes.len() + 1);
    uri.extend_from_slice(trim_trailing(&bytes));
    uri.push(0);
    let length = uri.len() - 1;
    let mut policy = PolicyInfo {
        uri: uri.as_mut_ptr().cast(),
        length: length as u32,
        operation_mode: MODE_READ_WRITE,
    };
    let mut errors: *mut PolicyError = std::ptr::null_mut();
    let mut error_count: u32 = 0;
    // SAFETY: policy 指向本地的一块，里面那个指针也活到调用结束；两个输出格都是本地的。
    let code = unsafe {
        OH_FileShare_ActivatePermission(&mut policy, 1, &mut errors, &mut error_count)
    };
    let text = String::from_utf8_lossy(&uri[..length]).into_owned();
    if code == 0 {
        log::info(log::ENV, &format!("home grant activated {text}"));
    } else {
        log::warn(
            log::ENV,
            &format!("home grant activation failed code={code} uri={text}"),
        );
    }
    if !errors.is_null() {
        // SAFETY: 非空时是上面那条入口交回来的一份错误数组，归它自己释放。
        unsafe { OH_FileShare_ReleasePolicyErrorResult(errors, error_count) };
    }
}

/// 记下应用交给的沙箱根目录，激活页面留下的那份家目录授权，并让子进程看到 git 需要的配置。
///
/// HOME 由后端决定：它知道用户的家目录在哪里，而应用的数据留在这个沙箱里。这里拿到的
/// 路径只是沙箱根目录，把它写进 HOME 会让用户装在自己家目录下的东西对每个子进程都不可见。
pub fn set_root_dir(path: &CStr) {
    log::info(log::ENV, &format!("setRootDir {}", path.to_string_lossy()));
    let setter = backend::set_root_dir();
    // SAFETY: path 是调用方给出的、活到本次调用结束的 C 字符串。
    unsafe { setter(path.as_ptr()) };
    // 这台设备自带的 git 不读家目录的配置文件，但认环境里给的配置，而编辑器派生的每个
    // 子进程都会继承它。没有这一条，git 会拒绝碰任何属于用户的仓库——也就是编辑器打开的
    // 每一个仓库。
    set_environment(b"GIT_CONFIG_COUNT", b"1");
    set_environment(b"GIT_CONFIG_KEY_0", b"safe.directory");
    set_environment(b"GIT_CONFIG_VALUE_0", b"*");
    // 子进程是编辑器派生的，不是这里派生的，所以唯一能知道它们会看到什么的方式，就是把
    // 这个进程自己有的那一份报出来。
    let home = crate::napi::ffi::environment(b"HOME");
    log::info(
        log::ENV,
        &format!(
            "setRootDir HOME={}",
            home.as_deref().unwrap_or("(unset)")
        ),
    );
    activate_home_grant(path);
}

/// 写一个环境变量；写不进去只记一行，因为后面那条判断（家目录能不能执行）才是要害。
fn set_environment(name: &[u8], value: &[u8]) {
    if !crate::napi::ffi::set_environment(name, value) {
        log::warn(
            log::ENV,
            &format!(
                "cannot set {}",
                String::from_utf8_lossy(name)
            ),
        );
    }
}

/// 这个安装能不能从用户家目录里执行程序。
///
/// 读一个文件与执行一个是两项不同的权限：决定后者的那份目录授权会被一次重装丢掉，而平台
/// 提供的检查始终报着"已授权"。唯一诚实的答案来自真跑一次，而家目录下的那份 node 正是
/// 应用无论如何都要用的东西。
pub fn home_exec_usable() -> bool {
    // SAFETY: 这一层只在页面报上根目录时调用一次；fork 之后子进程里只做系统调用。
    let child = unsafe { fork() };
    if child == 0 {
        // SAFETY: 子进程里不做任何分配，只调 async-signal-safe 的那几个。
        unsafe {
            let null = open(c"/dev/null".as_ptr(), O_RDWR);
            if null >= 0 {
                dup2(null, STDOUT_FILENO);
                dup2(null, STDERR_FILENO);
            }
            let argv = [
                HOME_NODE.as_ptr(),
                c"--version".as_ptr(),
                std::ptr::null::<c_char>(),
            ];
            execv(HOME_NODE.as_ptr(), argv.as_ptr());
            _exit(127);
        }
    }
    if child < 0 {
        log::warn(log::ENV, "cannot start a probe process; exec unusable");
        return false;
    }
    let mut usable = false;
    let mut status: c_int = 0;
    let mut waited: c_int = 0;
    while waited < WAIT_STEPS {
        // SAFETY: child 是一个还没被回收的子进程，status 是本地的。
        let done = unsafe { waitpid(child, &mut status, WNOHANG) };
        if done == child {
            // 正常退出且状态为 0 才算跑起来了；被信号打死说明它连 exec 都没过。
            usable = status & 0x7F == 0 && (status >> 8) & 0xFF == 0;
            break;
        }
        if done < 0 {
            break;
        }
        // SAFETY: 只是让出这一小段时间。
        unsafe { usleep(WAIT_STEP_US) };
        waited += 10;
    }
    if !usable {
        // SAFETY: child 没有正常结束，先杀掉再回收，否则它会留下一个僵尸。
        unsafe {
            kill(child, SIGKILL);
            waitpid(child, &mut status, 0);
        }
    }
    usable
}

// ---- 交给 C++ 侧与导出层的入口 -------------------------------------------------
//
// 导出层直接调这两个函数：services/app_env.cpp 已经不存在，这两个就是那两条入口本身。

/// setRootDir 的 C 入口。
#[unsafe(no_mangle)]
pub extern "C" fn inkstone_app_set_root_dir(path: *const c_char) {
    if path.is_null() {
        return;
    }
    // SAFETY: 调用方给的是 NUL 结尾的 C 字符串。
    set_root_dir(unsafe { CStr::from_ptr(path) });
}

/// homeExecUsable 的 C 入口：非零表示可用。
#[unsafe(no_mangle)]
pub extern "C" fn inkstone_app_home_exec_usable() -> c_int {
    c_int::from(home_exec_usable())
}
