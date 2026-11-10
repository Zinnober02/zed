# 输入系统重构

分支：`ohos-input-pipeline`（从 `ohos-rust-native` 的 `d044f41` 切出）

## 目标

把输入系统重构成一条明确的管线，职责四分为：按键归属、输入法会话、编辑器快照、主线程有序执行。

## 现状

三条路径各自独立，互不知道对方的顺序：

```
ArkUI 线程 ──post()──> platform_queue ──tick──> OhosPlatform::dispatch_key / dispatch_text
输入法线程 ──push──> ImeCommand 队列 ──tick──> HandleIme
```

按键的两条入口（`key_pre_ime` 与 `key_event`）各自判定归属。输入法回调直接推进一个 `Vec<ImeCommand>`，平台线程每次 tick 整批取走。

已有的输入法接口是手写 `dlopen("libohinputmethod.so")` 取符号，全部回调挤在 `inputmethod.rs` 一个 660 行的文件里，回调内部直接持有全局队列与全局快照。

## 目标结构

```mermaid
flowchart LR
    A[ArkUI 按键/鼠标/触摸] --> R[InputRouter]
    B[IME 回调] --> S[ImeSession]
    C[粘贴/文本] --> Q
    R --> Q[主线程有序输入队列]
    S --> Q
    Q --> W[GPUI Window / InputHandler]
    E[编辑器状态] --> P[EditorSnapshot]
    P --> S
```

四条不变式：

1. 按键归属只看第三次分发的结果，不猜组字状态。
2. 文本、按键、输入法指令统一排序，保留各自的类型语义。
3. 输入法回调线程不碰 GPUI、不改文档。
4. 输入法会话跟随焦点，旧会话的迟到回调全部丢弃。

## 一、InputRouter

单独一个模块，只回答「这个事件从哪来、交给谁」，不碰文档。

**第一次分发（`onKeyPreIme`）** 做三件事：更新修饰键状态并在必要时发出 `ModifiersChanged`；处理必须优先于输入法的应用快捷键；其余全部放行。

绑定表只有一张，每条绑定带一个路由属性：

| 键 | 路由 |
|---|---|
| Ctrl+C / Ctrl+Z / 功能键 | `AppFirst` |
| 方向键 / 退格 / 回车 / 普通字符 | `ImeFirst` |

`AppFirst` 的绑定在第一次分发就拦截；按下之后要记住这个键码，使它的抬起也由应用消费，避免输入法看到半个周期。

**第三次分发（`onKeyEvent`）** 收到按下，说明这次按下没被输入法消费：转成 `PlatformInput::KeyDown` 交给 GPUI。字符键也走 `KeyDown`，由 GPUI 自己完成「先匹配绑定、再插入文本」的顺序，不再额外调一次文本插入。

抬起只用于配对：只有对应的按下曾经交给 GPUI，才发 `KeyUp`。孤立的抬起直接丢弃。

这一层不需要组字布尔量，也不需要时间戳补救。

## 二、ImeSession

按焦点窗口管理，不全局散放。

```
ImeSession
├── window_id
├── generation        会话代数，用于识别过期回调
├── marked_range      当前预上屏范围
├── attach_state
└── last_notified     上一次通知给输入法的光标与选区
```

平台只保留一个活动会话。焦点切换时按顺序：结束旧窗口的预上屏、解绑旧会话、`generation` 加一、用新窗口的光标与选区重新绑定。旧 `window_id` 或旧 `generation` 的回调一律丢弃。

动态加载与 C ABI 收进一个薄的 `ime_ffi` 层。所有 `extern "C"` 回调只做参数转换、校验与转发。

## 三、回调分两类

**推送型**（`InsertText`、`DeleteForward`/`DeleteBackward`、`MoveCursor`、`SendEnterKey`、`SetSelection`、`SetPreviewText`/`FinishTextPreview`、扩展编辑、私有命令）：不直接改文档，转成命令进主线程有序队列。

其中最终文本提交映射到 `dispatch_input(&str)`；删除、移动、选区映射到编辑器动作。输入法指令不得伪装成物理按键重新进按键路由。

**拉取型**（`GetTextConfig`、取光标左右文本、取光标处索引、取当前选区）：要求同步返回，不能排队。由主线程在文本、光标或选区变化后更新一份快照，回调只读快照。

```
EditorSnapshot
├── revision
├── 光标左右各若干字符的文本
├── cursor / selection
├── marked_range
├── cursor_bounds
└── input configuration
```

`GetTextConfig` 必须在绑定之前就绪，因为它要同步填写配置。

UTF-16 索引的换算只出现在编辑器适配层一处，GPUI 与平台其它部分不各自换算。

## 四、预上屏

映射到输入处理器的 marked text：`SetPreviewText` 替换当前标记范围，后续预览替换而非追加；`InsertText` 提交最终文本；`FinishTextPreview` 结束标记，不凭空提交或删除；失焦与解绑时清理。

直接提交路径必须保留：没有 `SetPreviewText`、只有 `InsertText` 时照常走文本插入。

预上屏只影响显示与标记，不参与方向键、退格的归属判断。

## 五、顺序

平台私有的信封：

```
InputEnvelope {
    window_id,
    session_generation,
    sequence,
    payload: Key | Text | ImeCommand | Pointer | Focus,
}
```

统一排序，不统一类型：按键仍是 `PlatformInput`，文本仍走文本插入，输入法指令仍走编辑器适配接口。

规则：入口收到后立即投递，不等渲染帧或 tick 批量处理；主线程按队列顺序逐条执行；每条编辑命令执行期间不再创建可能乱序的异步任务；`sequence` 只用于排查；鼠标移动可以合并，按键与文本提交与编辑指令不能合并；光标与选区通知在修改应用之后发出。

跨进程回调的到达顺序不等于硬件操作时序。平台保证的是「以入口接收顺序为线性化点，此后不再二次乱序」。

## 六、主线程

所有状态的最终汇合点：GPUI 实体与渲染、文档修改、窗口焦点、输入法绑定与解绑、输入队列消费、`dispatch_on_main_thread` 与 `dispatch_after` 与空闲任务。

输入任务优先级高于空闲任务。

`Renderer` 与 `TextSystem` 独立实现，只消费主线程产生的布局与绘制状态。

## 实施顺序

1. 事件循环、窗口、焦点、修饰键状态。保证输入送到正确窗口，失焦能复位。
2. 三次按键路由与半周期处理。不接输入法，验证快捷键、方向键、长按、孤立抬起。
3. 输入法直接提交与焦点会话。先打通插入到文本输入，再完成绑定解绑与过期回调隔离。
4. 编辑器快照与完整代理回调。补上下文查询、删除、移动、选区与 UTF-16 转换。
5. 预上屏与顺序压力测试。组字中删改、连续提交、焦点切换、长按退格、两侧交叉到达。

## 验收

每步结束跑 `inkstone-workflow check`。全部完成后 `inkstone-workflow deploy`，在设备上验：

- 快捷键（Ctrl+S、Ctrl+P、Ctrl+C、Ctrl+Z）
- 非组字时方向键移动光标、退格删字符
- 中文组字时方向键选候选词、退格改拼音
- 回车换行
- 长按方向键连续移动、长按退格连续删除
- 多窗口切换后输入法跟随焦点
- 组字中切换窗口不会把旧会话的文字插进新窗口
