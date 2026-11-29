//! 把一次文件拖拽交给系统。
//!
//! 发起拖拽只有 C API，并且必须在拥有 ArkUI 节点的线程上调用。窗口操作正好在那条线程上
//! 执行，所以这条命令就地处理，不转给页面。

use std::ffi::{CStr, CString};

use gpui_ohos::fields;

use crate::napi::drawing;
use crate::napi::log;
use crate::napi::ndk;
use crate::napi::surface;

/// 跟手图的尺寸，单位是像素。
///
/// 横向的长方形：图标在左、文件名在右，一行放得下十来个字。做成正方形时留给文件名的
/// 只有四十来像素，稍长的名字就只剩省略号。
const PREVIEW_WIDTH: f32 = 260.0;
const PREVIEW_HEIGHT: f32 = 72.0;

/// 跟手图的圆角半径。
const PREVIEW_RADIUS: f32 = 16.0;

/// 图标所占方块的边长，以及它的左上角与中心。
const ICON_SIDE: f32 = 40.0;
const ICON_LEFT: f32 = 16.0;
const ICON_CENTRE_Y: f32 = PREVIEW_HEIGHT / 2.0;

/// 文件名那一行与图标之间的间隔，以及它右边留的边。超出的部分由排版自己截断加省略号。
const NAME_GAP: f32 = 12.0;
const NAME_RIGHT: f32 = 14.0;

/// 文件名那一行从图标右边再往外一段开始。
const NAME_LEFT: f32 = ICON_LEFT + ICON_SIDE + NAME_GAP;

/// 文件名的字号。比图标边长小一点，一行字排在图标那一格的高度里。
const NAME_FONT_SIZE: f64 = 32.0;

/// 文件名那一行的版心宽度。
const NAME_WIDTH: f32 = PREVIEW_WIDTH - NAME_LEFT - NAME_RIGHT;

/// 目录的底板色。
const TINT_FOLDER: u32 = 0xFFF5A542;
/// 文件的底板色。
const TINT_FILE: u32 = 0xFF4F8DF7;
/// 图标与文件名的颜色。
const TINT_INK: u32 = 0xFFFFFFFF;

/// 一次拖拽要交给系统的文件。
struct Entry {
    path: String,
    is_dir: bool,
}

/// 解析载荷。载荷由后端拼出来，形状固定，按名字读字段即可。
fn parse(arg: &[u8]) -> Option<Vec<Entry>> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(arg) else {
        log::error(log::Component::Surface, "drag: payload is not JSON");
        return None;
    };
    let Some(items) = value.get("entries").and_then(|items| items.as_array()) else {
        log::error(log::Component::Surface, "drag: payload has no entries");
        return None;
    };
    let entries: Vec<Entry> = items
        .iter()
        .filter_map(|item| {
            let path = item.get(fields::PATH)?.as_str()?.to_string();
            let is_dir = item
                .get(fields::IS_DIR)
                .and_then(|flag| flag.as_bool())
                .unwrap_or(false);
            Some(Entry { path, is_dir })
        })
        .collect();
    if entries.is_empty() {
        log::warn(log::Component::Surface, "drag: nothing to drag");
        return None;
    }
    Some(entries)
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

/// 一张画好的画布，位图与画笔都在里面，用完一起还回去。
struct Sketch {
    canvas: *mut drawing::OH_Drawing_Canvas,
    bitmap: *mut drawing::OH_Drawing_Bitmap,
}

impl Sketch {
    /// 开一张 `width` 乘 `height` 的透明画布。
    ///
    /// 像素格式按 RGBA 声明：实测画布写出来的字节顺序就是 R、G、B、A，与
    /// `PIXEL_FORMAT_RGBA_8888` 一致。alpha 用预乘，画布写出来的正是预乘过的值。
    ///
    /// SAFETY: 两个对象各自独立，建不出来时已建的那个在本函数里还回去。
    unsafe fn new(width: f32, height: f32) -> Option<Self> {
        let format = drawing::OH_Drawing_BitmapFormat {
            colorFormat: drawing::OH_Drawing_ColorFormat::COLOR_FORMAT_RGBA_8888,
            alphaFormat: drawing::OH_Drawing_AlphaFormat::ALPHA_FORMAT_PREMUL,
        };
        let bitmap = unsafe { drawing::OH_Drawing_BitmapCreate() };
        if bitmap.is_null() {
            return None;
        }
        let canvas = unsafe { drawing::OH_Drawing_CanvasCreate() };
        if canvas.is_null() {
            unsafe { drawing::OH_Drawing_BitmapDestroy(bitmap) };
            return None;
        }
        unsafe {
            drawing::OH_Drawing_BitmapBuild(bitmap, width as u32, height as u32, &format);
            drawing::OH_Drawing_CanvasBind(canvas, bitmap);
            drawing::OH_Drawing_CanvasClear(canvas, 0);
        }
        Some(Self { canvas, bitmap })
    }

    /// SAFETY: 只用手上的画布与刚建出来的那几样，都在本函数里归还。
    unsafe fn plate(&self, tint: u32) {
        let rect =
            unsafe { drawing::OH_Drawing_RectCreate(0.0, 0.0, PREVIEW_WIDTH, PREVIEW_HEIGHT) };
        if rect.is_null() {
            return;
        }
        let rounded =
            unsafe { drawing::OH_Drawing_RoundRectCreate(rect, PREVIEW_RADIUS, PREVIEW_RADIUS) };
        let brush = unsafe { drawing::OH_Drawing_BrushCreate() };
        if !rounded.is_null() && !brush.is_null() {
            unsafe {
                drawing::OH_Drawing_BrushSetAntiAlias(brush, true);
                drawing::OH_Drawing_BrushSetColor(brush, tint);
                drawing::OH_Drawing_CanvasAttachBrush(self.canvas, brush);
                drawing::OH_Drawing_CanvasDrawRoundRect(self.canvas, rounded);
                drawing::OH_Drawing_CanvasDetachBrush(self.canvas);
            }
        }
        unsafe {
            if !brush.is_null() {
                drawing::OH_Drawing_BrushDestroy(brush);
            }
            if !rounded.is_null() {
                drawing::OH_Drawing_RoundRectDestroy(rounded);
            }
            drawing::OH_Drawing_RectDestroy(rect);
        }
    }

    /// 用描边画一条路径，`width` 是线宽。
    ///
    /// SAFETY: 路径由调用方建好并持有，画笔在本函数里建、本函数里还。
    unsafe fn stroke(&self, path: *mut drawing::OH_Drawing_Path, width: f32, tint: u32) {
        if path.is_null() {
            return;
        }
        let pen = unsafe { drawing::OH_Drawing_PenCreate() };
        if pen.is_null() {
            return;
        }
        unsafe {
            drawing::OH_Drawing_PenSetAntiAlias(pen, true);
            drawing::OH_Drawing_PenSetColor(pen, tint);
            drawing::OH_Drawing_PenSetWidth(pen, width);
            drawing::OH_Drawing_PenSetCap(pen, drawing::OH_Drawing_PenLineCapStyle::LINE_ROUND_CAP);
            drawing::OH_Drawing_PenSetJoin(
                pen,
                drawing::OH_Drawing_PenLineJoinStyle::LINE_ROUND_JOIN,
            );
            drawing::OH_Drawing_CanvasAttachPen(self.canvas, pen);
            drawing::OH_Drawing_CanvasDrawPath(self.canvas, path);
            drawing::OH_Drawing_CanvasDetachPen(self.canvas);
            drawing::OH_Drawing_PenDestroy(pen);
        }
    }

    /// SAFETY: 这一串对象都是本函数建出来的，`text` 活到排版结束。
    unsafe fn label(&self, text: &str) {
        let Ok(text) = CString::new(text) else {
            return;
        };
        let mut typography = Typography {
            collection: unsafe { drawing::OH_Drawing_CreateFontCollection() },
            style: std::ptr::null_mut(),
            text_style: std::ptr::null_mut(),
            handler: std::ptr::null_mut(),
            typography: std::ptr::null_mut(),
        };
        if typography.collection.is_null() {
            return;
        }
        typography.style = unsafe { drawing::OH_Drawing_CreateTypographyStyle() };
        typography.text_style = unsafe { drawing::OH_Drawing_CreateTextStyle() };
        if typography.style.is_null() || typography.text_style.is_null() {
            return;
        }
        unsafe {
            let ellipsis = c"…";
            drawing::OH_Drawing_SetTypographyTextAlign(
                typography.style,
                drawing::OH_Drawing_TextAlign::TEXT_ALIGN_LEFT as i32,
            );
            drawing::OH_Drawing_SetTypographyTextMaxLines(typography.style, 1);
            drawing::OH_Drawing_SetTypographyTextEllipsis(typography.style, ellipsis.as_ptr());
            drawing::OH_Drawing_SetTextStyleColor(typography.text_style, TINT_INK);
            drawing::OH_Drawing_SetTextStyleFontSize(typography.text_style, NAME_FONT_SIZE);
        }
        typography.handler = unsafe {
            drawing::OH_Drawing_CreateTypographyHandler(typography.style, typography.collection)
        };
        if typography.handler.is_null() {
            return;
        }
        unsafe {
            drawing::OH_Drawing_TypographyHandlerPushTextStyle(
                typography.handler,
                typography.text_style,
            );
            drawing::OH_Drawing_TypographyHandlerAddText(typography.handler, text.as_ptr());
        }
        typography.typography = unsafe { drawing::OH_Drawing_CreateTypography(typography.handler) };
        if typography.typography.is_null() {
            return;
        }
        unsafe {
            drawing::OH_Drawing_TypographyLayout(typography.typography, NAME_WIDTH as f64);
            // 排版位置是那一行的顶边。行高含行距，字面只占其中一部分而且偏上，
            // 单按行高居中会低出一截，再往下减掉一个字高的十分之一才落在视觉中线上。
            let height = drawing::OH_Drawing_TypographyGetHeight(typography.typography);
            let top = (ICON_CENTRE_Y as f64) - height / 2.0 - NAME_FONT_SIZE * 0.09;
            drawing::OH_Drawing_TypographyPaint(
                typography.typography,
                self.canvas,
                NAME_LEFT as f64,
                top,
            );
        }
    }

    /// SAFETY: 位图仍在手上，指针指向的是它自己的那块内存。
    unsafe fn pixels(&self) -> (*mut u8, usize) {
        let pixels = unsafe { drawing::OH_Drawing_BitmapGetPixels(self.bitmap) };
        (
            pixels.cast::<u8>(),
            (PREVIEW_WIDTH * PREVIEW_HEIGHT * 4.0) as usize,
        )
    }
}

impl Drop for Sketch {
    fn drop(&mut self) {
        unsafe {
            if !self.canvas.is_null() {
                drawing::OH_Drawing_CanvasDestroy(self.canvas);
            }
            if !self.bitmap.is_null() {
                drawing::OH_Drawing_BitmapDestroy(self.bitmap);
            }
        }
    }
}

/// 排一次字要用的一串对象。排版中途任何一步建不出来都直接返回，由 Drop 按相反顺序还回去，
/// 提前返回与正常结束走同一条收尾。
struct Typography {
    collection: *mut drawing::OH_Drawing_FontCollection,
    style: *mut drawing::OH_Drawing_TypographyStyle,
    text_style: *mut drawing::OH_Drawing_TextStyle,
    handler: *mut drawing::OH_Drawing_TypographyCreate,
    typography: *mut drawing::OH_Drawing_Typography,
}

impl Drop for Typography {
    fn drop(&mut self) {
        unsafe {
            if !self.typography.is_null() {
                drawing::OH_Drawing_DestroyTypography(self.typography);
            }
            if !self.handler.is_null() {
                drawing::OH_Drawing_DestroyTypographyHandler(self.handler);
            }
            if !self.text_style.is_null() {
                drawing::OH_Drawing_DestroyTextStyle(self.text_style);
            }
            if !self.style.is_null() {
                drawing::OH_Drawing_DestroyTypographyStyle(self.style);
            }
            if !self.collection.is_null() {
                drawing::OH_Drawing_DestroyFontCollection(self.collection);
            }
        }
    }
}

/// 在画布上画一个图标。`is_dir` 为真时画文件夹；否则按 `extension` 分派到图片、压缩包、
/// 代码或文本，都不匹配时按折角纸画。
///
/// SAFETY: 路径与圆角矩形都在本函数里建、本函数里还。
unsafe fn draw_icon(sketch: &Sketch, extension: &str, is_dir: bool) {
    let path = unsafe { drawing::OH_Drawing_PathCreate() };
    if path.is_null() {
        return;
    }
    let left = ICON_LEFT;
    let top = ICON_CENTRE_Y - ICON_SIDE / 2.0;
    let right = left + ICON_SIDE;
    let bottom = top + ICON_SIDE;
    let middle_x = (left + right) / 2.0;
    let line = |from_x: f32, from_y: f32, to_x: f32, to_y: f32| unsafe {
        drawing::OH_Drawing_PathMoveTo(path, from_x, from_y);
        drawing::OH_Drawing_PathLineTo(path, to_x, to_y);
    };
    if is_dir {
        // 文件夹：一条折线勾出页签，再补一个方框。
        line(left, top + 6.0, middle_x - 4.0, top + 6.0);
        line(middle_x - 4.0, top + 6.0, middle_x - 1.0, top + 2.0);
        line(middle_x - 1.0, top + 2.0, right - 6.0, top + 2.0);
        line(right - 6.0, top + 2.0, right - 6.0, top + 9.0);
        line(left, top + 9.0, left, bottom);
        line(left, bottom, right - 6.0, bottom);
        line(right - 6.0, bottom, right - 6.0, top + 9.0);
    } else if matches!(
        extension,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "tif" | "tiff" | "ico"
    ) {
        // 图片：一个方框，里面一座山和一轮日。
        line(left, top, right, top);
        line(right, top, right, bottom);
        line(right, bottom, left, bottom);
        line(left, bottom, left, top);
        line(left + 4.0, bottom - 4.0, left + 11.0, bottom - 13.0);
        line(left + 11.0, bottom - 13.0, left + 17.0, bottom - 6.0);
        line(left + 17.0, bottom - 6.0, right - 4.0, bottom - 12.0);
        unsafe {
            let sun = drawing::OH_Drawing_PathCreate();
            if !sun.is_null() {
                drawing::OH_Drawing_PathAddCircle(
                    sun,
                    right - 9.0,
                    top + 9.0,
                    3.0,
                    drawing::OH_Drawing_PathDirection::PATH_DIRECTION_CW,
                );
                sketch.stroke(sun, 1.6, TINT_INK);
                drawing::OH_Drawing_PathDestroy(sun);
            }
        }
    } else if matches!(
        extension,
        "zip" | "tar" | "gz" | "xz" | "7z" | "rar" | "zst"
    ) {
        // 压缩包：一个竖着的拉链。
        line(left + 4.0, top, right - 4.0, top);
        line(right - 4.0, top, right - 4.0, bottom);
        line(right - 4.0, bottom, left + 4.0, bottom);
        line(left + 4.0, bottom, left + 4.0, top);
        line(middle_x, top + 2.0, middle_x, bottom - 2.0);
    } else if matches!(
        extension,
        "rs" | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "c"
            | "h"
            | "cc"
            | "cpp"
            | "hpp"
            | "go"
            | "py"
            | "java"
            | "kt"
            | "swift"
            | "ets"
            | "json"
            | "toml"
            | "yaml"
            | "yml"
    ) {
        // 代码：左右两个尖括号。
        line(middle_x - 3.0, top + 6.0, left, ICON_CENTRE_Y);
        line(left, ICON_CENTRE_Y, middle_x - 3.0, bottom - 6.0);
        line(middle_x + 3.0, top + 6.0, right, ICON_CENTRE_Y);
        line(right, ICON_CENTRE_Y, middle_x + 3.0, bottom - 6.0);
    } else if matches!(extension, "md" | "txt" | "rst" | "log") {
        // 文本：三条横线。
        for step in 0..3 {
            let y = top + 6.0 + step as f32 * 8.0;
            line(if step == 2 { left + 8.0 } else { left }, y, right, y);
        }
    } else {
        // 其余按一张折角纸画。
        line(left, top, right - 7.0, top);
        line(right - 7.0, top, right, top + 7.0);
        line(right, top + 7.0, right, bottom);
        line(right, bottom, left, bottom);
        line(left, bottom, left, top);
        line(right - 7.0, top, right - 7.0, top + 7.0);
        line(right - 7.0, top + 7.0, right, top + 7.0);
    }
    unsafe { sketch.stroke(path, 1.8, TINT_INK) };
    unsafe { drawing::OH_Drawing_PathDestroy(path) };
}

/// 造一张拖拽时跟着指针走的图。
///
/// 系统拿不到这张图时只记一行 shadowInfo 为空，拖拽照样开始，用户却看不到有东西被
/// 拖起来。这张图还给出了跟手点的度量基准：SetTouchPointX/Y 量的是这一点相对它的左上角。
unsafe fn build_preview(entry: &Entry) -> *mut ndk::OH_PixelmapNative {
    // SAFETY: 画布、路径与 pixelmap 都在各自的函数里建立与归还，这里只传手。
    unsafe {
        let Some(sketch) = Sketch::new(PREVIEW_WIDTH, PREVIEW_HEIGHT) else {
            log::error(log::Component::Surface, "drag: no canvas for the preview");
            return std::ptr::null_mut();
        };
        let name = file_name_of(&entry.path);
        sketch.plate(if entry.is_dir { TINT_FOLDER } else { TINT_FILE });
        draw_icon(&sketch, &extension_of(&name), entry.is_dir);
        sketch.label(&name);
        let (pixels, length) = sketch.pixels();
        pixelmap_from(pixels, length)
    }
}

/// 造 pixelmap。像素复制进去之后这块内存就可以还回去了。
///
/// SAFETY: `pixels` 必须指向 `length` 个可读字节。
unsafe fn pixelmap_from(pixels: *mut u8, length: usize) -> *mut ndk::OH_PixelmapNative {
    if pixels.is_null() {
        return std::ptr::null_mut();
    }
    let mut options = std::ptr::null_mut();
    if unsafe { ndk::OH_PixelmapInitializationOptions_Create(&mut options) } != ndk::IMAGE_SUCCESS {
        log::error(log::Component::Surface, "drag: no pixelmap options");
        return std::ptr::null_mut();
    }
    let configured = unsafe {
        ndk::OH_PixelmapInitializationOptions_SetWidth(options, PREVIEW_WIDTH as u32)
            | ndk::OH_PixelmapInitializationOptions_SetHeight(options, PREVIEW_HEIGHT as u32)
            | ndk::OH_PixelmapInitializationOptions_SetSrcPixelFormat(
                options,
                ndk::PIXEL_FORMAT_RGBA_8888,
            )
            | ndk::OH_PixelmapInitializationOptions_SetAlphaType(
                options,
                ndk::PIXELMAP_ALPHA_TYPE_PREMULTIPLIED,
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
    let built =
        unsafe { ndk::OH_PixelmapNative_CreatePixelmap(pixels, length, options, &mut preview) };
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

/// 路径最后那一段，也就是拖起来时显示的名字。
fn file_name_of(path: &str) -> String {
    path.rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or(path)
        .to_string()
}

/// 扩展名，统一成小写，没有就返回空串。
fn extension_of(file_name: &str) -> String {
    file_name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default()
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
// SAFETY: 结束通知只把这一份整个搬进 RETIRED，不碰它指向的任何对象；碰这些对象的解注册
// 与释放都留到发起拖拽的 ArkUI 线程上下一次开始时做，不会有两个线程同时用。
unsafe impl Send for Pending {}

/// 已经结束、还没收走的那些拖拽，等下一次拖拽开始时一起收。
///
/// 系统没有任何回调告诉我们落入动画什么时候放完，结束通知到得太早：那一刻它还要用
/// action 与跟手图做回落。下一次拖拽开始是唯一能确定它彻底没用的时刻，所以一直留到那时。
static RETIRED: std::sync::Mutex<Vec<Pending>> = std::sync::Mutex::new(Vec::new());

/// 收走已经结束的那些。
///
/// SAFETY: 只在发起拖拽的 ArkUI 线程上调用，RETIRED 的写入也落在那条线程上。
unsafe fn release_retired() {
    let retired = {
        let mut slot = match RETIRED.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        std::mem::take(&mut *slot)
    };
    for held in retired {
        unsafe {
            ndk::OH_ArkUI_DragAction_UnregisterStatusListener(held.action);
            discard(held);
        }
    }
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
/// 结束那一次只把这一份挪进 RETIRED。action 与跟手图的释放要等到系统把落入动画放完，
/// 而那之后再也没有回调，只能留到下一次拖拽时连同解注册一起做。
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
    // SAFETY: 这个地址是发起拖拽时交出去的那一个盒子，到这里才取回它的所有权。
    let pending = unsafe { Box::from_raw(user_data.cast::<Pending>()) };
    let mut slot = match RETIRED.lock() {
        Ok(slot) => slot,
        Err(poisoned) => poisoned.into_inner(),
    };
    slot.push(*pending);
    log::info(log::Component::Surface, "drag: ended");
}

/// 加一条记录时建出来的两样东西。中间任何一步失败都由 Drop 还回去，成功时用 `hand_over`
/// 把两边一并交出去。
struct RecordGuard {
    record: *mut ndk::OH_UdmfRecord,
    uri: *mut ndk::OH_UdsFileUri,
}

impl RecordGuard {
    /// 记录并进 data 之后归它，地址对象由调用方留到系统把数据序列化完。
    fn hand_over(mut self) -> *mut ndk::OH_UdsFileUri {
        let uri = self.uri;
        self.record = std::ptr::null_mut();
        self.uri = std::ptr::null_mut();
        uri
    }
}

impl Drop for RecordGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.uri.is_null() {
                ndk::OH_UdsFileUri_Destroy(self.uri);
            }
            if !self.record.is_null() {
                ndk::OH_UdmfRecord_Destroy(self.record);
            }
        }
    }
}

/// 往这次拖拽的数据里加一个文件。
///
/// 成功时把地址对象留在 `uris` 里：记录存的是它的指针，要一直活到系统把数据序列化完。
///
/// SAFETY: 只用手上这两个对象，都由调用方持有到本函数返回之后。
unsafe fn add_entry(
    data: *mut ndk::OH_UdmfData,
    entry: &Entry,
    uris: &mut Vec<*mut ndk::OH_UdsFileUri>,
) -> Result<(), &'static str> {
    let mut held = RecordGuard {
        record: unsafe { ndk::OH_UdmfRecord_Create() },
        uri: std::ptr::null_mut(),
    };
    if held.record.is_null() {
        return Err("has no record");
    }
    let Some(address) = file_uri(&entry.path) else {
        return Err("could not be turned into a uri");
    };
    let Ok(text) = CString::new(address) else {
        return Err("holds a NUL");
    };
    held.uri = unsafe { ndk::OH_UdsFileUri_Create() };
    if held.uri.is_null() {
        return Err("has no unified file uri");
    }
    let set = unsafe { ndk::OH_UdsFileUri_SetFileUri(held.uri, text.as_ptr()) };
    let typed = if set == 0 {
        let kind = if entry.is_dir {
            c"general.folder"
        } else {
            c"general.file"
        };
        unsafe { ndk::OH_UdsFileUri_SetFileType(held.uri, kind.as_ptr()) }
    } else {
        set
    };
    let added = if typed == 0 {
        unsafe { ndk::OH_UdmfRecord_AddFileUri(held.record, held.uri) }
    } else {
        typed
    };
    if added != 0 {
        return Err("was refused");
    }
    if unsafe { ndk::OH_UdmfData_AddRecord(data, held.record) } != 0 {
        return Err("could not join the drag");
    }
    uris.push(held.hand_over());
    Ok(())
}

/// 发起一次拖拽。id 指名窗口，arg 是要拖的文件与按下时的起点。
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
    let Some(entries) = parse(arg) else {
        return;
    };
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
        let preview = build_preview(&entries[0]);
        // 数组要活到 DragAction 释放之后，所以交给 Pending 持有。
        let mut previews: Box<[*mut ndk::OH_PixelmapNative]> = Box::new([]);
        if preview.is_null() {
            log::warn(log::Component::Surface, "drag: carrying no preview");
        } else {
            previews = Box::new([preview]);
            if ndk::OH_ArkUI_DragAction_SetPixelMaps(action, previews.as_mut_ptr(), 1) != 0 {
                log::warn(log::Component::Surface, "drag: the preview was refused");
            }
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
        // 跟手点相对跟手图的左上角。给中心等于让图跟着光标居中走；按下的位置与图差得
        // 很远，拿它当跟手点会把整张图甩到别处。
        ndk::OH_ArkUI_DragAction_SetTouchPointX(action, PREVIEW_WIDTH / 2.0);
        ndk::OH_ArkUI_DragAction_SetTouchPointY(action, PREVIEW_HEIGHT / 2.0);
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
