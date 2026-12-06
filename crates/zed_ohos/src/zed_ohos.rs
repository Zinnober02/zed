#![cfg(target_env = "ohos")]

//! OHOS entry point for Zed.
//!
//! The ArkTS host creates an XComponent, then calls `ohos_gpui_app_main` with its
//! surface. The shared platform receives the surface, Zed builds its application on it,
//! and the host drives the frames.

mod napi;

use std::ffi::{CStr, c_char, c_void};
use std::path::Path;

use gpui_ohos::LogFn;

/// The interactive shell to hand to the terminal, as an absolute path.
///
/// /system/bin/sh is toybox's POSIX shell and only serves as the fallback for a device
/// that ships no zsh.
fn system_shell() -> &'static str {
    if Path::new("/system/usr/bin/zsh").is_file() {
        "/system/usr/bin/zsh"
    } else {
        "/system/bin/sh"
    }
}

/// Variables this entry point sets for a reason, and which the user's shell must not take
/// back.
///
/// The editor's cache, state and temp directories stay in the sandbox: the application
/// cannot execute anything under the home directory until the user grants that, and
/// language servers have to be executable.
const OWNED_VARIABLES: [&str; 7] = [
    "HOME",
    "SHELL",
    "ZDOTDIR",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "TMPDIR",
    // 用户 rc 里写一个同名的导出，宿主送来的那一份就被静默盖掉，日志里只有 adopted N。
    zed_app::LAUNCH_ARGS_ENV,
];

/// The application's own storage. Everything the editor writes lives below it.
const SANDBOX_ROOT: &str = "/data/storage/el2/base/haps/entry/files";

/// Report one line through the host's logger: these lines are written before the editor
/// installs its own sink, so it is the only one that reaches hilog.
fn host_log(log: LogFn, text: &str) {
    if let Ok(line) = std::ffi::CString::new(format!("{text}\n")) {
        log(line.as_ptr());
    }
}

/// How long the user's startup files may take before the editor gives up on them.
///
/// Giving up costs more than the PATH tools are looked up on: HOME and SHELL are set in
/// the same block, so every directory the editor creates afterwards ends up where the
/// platform defaults put it. A shell that runs brew, a prompt and a TeX path takes about
/// 400ms on an idle device and longer while the device is still settling after boot, so
/// the limit has to leave room for that rather than cut a slow start short.
const SHELL_ENVIRONMENT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(5000);

/// rust 阶段输入内容的指纹，构建脚本算好交过来。
///
/// 宿主用它判断装的库与当前源码是否一致，只看这些文件的内容，与 git HEAD 无关。
const RUST_FINGERPRINT: &str = match option_env!("OHOS_RUST_FP") {
    Some(value) => value,
    None => "unknown",
};

/// 收掉采环境时起的那个 shell，返回一句能记进日志的结论。杀一个已经退出的子进程是
/// ESRCH，不算失败。
fn stop(child: &mut std::process::Child) -> String {
    match child.kill() {
        Ok(()) => "stopped the shell that was still running".to_string(),
        Err(error) => format!("the shell could not be stopped: {error}"),
    }
}

/// Take the environment the user's own shell produces.
///
/// Running an interactive shell and reading back what it reports is how the editor learns
/// the PATH and the variables the startup files build. A shell that hangs leaves the
/// environment as it was.
#[allow(
    clippy::disallowed_methods,
    reason = "runs before any GPUI executor exists; the capture completes synchronously"
)]
fn adopt_user_shell_environment(shell: &str, log: LogFn) {
    let started = std::time::Instant::now();
    // The marker separates the environment from anything the startup files print.
    const MARKER: &str = "__zed_env_below__";
    let mut command = std::process::Command::new(shell);
    command
        // 与上游的 login shell 语义一致：-l 覆盖 zprofile/zlogin，-i 覆盖 zshrc。
        .arg("-l")
        .arg("-i")
        .arg("-c")
        .arg(format!("printf '{MARKER}\\n'; env"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            host_log(
                log,
                &format!("[zed_ohos] the shell {shell} would not start: {error}"),
            );
            return;
        }
    };
    let Some(stdout) = child.stdout.take() else {
        host_log(log, "[zed_ohos] the shell has no output pipe");
        host_log(log, &format!("[zed_ohos] {}", stop(&mut child)));
        return;
    };
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::Read as _;
        let mut reader = stdout;
        let mut buffer = String::new();
        let result = reader.read_to_string(&mut buffer).map(|_| buffer);
        // 这一端是唯一的发送者；接收端提前走了意味着调用方已经放弃这份环境，
        // 那条路上已经有日志，这里不必再记。
        if sender.send(result).is_err() {
            return;
        }
    });
    let deadline = started + SHELL_ENVIRONMENT_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(None) => {
                let stopped = stop(&mut child);
                host_log(log, &format!("[zed_ohos] {stopped}"));
                host_log(
                    log,
                    &format!(
                        "[zed_ohos] the shell did not finish in {}ms; keeping the environment the platform gave",
                        SHELL_ENVIRONMENT_TIMEOUT.as_millis()
                    ),
                );
                return;
            }
            Err(error) => {
                host_log(
                    log,
                    &format!("[zed_ohos] waiting for the shell failed: {error}"),
                );
                return;
            }
        }
    }
    let Ok(Ok(output)) = receiver.recv_timeout(std::time::Duration::from_millis(200)) else {
        host_log(log, "[zed_ohos] the shell produced no readable environment");
        return;
    };
    let Some(answer) = output.rsplit_once(MARKER).map(|(_, after)| after) else {
        host_log(log, "[zed_ohos] the shell printed no environment marker");
        return;
    };
    let mut adopted = 0;
    for line in answer.lines() {
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if name.is_empty() || OWNED_VARIABLES.contains(&name) {
            continue;
        }
        // SAFETY: this runs before the editor starts any thread, so nothing else reads the
        // environment while it changes.
        unsafe { std::env::set_var(name, value) };
        adopted += 1;
    }
    let path = std::env::var("PATH").unwrap_or_default();
    host_log(
        log,
        &format!(
            "[zed_ohos] adopted {adopted} variable(s) from {shell} in {}ms, PATH={path}",
            started.elapsed().as_millis()
        ),
    );
}
/// 一个 surface 的首帧：装上环境、跑起后端主入口。由 surface.rs 调用。
///
/// # Safety
///
/// id 要么为空，要么指向一个以 NUL 结尾的字符串；window 是这个 surface 的 native window。
pub unsafe fn ohos_gpui_app_main(
    id: *const c_char,
    window: *mut c_void,
    width: u32,
    height: u32,
    log: LogFn,
) -> i32 {
    let id = if id.is_null() {
        String::new()
    } else {
        // SAFETY: the host passes a valid, NUL-terminated identifier.
        unsafe { CStr::from_ptr(id) }.to_string_lossy().into_owned()
    };
    host_log(
        log,
        &format!("[zed_ohos] rust fingerprint {RUST_FINGERPRINT}"),
    );
    // SAFETY: called before any other thread exists.
    unsafe {
        // HOME points at the user's own directory rather than the sandbox: every shell and
        // tool the editor starts reads ~/.local/bin and friends out of it. What must stay in
        // the sandbox is named below.
        let sandbox = Path::new(SANDBOX_ROOT);
        let user_home = Path::new("/storage/Users/currentUser");
        std::env::set_var("HOME", user_home);
        // One application owns one sandbox, so the editor's data and configuration sit at
        // its root.
        //
        // set_custom_data_dir panics when it cannot create or resolve the directory, and
        // this runs before the panic hook exists, so creating it here first keeps that case
        // on the logged path below instead of leaving a blank window behind.
        match std::fs::create_dir_all(sandbox) {
            Ok(()) => {
                paths::set_custom_data_dir(SANDBOX_ROOT);
            }
            Err(error) => host_log(
                log,
                &format!(
                    "[zed_ohos] could not create {}: {error}; the editor keeps its default data directory",
                    sandbox.display()
                ),
            ),
        }
        // The cache, state and temp directories are read from these three variables only,
        // so the custom data directory does not move them. They hold programs this
        // application later executes, which is why they belong to the sandbox.
        std::env::set_var("XDG_CACHE_HOME", sandbox.join(".cache"));
        std::env::set_var("XDG_STATE_HOME", sandbox.join(".local/state"));
        std::env::set_var("TMPDIR", sandbox.join(".cache/tmp"));
        for dir in [".cache", ".local/state", ".cache/tmp"] {
            let path = sandbox.join(dir);
            if let Err(error) = std::fs::create_dir_all(&path) {
                host_log(
                    log,
                    &format!("[zed_ohos] could not create {}: {error}", path.display()),
                );
            }
        }
        // The terminal backend falls back to the passwd database for the shell, which holds
        // no entry for an application uid (getpwuid_r answers "not found") and names
        // /bin/false as the shell of every account it does hold; without a shell in the
        // environment no terminal can be started.
        std::env::set_var("SHELL", system_shell());
        // zsh reads ZDOTDIR before HOME, so naming the user's directory here is what
        // makes the .zshrc they configured in the system terminal apply to the terminal
        // in this editor as well.
        if user_home.is_dir() {
            std::env::set_var("ZDOTDIR", user_home);
        }
        // Everything the editor spawns looks for its tools on PATH, and the one the ability
        // starts with carries no package manager: the git panel then asks for "git" and
        // gets ENOENT.
        let user_bin = user_home.join(".harmonybrew/bin");
        if user_bin.is_dir() {
            let path = std::env::var("PATH").unwrap_or_default();
            std::env::set_var("PATH", format!("{}:{path}", user_bin.display()));
        }
        // Everything else comes from the user's own shell: no login shell exists here, so
        // the shell is named outright and told where the startup files are. Child processes
        // need the result within a second of launch, so the capture is bounded.
        adopt_user_shell_environment(system_shell(), log);
        // This git reads no home configuration file, so the environment is the only way to
        // tell it that the repositories under the user's home are fine to touch.
        std::env::set_var("GIT_CONFIG_COUNT", "1");
        std::env::set_var("GIT_CONFIG_KEY_0", "safe.directory");
        std::env::set_var("GIT_CONFIG_VALUE_0", "*");
        // The backend reads the user name with env::var, which fails on a value that is not
        // valid UTF-8 as well as on an absent one.
        if std::env::var("USER").is_err() {
            std::env::set_var("USER", libc::getuid().to_string());
        }
    }

    install_filesystem_bridge();

    gpui_ohos::run_app_on_surface(&id, window, width, height, log, zed_app::run)
}

/// Let the filesystem wrapper reach picked documents through the host.
///
/// The picker hands back `file://docs` URIs and descriptors instead of paths the sandbox
/// can open; `fs::OhosFs` forwards tagged paths here and leaves the rest to the real
/// filesystem.
fn install_filesystem_bridge() {
    // These hop to the UI thread internally: the host bridge enters the ArkUI JavaScript VM.
    fs::set_ohos_fs_bridge(fs::OhosFsBridge {
        list_dir: gpui_ohos::list_picked_dir_async,
        open_file: gpui_ohos::open_picked_file_async,
        read_fd: gpui_ohos::read_picked_file_bytes_async,
        close_fd: gpui_ohos::close_picked_file_async,
        write_fd: gpui_ohos::write_picked_file_bytes_async,
        create_dir: gpui_ohos::create_picked_dir_async,
        remove: gpui_ohos::remove_picked_path_async,
        rename: gpui_ohos::rename_picked_path_async,
        log: gpui_ohos::log_line,
    });
}
