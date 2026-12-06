//! 应用的环境：沙箱根目录、家目录的持久化授权，以及家目录里能不能执行程序。
//!
//! 三件事都在页面报上根目录的那一刻完成，因为平台线程还没起来。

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
/// 持久化的授权存在系统数据库里，重启之后并没有加载进内存，在它被激活之前那个目录下的
/// 程序起不来，而平台的每一项检查都还报着已授权。
fn activate_home_grant(root: &CStr) {
    let record = format!("{}{}", root.to_string_lossy(), GRANT_RECORD);
    let bytes = match std::fs::read(&record) {
        Ok(bytes) => bytes,
        Err(_) => {
            log::info(
                log::Component::Env,
                &format!("nothing to activate (no record at {record})"),
            );
            return;
        }
    };
    if bytes.is_empty() {
        log::warn(
            log::Component::Env,
            "the home grant record is empty; not activating",
        );
        return;
    }
    // 记录比缓冲区长说明到手的只是前半段：拿它去激活会给一个不存在的路径上了授权。下游
    // 那条入口收的就是定长的一段。
    if bytes.len() > RECORD_LIMIT {
        log::error(
            log::Component::Env,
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
    let code =
        unsafe { OH_FileShare_ActivatePermission(&mut policy, 1, &mut errors, &mut error_count) };
    let text = String::from_utf8_lossy(&uri[..length]).into_owned();
    if code == 0 {
        log::info(log::Component::Env, &format!("home grant activated {text}"));
    } else {
        log::warn(
            log::Component::Env,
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
/// 这里拿到的路径只是沙箱根目录，把它写进 HOME 会让用户装在自己家目录下的东西对每个
/// 子进程都不可见。
pub fn set_root_dir(path: &CStr) {
    log::info(
        log::Component::Env,
        &format!("setRootDir {}", path.to_string_lossy()),
    );
    backend::ohos_gpui_set_root_dir(path.as_ptr());
    // 这台设备自带的 git 不读家目录的配置文件，但认环境里给的配置。没有这一条，git 会
    // 拒绝碰任何属于用户的仓库。
    set_environment(b"GIT_CONFIG_COUNT", b"1");
    set_environment(b"GIT_CONFIG_KEY_0", b"safe.directory");
    set_environment(b"GIT_CONFIG_VALUE_0", b"*");
    // 子进程是编辑器派生的，唯一能知道它们会看到什么的方式就是把这个进程自己有的那一份
    // 报出来。
    let home = crate::napi::ffi::environment(b"HOME");
    log::info(
        log::Component::Env,
        &format!("setRootDir HOME={}", home.as_deref().unwrap_or("(unset)")),
    );
    activate_home_grant(path);
}

/// 把宿主转来的命令行参数放进程环境，编辑器启动时从那里读。
///
/// 这个进程是 ability，argv 属于宿主，用户敲的那几个词到不了编辑器。宿主从 `aa start` 的
/// 参数里取出来，用制表符连成一串送进这里。参数里有制表符会被宿主先挡掉，所以这里不用再
/// 分转义与分隔符。
pub fn set_launch_args(args: &CStr) {
    let value = args.to_bytes();
    log::info(
        log::Component::Env,
        &format!("setLaunchArgs {}", args.to_string_lossy()),
    );
    set_environment(LAUNCH_ARGS_ENV, value);
}

/// 编辑器读这个变量，读法与写法的约定在 `zed::parse_args` 那边。
const LAUNCH_ARGS_ENV: &[u8] = b"INKSTONE_LAUNCH_ARGS";

/// 写一个环境变量；写不进去只记一行，因为后面那条判断（家目录能不能执行）才是要害。
fn set_environment(name: &[u8], value: &[u8]) {
    if !crate::napi::ffi::set_environment(name, value) {
        log::warn(
            log::Component::Env,
            &format!("cannot set {}", String::from_utf8_lossy(name)),
        );
    }
}

/// 这个安装能不能从用户家目录里执行程序。
///
/// 读一个文件与执行一个是两项不同的权限，决定后者的那份目录授权会被一次重装丢掉，而平台
/// 提供的检查始终报着已授权。唯一可靠的答案来自真跑一次。
pub fn home_exec_usable() -> bool {
    // SAFETY: 这一层只在页面报上根目录时调用一次；fork 之后子进程里只做系统调用。
    let child = unsafe { libc::fork() };
    if child == 0 {
        // SAFETY: 子进程里不做任何分配，只调 async-signal-safe 的那几个。
        unsafe {
            let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
            if null >= 0 {
                libc::dup2(null, libc::STDOUT_FILENO);
                libc::dup2(null, libc::STDERR_FILENO);
            }
            let argv = [
                HOME_NODE.as_ptr(),
                c"--version".as_ptr(),
                std::ptr::null::<c_char>(),
            ];
            libc::execv(HOME_NODE.as_ptr(), argv.as_ptr());
            libc::_exit(127);
        }
    }
    if child < 0 {
        log::warn(
            log::Component::Env,
            "cannot start a probe process; exec unusable",
        );
        return false;
    }
    let mut usable = false;
    let mut status: c_int = 0;
    let mut waited: c_int = 0;
    while waited < WAIT_STEPS {
        // SAFETY: child 是一个还没被回收的子进程，status 是本地的。
        let done = unsafe { libc::waitpid(child, &mut status, libc::WNOHANG) };
        if done == child {
            // 正常退出且状态为 0 才算跑起来了；被信号打死说明它连 exec 都没过。
            usable = status & 0x7F == 0 && (status >> 8) & 0xFF == 0;
            break;
        }
        if done < 0 {
            break;
        }
        // SAFETY: 只是让出这一小段时间。
        unsafe { libc::usleep(WAIT_STEP_US) };
        waited += 10;
    }
    if !usable {
        // SAFETY: child 没有正常结束，先杀掉再回收，否则它会留下一个僵尸。
        unsafe {
            libc::kill(child, libc::SIGKILL);
            libc::waitpid(child, &mut status, 0);
        }
    }
    usable
}
