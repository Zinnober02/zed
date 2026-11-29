// 拖拽跟手图的绘制：底板、图标、文件名，全部画在一张位图上再交给 pixelmap。
//
// native_drawing 的头文件互相包含得很深，一次全部喂给 bindgen 会带进几百个符号；这里只
// 引需要的那几个头，生成的结果才对应实际用到的接口。
#include "native_drawing/drawing_bitmap.h"
#include "native_drawing/drawing_brush.h"
#include "native_drawing/drawing_canvas.h"
#include "native_drawing/drawing_font_collection.h"
#include "native_drawing/drawing_path.h"
#include "native_drawing/drawing_pen.h"
#include "native_drawing/drawing_rect.h"
#include "native_drawing/drawing_round_rect.h"
#include "native_drawing/drawing_text_typography.h"
#include "native_drawing/drawing_types.h"
