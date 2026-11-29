fn main() {
    // OHOS 的 musl libc 少几个依赖图里引用到的符号（ALSA、glibc 专有的 robust mutex、
    // 分配器与加密钩子）。启动路径不会调用它们，但加载器会急切解析重定位，所以 cdylib
    // 必须自己定义才能装载。
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("ohos") {
        cc::Build::new()
            .file("src/musl_stubs.c")
            .compile("ohos_musl_stubs");
    }
    // NAPI 与 ArkUI 的那几个库要显式链进来：cargo 只把 Rust 侧引用到的 C 符号留给
    // 加载器，而这类系统库不在 rustc 的默认链接集里，缺了它们的直接后果是
    // napi_module_register 没有提供者，ArkTS 侧 import 拿到 undefined。
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("ohos") {
        for library in [
            "ace_napi.z",
            "ace_ndk.z",
            "hilog_ndk.z",
            "native_window",
            "native_vsync",
            "native_display_manager",
            "ohfileshare",
            // 拖拽与统一数据管理的符号在这里：前者在 ace_ndk.z 里，后者单独一个库。
            // 少了 udmf 的表现是整个库装载不起来，ArkTS 侧 import 拿到 undefined，
            // 于是启动第一行就抛「Cannot read property ... of undefined」。
            "udmf",
            // 跟手图要从一块像素建 pixelmap，符号在 libpixelmap.so 里。
            "pixelmap",
            // 沙箱路径转文件 URI 的规则在系统那一侧，符号在 libohfileuri.so 里。
            "ohfileuri",
            // 跟手图上的底板、图标与文件名由这套二维绘制画出来。
            "native_drawing",
        ] {
            println!("cargo:rustc-link-lib=dylib={library}");
        }
    }
    // 指纹只有一个来源：workflow 算好之后经 OHOS_RUST_FP 传进来。没有它就是手工编译的
    // 产物，不是 workflow 编的；留空让宿主那个判据当场认出来。这里不再自己算一遍 ——
    // 两边的算法只要有一处分叉（宿主还带 profile 后缀），库里的值与它算出的值就永远
    // 比不相等，于是每一轮都判定「装的库来自别的输入」。
    println!("cargo:rerun-if-env-changed=OHOS_RUST_FP");
    let fingerprint = std::env::var("OHOS_RUST_FP").unwrap_or_default();
    println!("cargo:rustc-env=OHOS_RUST_FP={fingerprint}");
}
