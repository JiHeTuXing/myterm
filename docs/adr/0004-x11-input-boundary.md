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
- **按键所有权由 `KeyQueue` 串行化**，一次只把一个键交给 helper；
- **所有可等待的 X11 回复都有期限**，成功、协议错误和超时是三种不同结果；
- **watchdog 只探测和重启 UI**，不把 X 探活放进 UI 的同步路径；
- **输入法失效必须回到本地键盘**，不能因为丢失一个事件而永久吞键。

这不是“X11 不会卡”的承诺。它保证的是：UI 不会无期限地等另一个进程；等待失败时
仍能绘制、回放按键并继续使用本地键盘。

## Invariants

1. UI 线程不直接调用 `XOpenIM`、`XCreateIC`、`XSetICValues`、`XFilterEvent`。
2. 同一时刻最多一个按键处于“已发送、未确认”状态；发送时记录期限。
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

```text
                 push(key)
                    |
                    v
  +------------- Idle -------------+
  |                                |
  | start(now, 200ms)              | reply/confirmed
  v                                |
Sent(key, seq, deadline) ----------+
  |  ^
  |  | await_server(seq, 600ms)
  |  +---------------- AwaitServer
  |
  | no message until deadline
  v
TimedOut
  |-- helper alive: ask server; replay if the key was not consumed
  |-- helper dead:  replay in order, then disable XIM for this launch
```

`Commit` ends composition for text events, but keys that may be the accepting key stay
reserved for the rest of that frame. A `Text` event after a commit is ordinary typing
and must reach the shell.

## Failure matrix

| 故障 | 旧行为 | 现在的行为 |
| --- | --- | --- |
| XIM server 停止响应 | UI 在 `XFilterEvent` 中卡死 | helper 被 watchdog 杀死，UI 收到失败并回放未确认键 |
| XIM server 退出但 selection owner 未变 | 按键被永久过滤 | 周期探活 + 未确认键回放；首次粘贴不再被静默吞掉 |
| 另一个客户端 grab server | 属性查询无期限等待 | `check_void` 在截止时间返回超时，窗口创建失败但不冻结事件循环 |
| void 请求带 X error | 错误被忽略 | barrier 之后检查原请求，返回 `X11Error` |
| 组词中断（`Ime::Disabled`） | 终端保留 preedit，后续按键全吞 | 清空 preedit，恢复本地键盘 |
| 组词中 XIM 被 STOP | 未确认的拼音键在回退时进入 shell | 检测只转发 release 的组词特征，丢弃最大停顿前的队列前缀 |
| 焦点在 A/B 间快速切换 | 旧 Forward/Commit 在新窗口生效 | 事件携带产生时的 epoch；旧 epoch 不消费新键 |
| 29 个 Update 后才有 Reply | 200ms 超时先触发，误回放 | 积压可暂缓，但硬期限仍有限 |

## Test matrix

| 测试 | 覆盖 |
| --- | --- |
| `tests/x11_ime_queue.rs` | 序号、单飞、连续切焦、旧 epoch、积压、`AwaitServer` 期限 |
| `tests/x11_responsiveness.rs`（私有 Xvfb） | server grab 下窗口创建有界失败、恢复后成功、无效父窗口、DPI 刷新、`check_void` 健康路径与错误路径 |
| `ci/x11-ime.sh` | 首键、重复粘贴、XIM 停止/恢复、慢回复、跨窗口焦点、输入法退出、中文提交、组词中 STOP 后的回退 |
| `ci/x11-ime-start-stopped.sh` | 启动时 XIM server 未运行 |
| `ci/x11-sync-calls.sh` | vendored X11 后端没有新增同步 XIM/Xlib 等待 |
| `ci/x11-roundtrips.sh` | 空闲与持续重绘时没有应用发起的几何/属性/坐标查询 |

## Residual risks

- 真实 UKUI、讯飞插件和原厂图形驱动仍需 72 小时现场观察；Xvfb 不能替代。
- helper 本身仍是一个进程；它被杀死后，正在组词的内容只能丢弃并回放原键。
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
