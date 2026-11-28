//! 把一次文件拖拽交给系统。
//!
//! 发起拖拽只有 C API，并且必须在拥有 ArkUI 节点的线程上调用。窗口操作正好在那条线程上
//! 执行，所以这条命令就地处理，不转给页面。

use std::ffi::{CStr, CString};

use crate::napi::log;
use crate::napi::ndk;
use crate::napi::surface;

/// 跟手图的边长，单位是像素。
const PREVIEW_SIDE: f32 = 96.0;

/// 跟手图的圆角半径。
const PREVIEW_RADIUS: f32 = 18.0;

/// 一次拖拽要交给系统的文件。
struct Entry {
    path: String,
    is_dir: bool,
}

/// 解析载荷里的 `entries`。载荷由后端拼出来，形状固定，按名字读字段即可。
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
            let is_dir = item
                .get("is_dir")
                .and_then(|flag| flag.as_bool())
                .unwrap_or(false);
            Some(Entry { path, is_dir })
        })
        .collect()
}

/// 一个沙箱路径在 UDMF 里的写法。
///
/// 系统给的格式是 `file://<bundleName>/<path>`，其中路径还要按 URI 规则编码；自己拼出来
/// 的那一份既没有属主也绕过了编码，接收方认不出它属于谁，也就不会为它建立访问授权。
fn file_uri(path: &str) -> Option<String> {
    let Ok(text) = CString::new(path) else {
        return None;
    };
    let mut out: *mut std::os::raw::c_char = std::ptr::null_mut();
    // SAFETY: text 活到调用结束，输出格是本地的一块，交回来的字符串归调用方释放。
    let code =
        unsafe { ndk::OH_FileUri_GetUriFromPath(text.as_ptr(), path.len() as u32, &mut out) };
    if code != 0 || out.is_null() {
        return None;
    }
    // SAFETY: 非空时是一段由 C 分配器给出的 NUL 结尾字符串。
    let owned = unsafe { CStr::from_ptr(out) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: 同一个分配器的 free，上面那段就是它给的。
    unsafe { libc::free(out.cast()) };
    Some(owned)
}

/// 一个点是否落在圆角矩形里。
///
/// 四个角各是一个半径为 `radius` 的四分之一圆，把点夹到内侧矩形的边上再比距离，
/// 得到的就是这张圆角矩形的内部。
fn inside_rounded(x: f32, y: f32, side: f32, radius: f32) -> bool {
    let nearest_x = x.clamp(radius, side - radius);
    let nearest_y = y.clamp(radius, side - radius);
    let dx = x - nearest_x;
    let dy = y - nearest_y;
    dx * dx + dy * dy <= radius * radius
}

/// 造一张拖拽时跟着指针走的位图。
///
/// 系统拿不到这张图时只记一行 shadowInfo 为空，拖拽照样开始，用户却看不到有东西被
/// 拖起来。图形本身不是重点，重点是它给出了跟手点的度量基准：SetTouchPointX/Y 量的
/// 是这一点相对它的左上角。
///
/// 目录画成暖色，文件画成冷色，两者在拖动时一眼可辨。
unsafe fn build_preview(is_dir: bool) -> *mut ndk::OH_PixelmapNative {
    let side = PREVIEW_SIDE as u32;
    let (red, green, blue) = if is_dir {
        (0xF5u8, 0xA5u8, 0x42u8)
    } else {
        (0x4Fu8, 0x8Du8, 0xF7u8)
    };
    let mut pixels = vec![0u8; (side * side * 4) as usize];
    for y in 0..side {
        for x in 0..side {
            let centre_x = x as f32 + 0.5;
            let centre_y = y as f32 + 0.5;
            let index = ((y * side + x) * 4) as usize;
            if !inside_rounded(centre_x, centre_y, PREVIEW_SIDE, PREVIEW_RADIUS) {
                continue;
            }
            // 边缘一圈提亮，圆角处才看得出边界。
            let edge = !inside_rounded(centre_x, centre_y, PREVIEW_SIDE, PREVIEW_RADIUS - 2.0);
            let (r, g, b) = if edge {
                (0xFFu8, 0xFFu8, 0xFFu8)
            } else {
                (red, green, blue)
            };
            pixels[index] = r;
            pixels[index + 1] = g;
            pixels[index + 2] = b;
            pixels[index + 3] = 0xFF;
        }
    }

    let mut options = std::ptr::null_mut();
    if unsafe { ndk::OH_PixelmapInitializationOptions_Create(&mut options) } != ndk::IMAGE_SUCCESS {
        log::error(log::Component::Surface, "drag: no pixelmap options");
        return std::ptr::null_mut();
    }
    let configured = unsafe {
        ndk::OH_PixelmapInitializationOptions_SetWidth(options, side)
            | ndk::OH_PixelmapInitializationOptions_SetHeight(options, side)
            | ndk::OH_PixelmapInitializationOptions_SetSrcPixelFormat(
                options,
                ndk::PIXEL_FORMAT_RGBA_8888,
            )
            | ndk::OH_PixelmapInitializationOptions_SetAlphaType(
                options,
                ndk::PIXELMAP_ALPHA_TYPE_OPAQUE,
            )
    };
    if configured != ndk::IMAGE_SUCCESS {
        log::error(
            log::Component::Surface,
            "drag: the pixelmap options were refused",
        );
        unsafe { ndk::OH_PixelmapInitializationOptions_Release(options) };
        return std::ptr::null_mut();
    }

    let mut preview = std::ptr::null_mut();
    let built = unsafe {
        ndk::OH_PixelmapNative_CreatePixelmap(
            pixels.as_mut_ptr(),
            pixels.len(),
            options,
            &mut preview,
        )
    };
    // 像素已经复制进 pixelmap，这一份可以还回去。
    unsafe { ndk::OH_PixelmapInitializationOptions_Release(options) };
    if built != ndk::IMAGE_SUCCESS {
        log::error(
            log::Component::Surface,
            &format!("drag: no preview pixelmap, code={built}"),
        );
        return std::ptr::null_mut();
    }
    preview
}

/// 一次已经交给系统、还没结束的拖拽所持有的东西。
///
/// StartDrag 只把请求交出去，系统过一会儿才回来读那份数据，读完还要拿跟手图做落入动画；
/// 这期间 DragAction、它持有的数据与那张图都必须活着。
struct Pending {
    action: *mut ndk::ArkUI_DragAction,
    preview: *mut ndk::OH_PixelmapNative,
    /// 装跟手图的数组。SetPixelMaps 收的是数组指针而不是拷贝，数组本身留在栈上的话，
    /// 系统再去读就是一块已经还给调用栈的内存，画面取不到 alpha。
    previews: Box<[*mut ndk::OH_PixelmapNative]>,
    /// 每一条记录的文件地址对象。记录存下的也是指针，AddFileUri 之后销毁它，系统序列化
    /// 数据时读到的就是一个悬空地址。
    uris: Vec<*mut ndk::OH_UdsFileUri>,
}

// 结束通知不在发起拖拽的那条线程上进来，这一份要跨线程交回。
//
// SAFETY: 跨线程移动的只是两个地址，回调里不解引用它们，只把盒子挪进 RETIRED；真正
// 碰这两个对象的解注册与释放都在发起拖拽的 ArkUI 线程上做，不会有两个线程同时用。
unsafe impl Send for Pending {}

/// 上一次拖拽留下的东西，等下一次拖拽开始时才收。
///
/// 系统没有任何回调告诉我们落入动画什么时候放完，结束通知到得太早：那一刻它还要用
/// action 与跟手图做回落。下一次拖拽开始是唯一能确定上一份彻底没用的时刻，所以这两样
/// 一直留到那时。最多只留一份。
static RETIRED: std::sync::Mutex<Option<Pending>> = std::sync::Mutex::new(None);

/// 收走上一份。
///
/// SAFETY: 只在发起拖拽的 ArkUI 线程上调用，与 RETIRED 的写入是同一个线程。
unsafe fn release_retired() {
    let previous = {
        let mut slot = match RETIRED.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        slot.take()
    };
    let Some(previous) = previous else {
        return;
    };
    unsafe { discard(previous) };
}

/// 还回一份拖拽持有的全部对象。
///
/// SAFETY: 调用方保证这一份已经没人用了。
unsafe fn discard(held: Pending) {
    unsafe {
        ndk::OH_ArkUI_DragAction_Dispose(held.action);
        if !held.preview.is_null() {
            ndk::OH_PixelmapNative_Release(held.preview);
        }
        for uri in &held.uris {
            ndk::OH_UdsFileUri_Destroy(*uri);
        }
        // 数组里没有要还给系统的东西，但它的内存必须活到 DragAction 释放之后，所以放在
        // 最后一步显式丢弃。
        drop(held.previews);
    }
}

/// 系统通知拖拽发起或结束时进来。
///
/// 结束那一次只解注册并把这一份挪进 RETIRED。action 与跟手图的释放要等到系统把落入
/// 动画放完，而那之后再也没有回调，只能留到下一次拖拽。
unsafe extern "C" fn on_status(
    info: *mut ndk::ArkUI_DragAndDropInfo,
    user_data: *mut std::ffi::c_void,
) {
    if info.is_null() || user_data.is_null() {
        return;
    }
    let status = unsafe { ndk::OH_ArkUI_DragAndDropInfo_GetDragStatus(info) };
    if status != ndk::ARKUI_DRAG_STATUS_ENDED {
        return;
    }
    let pending = unsafe { Box::from_raw(user_data as *mut Pending) };
    unsafe { ndk::OH_ArkUI_DragAction_UnregisterStatusListener(pending.action) };
    let previous = {
        let mut slot = match RETIRED.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        slot.replace(*pending)
    };
    // 连着拖第二次时上一份还没被下一次开始收走，这里替它收。
    if let Some(previous) = previous {
        unsafe { discard(previous) };
    }
    log::info(log::Component::Surface, "drag: ended");
}

/// 往这次拖拽的数据里加一个文件。失败时已经建出来的东西就地释放。
///
/// 成功时把文件地址对象留在 `uris` 里：记录存的是它的指针，要一直活到系统把数据序列化
/// 完。
///
/// SAFETY: 只用手上这两个对象，都由调用方持有到本函数返回之后。
unsafe fn add_entry(
    data: *mut ndk::OH_UdmfData,
    entry: &Entry,
    uris: &mut Vec<*mut ndk::OH_UdsFileUri>,
) -> Result<(), &'static str> {
    let record = unsafe { ndk::OH_UdmfRecord_Create() };
    if record.is_null() {
        return Err("has no record");
    }
    let Some(address) = file_uri(&entry.path) else {
        unsafe { ndk::OH_UdmfRecord_Destroy(record) };
        return Err("could not be turned into a uri");
    };
    let Ok(text) = CString::new(address) else {
        unsafe { ndk::OH_UdmfRecord_Destroy(record) };
        return Err("holds a NUL");
    };
    let uri = unsafe { ndk::OH_UdsFileUri_Create() };
    if uri.is_null() {
        unsafe { ndk::OH_UdmfRecord_Destroy(record) };
        return Err("has no unified file uri");
    }
    let set = unsafe { ndk::OH_UdsFileUri_SetFileUri(uri, text.as_ptr()) };
    let typed = if set == 0 {
        let kind = if entry.is_dir {
            c"general.folder"
        } else {
            c"general.file"
        };
        unsafe { ndk::OH_UdsFileUri_SetFileType(uri, kind.as_ptr()) }
    } else {
        set
    };
    let added = if typed == 0 {
        unsafe { ndk::OH_UdmfRecord_AddFileUri(record, uri) }
    } else {
        typed
    };
    if added != 0 {
        unsafe {
            ndk::OH_UdsFileUri_Destroy(uri);
            ndk::OH_UdmfRecord_Destroy(record);
        }
        return Err("was refused");
    }
    // 并进 data 之后记录归它，这一侧不再释放。
    if unsafe { ndk::OH_UdmfData_AddRecord(data, record) } != 0 {
        unsafe {
            ndk::OH_UdsFileUri_Destroy(uri);
            ndk::OH_UdmfRecord_Destroy(record);
        }
        return Err("could not join the drag");
    }
    uris.push(uri);
    Ok(())
}

/// 发起一次拖拽。id 指名窗口，arg 是要拖的文件。
pub fn start(id: &[u8], arg: &[u8]) {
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
        // 上一次的那一份到这里才确定没用了：系统早已把它的落入动画放完。
        release_retired();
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
        let mut uris: Vec<*mut ndk::OH_UdsFileUri> = Vec::with_capacity(entries.len());
        for entry in &entries {
            // 一条记录要么并进 data，要么在这里被释放，中间任何一步失败都走同一条收尾。
            match add_entry(data, entry, &mut uris) {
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
            for uri in &uris {
                ndk::OH_UdsFileUri_Destroy(*uri);
            }
            return;
        }
        // 从 SetData 返回之后这份数据归 DragAction，系统在拖拽期间要读它；这一侧不再
        // 释放，释放了系统读到的就是已经还给分配器的那一块。
        let preview = build_preview(entries[0].is_dir);
        let mut previews: Box<[*mut ndk::OH_PixelmapNative]> = Box::new([preview]);
        if preview.is_null() {
            log::warn(log::Component::Surface, "drag: carrying no preview");
        } else if ndk::OH_ArkUI_DragAction_SetPixelMaps(action, previews.as_mut_ptr(), 1) != 0 {
            log::warn(log::Component::Surface, "drag: the preview was refused");
        }
        let pending = Box::into_raw(Box::new(Pending {
            action,
            preview,
            previews,
            uris,
        }));
        let registered = ndk::OH_ArkUI_DragAction_RegisterStatusListener(
            action,
            pending as *mut std::ffi::c_void,
            Some(on_status),
        );
        if registered != 0 {
            // 没有结束通知就永远不会有人释放这两样东西，而一次拖拽最长也就几秒，
            // 与其把一份没人持有的内存留到进程结束，不如这一次不起来。
            log::error(
                log::Component::Surface,
                &format!("drag: no status listener, code={registered}"),
            );
            discard(*Box::from_raw(pending));
            return;
        }
        ndk::OH_ArkUI_DragAction_SetPointerId(action, 0);
        // 跟手点是光标在那张图上的位置，给中心就等于让图跟着光标居中走。
        ndk::OH_ArkUI_DragAction_SetTouchPointX(action, PREVIEW_SIDE / 2.0);
        ndk::OH_ArkUI_DragAction_SetTouchPointY(action, PREVIEW_SIDE / 2.0);
        let code = ndk::OH_ArkUI_StartDrag(action);
        log::info(
            log::Component::Surface,
            &format!(
                "drag: started entries={} preview={} code={code}",
                entries.len(),
                !preview.is_null()
            ),
        );
        if code != 0 {
            // 拒绝发起就不会有结束通知，注册与手上这几样在这里一并收回。
            ndk::OH_ArkUI_DragAction_UnregisterStatusListener(action);
            discard(*Box::from_raw(pending));
        }
    }
}
