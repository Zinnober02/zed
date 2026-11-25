//! 把一次文件拖拽交给系统。
//!
//! 发起拖拽这一侧只有 C API，并且必须在拥有 ArkUI 节点的线程上调用。窗口操作正好是在
//! 那条线程上执行的，所以这条命令在那里就地处理，不转给页面。

use std::ffi::CString;

use crate::napi::log;
use crate::napi::ndk;
use crate::napi::surface;

/// 一次拖拽要交给系统的文件。
struct Entry {
    path: String,
}

/// 解析载荷里的 `entries`。
///
/// 载荷由后端拼出来，形状固定，所以这里按名字读字段，不引入一个通用解析器。
fn parse(arg: &[u8]) -> Vec<Entry> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(arg) else {
        log::error(log::Component::Surface, "drag: payload is not JSON");
        return Vec::new();
    };
    let Some(items) = value.get("entries").and_then(|items| items.as_array()) else {
        log::error(log::Component::Surface, "drag: payload has no entries");
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let path = item.get("path")?.as_str()?.to_string();
            Some(Entry { path })
        })
        .collect()
}

/// 一个本地路径在 UDMF 里的写法。
///
/// 拖拽来源给的是文件系统路径，统一数据管理要的是地址，所以补上协议头。
fn file_uri(path: &str) -> String {
    format!("file://{path}")
}

/// 往这次拖拽的数据里加一个文件。失败时已经建出来的东西就地释放，不留给调用方。
///
/// SAFETY: 只用手上这两个对象，都由调用方持有到本函数返回之后。
unsafe fn add_entry(data: *mut ndk::OH_UdmfData, path: &str) -> Result<(), &'static str> {
    let record = unsafe { ndk::OH_UdmfRecord_Create() };
    if record.is_null() {
        return Err("has no record");
    }
    let Ok(text) = CString::new(file_uri(path)) else {
        unsafe { ndk::OH_UdmfRecord_Destroy(record) };
        return Err("holds a NUL");
    };
    let uri = unsafe { ndk::OH_UdsFileUri_Create() };
    if uri.is_null() {
        unsafe { ndk::OH_UdmfRecord_Destroy(record) };
        return Err("has no unified file uri");
    }
    let set = unsafe { ndk::OH_UdsFileUri_SetFileUri(uri, text.as_ptr()) };
    let added = if set == 0 {
        unsafe { ndk::OH_UdmfRecord_AddFileUri(record, uri) }
    } else {
        set
    };
    // 地址已经复制进记录，这一份可以还回去。
    unsafe { ndk::OH_UdsFileUri_Destroy(uri) };
    if added != 0 {
        unsafe { ndk::OH_UdmfRecord_Destroy(record) };
        return Err("was refused");
    }
    // 并进 data 之后记录归它，这一侧不再释放。
    if unsafe { ndk::OH_UdmfData_AddRecord(data, record) } != 0 {
        unsafe { ndk::OH_UdmfRecord_Destroy(record) };
        return Err("could not join the drag");
    }
    Ok(())
}

/// 发起一次拖拽。id 指名窗口，arg 是要拖的文件与起点。
pub fn start(id: &[u8], arg: &[u8], x: f32, y: f32) {
    let Ok(name) = CString::new(id) else {
        log::error(log::Component::Surface, "drag: window id holds a NUL");
        return;
    };
    let node = surface::node_of(&name);
    if node.is_null() {
        log::warn(log::Component::Surface, "drag: the window has no node");
        return;
    }
    let entries = parse(arg);
    if entries.is_empty() {
        log::warn(log::Component::Surface, "drag: nothing to drag");
        return;
    }
    // SAFETY: 下面每一次调用都只在这一段里用它自己刚建出来的对象，建不出来就停。
    unsafe {
        let action = ndk::OH_ArkUI_CreateDragActionWithNode(node);
        if action.is_null() {
            log::error(
                log::Component::Surface,
                "drag: no drag action for this window",
            );
            return;
        }
        let data = ndk::OH_UdmfData_Create();
        if data.is_null() {
            log::error(log::Component::Surface, "drag: no unified data");
            ndk::OH_ArkUI_DragAction_Dispose(action);
            return;
        }
        for entry in &entries {
            // 一条记录要么并进 data，要么在这里被释放。中间任何一步失败都走同一条
            // 收尾，不必逐个分支各写一遍。
            match add_entry(data, &entry.path) {
                Ok(()) => {}
                Err(reason) => log::warn(
                    log::Component::Surface,
                    &format!("drag: {} {reason}", entry.path),
                ),
            }
        }
        if ndk::OH_ArkUI_DragAction_SetData(action, data) != 0 {
            log::error(log::Component::Surface, "drag: the system refused the data");
            ndk::OH_ArkUI_DragAction_Dispose(action);
            ndk::OH_UdmfData_Destroy(data);
            return;
        }
        // 从 SetData 返回之后这份数据归 DragAction，系统在拖拽期间要读它。那次拖拽的
        // 时长由用户决定，所以这一侧不再释放它——释放了系统读到的就是已经还给分配器的
        // 那一块。
        ndk::OH_ArkUI_DragAction_SetPointerId(action, 0);
        ndk::OH_ArkUI_DragAction_SetTouchPointX(action, x);
        ndk::OH_ArkUI_DragAction_SetTouchPointY(action, y);
        let code = ndk::OH_ArkUI_StartDrag(action);
        log::info(
            log::Component::Surface,
            &format!("drag: started entries={} code={code}", entries.len()),
        );
        ndk::OH_ArkUI_DragAction_Dispose(action);
    }
}
