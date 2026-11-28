// 拖拽发起侧新加的两个入口：跟手图与状态监听，以及造跟手图要用的 pixelmap。
//
// 三个库各自导出自己的一组符号，一次 bindgen 只喂一个库的头文件：
//   arkui/drag_and_drop.h        SetPixelMaps / RegisterStatusListener /
//                                UnregisterStatusListener / DragAndDropInfo_GetDragStatus
//   multimedia/image_framework/  pixelmap_native.h 的创建与释放
//   image/pixelmap_native.h
#include "arkui/drag_and_drop.h"
#include "multimedia/image_framework/image/pixelmap_native.h"
