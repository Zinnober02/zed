#![cfg(target_env = "ohos")]

mod ohos;

pub use gpui::*;
pub use ohos::{
    HostOps, LogFn, close_picked_file_async, create_picked_dir_async, current_platform, fields,
    host_event, key_event, key_pre_ime, list_picked_dir_async, log_line, long_press,
    open_picked_file_async, pointer_down, pointer_move, pointer_move_at, pointer_up,
    read_picked_file_bytes_async, remove_picked_path_async, rename_picked_path_async,
    retain_application, root_dir, run_app_on_surface, scale, scroll, set_host_ops, set_root_dir,
    should_close_window, surface_created, surface_destroyed, surface_resized, tick,
    write_picked_file_bytes_async,
};
