# ADR 0004：X11 输入与 XIM 的进程边界

- **Status:** Accepted
- **Date:** 2026-12-09
- **Baseline:** `c1cc071` / 0.11.3
- **Supersedes:** 无

## Context

myterm 的 UI 由 eframe/egui/winit 承载，UI 线程同时是 X11 客户端。历史上出现过三类
“整窗无响应”：

1. 渲染路径在每帧查询窗口属性，服务器繁忙或另一个客户端 grab 时没有期限；
2. XIM 的 `XFilterEvent` / `XSetICValues` 同步等待输入法服务器；
3. 输入法退出或组词中断后，终端仍保留 preedit，后续按键被永久吞掉。

这些问题不是“某个函数太慢”，而是 UI 的进度取决于另一个进程是否应答。单纯缩短
正常路径、加一次超时或重启应用，都不能消除这种依赖：没有进程隔离时，超时只是把
“永久卡死”变成“延迟卡死”。

## Decision

保留现有 egui/终端/SSH 架构，只重构 X11 输入边界：

- **XIM 调用移出 UI 进程**，由可杀死的 `--xim-helper` 独占；
- **按键按序确认**：UI 最多预发 8 个按下或释放事件；helper 一次只处理一个物理键，允许其紧随的释放事件进入 XIM，但不能越过另一个键或切焦请求；
- **所有可等待的 X11 回复都有期限**，成功、协议错误和超时是三种不同结果；
- **watchdog 只探测和重启 UI**，不把 X 探活放进 UI 的同步路径；
- **输入法失效必须回到本地键盘**，不能因为丢失一个事件而永久吞键。

这不是“X11 不会卡”的承诺。它保证的是：UI 不会无期限地等另一个进程；等待失败时
仍能绘制、回放按键并继续使用本地键盘。

## Invariants

1. UI 线程不直接调用 `XOpenIM`、`XCreateIC`、`XSetICValues`、`XFilterEvent`。
2. 只有队首能被确认，或因 `AwaitServer` 延长期限；预发不会刷新队首期限。确认后下一键获得自己的处理期限。
3. 未确认键只允许回放到它自己的焦点 epoch；旧焦点的键不能进入新窗口。
4. 每个期限都是有限的。积压可以暂缓普通期限，但不能越过硬期限。
5. `check_void` 的 barrier 必须用同一连接上的一个有回复请求推进序号，再检查原
   void 请求的错误；两步共享一个截止时间。
6. 组词内容不进入 shell；确认候选词的 Enter 不能变成 shell 的 Enter。
7. 输入法消失时，终端必须清掉自己的 preedit，并允许后续普通按键通过。组词期间被
   STOP 的输入法会留下未确认的组词键；只转发 release、press 被吞是组词特征，此时
   丢弃队列中最大停顿之前的组词前缀，停顿之后才是用户给 shell 的输入。
8. helper 的 `AwaitServer` 使用独立、有限但更宽的期限；不能沿用普通按键的
   200ms，也不能无限等待。

## Key ownership state machine

2026-12-10 延迟修订：之前每个按下/释放都要等 UI 收到确认后才能发送下一个，连打时累积事件循环往返。
现在普通英文键收到匹配的 XIM Forward 就随最终回复交付，中文收到组词或提交事件也立即交付。
有些拼音引擎组词时静默吃掉按下事件，只转发释放。属于同一个窗口和键码、且时间戳与释放请求匹配的转发证明 XIM 已处理到释放；此时按原顺序确认按下和释放，不等待定时器，也不向 shell 补发拼音。
Xlib 可能在 `XFilterEvent` 内同步调用 IM 回调。同步回调和稍后从事件队列到达的回调走同一个待确认队列：先匹配队首键，再交付其余事件，因此同步转发的释放也能直接确认静默按下，迟到的按下不会被记到下一个键。
没有回调不代表输入法未激活，不能据此直接向 shell 发送原键。只有过滤后仍无事件的键才走宽限及探活；
宽限默认 50ms，可用 `MYTERM_XIM_FORWARD_GRACE_MS` 调整（20–100ms，重启生效）。
普通按键的 UI 回复期限为 200ms。需要探测 XIM 服务器时，helper 发出 `AwaitServer`，UI 给队首键单独的 2.5 秒期限。可在 `RUST_LOG=winit=debug` 日志中按 `await_server` 查找进入探测的按键序号。

空闲期间，helper 每秒检查 selection owner，向独立的请求窗口异步请求 `LOCALES`。一秒后仍未收到回复就重试一次。两次都没有回复时，只要原 owner 仍在，helper 继续处理输入并接收迟到的回复；空闲探活超时或拒绝回复都不退出 helper。实际按键需要探活时，用另一个窗口发起全新的请求，最多等两秒。这样空闲探测的迟到回包无法确认按键。按键探活超时后，helper 不退出：它把已经接受的键按原顺序以 `Dispatch` 回放，后续键直接走本地键盘，同时空闲探活每秒重试；服务器再次应答后重置 XIM 焦点并恢复桌面输入。恢复后到下一个按键之间的迟到回调也会丢弃，避免把旧组词重复提交。只有 helper 进程退出、selection owner 变化或 UI 等待回复超时，才回退并显示失败原因和本地时间。

```text
                 push(key)
                    |
                    v
  +------------- Idle -------------+
  |                                |
  | head gets 200ms                | reply/confirmed
  v                                |
Sent(key, seq, deadline) ----------+
  |  ^
  |  | grace elapsed; probe server (UI limit 2.5s)
  |  +---------------- AwaitServer
  |
  | no message until deadline
  v
TimedOut (probe only)
  |-- suspend XIM, replay accepted keys locally, retry idle probes
  |-- on an idle reply: reset XIM focus and resume desktop input
Helper closed / UI deadline
  |-- disable XIM, dismiss preedit, replay eligible keys in order
```

`Commit` ends composition for text events, but keys that may be the accepting key stay
reserved for the rest of that frame. A `Text` event after a commit is ordinary typing
and must reach the shell.

## Helper supervisor

The UI process owns the helper through `Bridge`. A generation moves through
`Starting` (eight-second readiness budget, refreshed by every helper message),
`Ready`, `Failed(reason)` and `Backoff(at)`. On a failure the bridge drops the
old IPC, clears preedit, replays the pending keys by focus epoch, and uses the
local keyboard while retrying: first after 500 ms, doubling to 30 s; a helper
that stays ready for 30 s resets the delay. A replacement receives the existing
window, allowed, focus and spot state, then `CheckReady`; it is not `Ready`
until XIM actually opened (no local fallback), the selection owner still
matches, and the context traffic is queued. `Retrying` and `Restored` notices
drive the banner. Startup probe failure, safe mode and configured IME disable
still keep the bridge absent.

## Failure matrix

| 故障 | 旧行为 | 现在的行为 |
| --- | --- | --- |
| XIM server 停止响应 | UI 在 `XFilterEvent` 中卡死 | 按键探活超时后 helper 暂停 XIM、本地回放并重试；helper 自身退出才回退 |
| helper 崩溃或被杀死 | 下一次按键前没有回复，本启动可能永久禁用 | supervisor 丢弃旧 IPC、本地回放并按 500ms 起退避重启 |
| selection owner 变化（输入法重启） | 旧 helper 检查失败后退出并禁用 | 新 helper 重新绑定 selection owner，`CheckReady` 后恢复 |
| UI 回复超时（helper 停顿） | 200ms 超时后永久禁用 | 视为 helper 失败，supervisor 重启，期间使用本地键盘 |
| XIM server 退出但 selection owner 未变 | 按键被永久过滤 | 按键探活超时后暂停 XIM、本地回放；空闲探活恢复，首次粘贴不再被静默吞掉 |
| 另一个客户端 grab server | 属性查询无期限等待 | `check_void` 在截止时间返回超时，窗口创建失败但不冻结事件循环 |
| void 请求带 X error | 错误被忽略 | barrier 之后检查原请求，返回 `X11Error` |
| 组词中断（`Ime::Disabled`） | 终端保留 preedit，后续按键全吞 | 清空 preedit，恢复本地键盘 |
| 组词中 XIM 被 STOP | 未确认的拼音键在回退时进入 shell | 检测只转发 release 的组词特征，丢弃最大停顿前的队列前缀 |
| 焦点在 A/B 间快速切换 | 旧 Forward/Commit 在新窗口生效 | 事件携带产生时的 epoch；旧 epoch 不消费新键 |
| 29 个 Update 后才有 Reply | 200ms 超时先触发，误回放 | 积压可暂缓，但硬期限仍有限 |

## Test matrix

| 测试 | 覆盖 |
| --- | --- |
| `tests/x11_ime_queue.rs` | 8 事件预发上限、队首期限与顺序确认、连续切焦、旧 epoch、积压、`AwaitServer` 期限 |
| `IME_CASE=latency ci/x11-ime.sh <binary>` | 20 次英文按下到本地 PTY 的 p95、20 键连打耗时及字节顺序；可设置 `IME_TEST_MODIFIERS=@im=none` 做对照，不含 SSH 和绘制回显 |
| `IME_CASE=chinese-latency ci/x11-ime.sh <binary>` | 以 20ms 间隔输入 `nihao`，连续 20 次测选词空格到本地 PTY 收到「你好」的 p95，并核对全部 UTF-8 字节 |
| `tests/x11_responsiveness.rs`（私有 Xvfb） | server grab 下窗口创建有界失败、恢复后成功、无效父窗口、DPI 刷新、`check_void` 健康路径与错误路径 |
| `ci/x11-ime.sh` | 首键、重复粘贴、XIM 停止/恢复、慢回复、跨窗口焦点、输入法退出、中文提交、组词中 STOP 后的回退 |
| `ci/x11-ime-start-stopped.sh` | 启动时 XIM server 未运行 |
| `IME_CASE=startup-selection ci/x11-ime.sh <binary>` | 连续 20 次冷启动，每次丢弃一次 `LOCALES` 回复，等过空闲重试后再检查 helper 存活、终端接收输入和失败日志 |
| `IME_CASE=recover-selection ci/x11-ime.sh <binary>` | 停住 fcitx 让按键探活超时；验证 helper 不退出、按键本地回放、fcitx 恢复后自动恢复中文输入 |
| `IME_CASE=supervisor ci/x11-ime.sh <binary>` | 同一终端内分别杀死 helper、停住 helper、重启 fcitx；验证本地回放、退避重启、恢复后中文输入，且 helper/旧进程被回收 |
| `ci/x11-sync-calls.sh` | vendored X11 后端没有新增同步 XIM/Xlib 等待 |
| `ci/x11-roundtrips.sh` | 空闲与持续重绘时没有应用发起的几何/属性/坐标查询 |

2026-12-10 本机复测（ARM64 release、私有 Xvfb、fcitx 4.2.9.8、内置拼音、本地 PTY；旧版为修复前的 0.12.0）：

| 指标 | 旧版 | 修复后 | 修复后 `@im=none` |
| --- | ---: | ---: | ---: |
| 中文选词 → PTY，20 次 p95 | 1497.4 ms | 51.4 ms | 不适用 |
| 英文 20 键连打，全部到达 | 651.5 ms | 94.2 ms | 24.3 ms |
| 英文单键 → PTY，20 次 p95 | 55.2 ms | 58.4 ms | 31.9 ms |

选词和连打的队列延迟已消除大半；这轮英文单键未达到 50ms 或关闭 IME 基线 1.5 倍的目标。
此处测量包含注入工具和终端事件循环，不是搜狗或 SSH 回显的现场验收结果。

## Residual risks

- 真实 UKUI、讯飞插件和原厂图形驱动仍需 72 小时现场观察；Xvfb 不能替代。
- helper 本身仍是一个进程；它被杀死后，正在组词的内容只能丢弃并回放原键。
- helper 退出、selection owner 变化或 UI 回复超时后，UI 丢弃这一代的 IPC，清除组词，并按焦点代次回放待处理按键。事件循环在空闲时也会重试。首次等待 500ms，连续失败时翻倍，最多 30 秒一次。新 helper 连续就绪 30 秒后，下一次故障从 500ms 起重试。
- 替换进程在八秒内需要确认已打开输入法并处理完窗口、允许状态、焦点和候选位置的恢复请求，helper 的每条消息都会刷新这个期限。等待重连及初始化期间使用本地键盘。安全模式、配置禁用和启动探活失败沿用启动策略。可用 `IME_CASE=supervisor bash ci/x11-ime.sh <binary>` 在私有 X11 中验证三类运行期故障。
- 暂停期间已接受的键按原顺序本地回放，可能丢失该键的组词结果（例如选词空格提交的「你好」）；恢复后到下一个键之间的迟到回调会被丢弃，服务器恢复后重新输入即可。
- 已排队的旧 Forward/Commit 在焦点切换前按旧 epoch 投递；异步晚到、且已无对应未确认键的回调仍按当前 epoch 投递，焦点切回同一 XID 时存在窄窗口。
- 预发的 8 个事件排在 Focus/Remove 请求之前；XIM 极慢时切焦或销毁窗口会等前面的按键处理完。回退回放也可能重复一个已由未匹配 Forward 投递、但 Reply 尚未到达的键（窗口很窄）。
- `check_void` 的 250ms 是上限，不是实时保证；服务器恢复后，已排队的请求仍会执行。
- 字体与主题在启动时同步读取系统字体文件；这些路径通常是本地 `/usr/share/fonts`，
  但挂死的网络 home 仍可能推迟首帧。后续应把字体加载移到 worker。
- Mesa/llvmpipe 自己发起的 round trip 不在本 ADR 的控制范围内。

## Alternatives considered

- **只缩短超时 / 增加重试。** 没有解决 UI 等待另一个进程的问题，故障时仍会延迟卡死。
- **在 UI 线程内 fork 一个 XIM 查询。** Xlib 连接不能安全跨进程共享，复杂度高于 helper。
- **直接换成 Tauri/webview。** 迁移是数万行级重写，且 WebKitGTK/GTK/GPU 仍可能阻塞；
  在会话所有权和输出背压完成前不解决当前问题。
- **删除 XIM，只用本地键盘。** 对中文、日文、韩文用户不可接受；helper 是当前代价最低的
  隔离方式。
