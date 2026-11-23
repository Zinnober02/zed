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
fn file_uri(path: &str) -> String {
    if path.starts_with("file://") {
        path.to_string()
    } else {
        format!("file://{path}")
    }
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
            let record = ndk::OH_UdmfRecord_Create();
            if record.is_null() {
                log::warn(log::Component::Surface, "drag: no record for an entry");
                continue;
            }
            let uri = ndk::OH_UdsFileUri_Create();
            let Ok(text) = CString::new(file_uri(&entry.path)) else {
                log::warn(log::Component::Surface, "drag: the path holds a NUL");
                ndk::OH_UdmfRecord_Destroy(record);
                continue;
            };
            let set = if uri.is_null() {
                log::warn(log::Component::Surface, "drag: no unified file uri");
                ndk::OH_UdmfRecord_Destroy(record);
                continue;
            } else {
                ndk::OH_UdsFileUri_SetFileUri(uri, text.as_ptr())
            };
            let added = if set == 0 {
                ndk::OH_UdmfRecord_AddFileUri(record, uri)
            } else {
                set
            };
            ndk::OH_UdsFileUri_Destroy(uri);
            if added != 0 {
                log::warn(
                    log::Component::Surface,
                    &format!("drag: {} was refused code={added}", entry.path),
                );
                ndk::OH_UdmfRecord_Destroy(record);
                continue;
            }
            // 记录交出去之后由 data 拥有，不再由这一侧释放。
            if ndk::OH_UdmfData_AddRecord(data, record) != 0 {
                log::warn(
                    log::Component::Surface,
                    &format!("drag: {} could not join the drag", entry.path),
                );
                ndk::OH_UdmfRecord_Destroy(record);
            }
        }
        if ndk::OH_ArkUI_DragAction_SetData(action, data) != 0 {
            log::error(log::Component::Surface, "drag: the system refused the data");
            ndk::OH_ArkUI_DragAction_Dispose(action);
            ndk::OH_UdmfData_Destroy(data);
            return;
        }
        ndk::OH_ArkUI_DragAction_SetPointerId(action, 0);
        ndk::OH_ArkUI_DragAction_SetTouchPointX(action, x);
        ndk::OH_ArkUI_DragAction_SetTouchPointY(action, y);
        let code = ndk::OH_ArkUI_StartDrag(action);
        log::info(
            log::Component::Surface,
            &format!("drag: started entries={} code={code}", entries.len()),
        );
        ndk::OH_ArkUI_DragAction_Dispose(action);
        ndk::OH_UdmfData_Destroy(data);
    }
}
