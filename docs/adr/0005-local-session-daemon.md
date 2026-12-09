# ADR 0005：本地终端会话守护进程

- **Status:** Accepted
- **Date:** 2026-12-09
- **Baseline:** 0.12.0
- **Supersedes:** 无
- **相关：** [ADR 0004](0004-x11-input-boundary.md)

## Context

ADR 0004 把 X11/XIM 的等待移出了 UI 线程，但本地 shell 仍然由 UI 进程持有。窗口
因驱动、输入法或文件系统卡死时，watchdog 只能替换整个进程，PTY、shell 和 scrollback
一起消失。即使 watchdog 能重新打开窗口，用户也要重新 `cd`、重新跑命令。

Terax 的可靠性来自“后端拥有会话，UI 只显示”。对 myterm 来说，不需要立刻换
Tauri：把本地 PTY 的所有权移到一个独立进程，就能得到同样的关键性质。

## Decision

同一个可执行文件增加隐藏模式 `--mytermd`。UI 在第一次打开本地终端时自动启动它，
通过 `store_dir()/mytermd.sock`（0600）连接；配置路径过长时改用
`XDG_RUNTIME_DIR/myterm/mytermd-<hash>.sock`（按配置目录区分），没有私有短路径则不启用 daemon。

- 守护进程拥有本地 PTY 的 master fd、子进程和输出历史；
- UI 只持有 attach 连接、输入 channel 和终端模拟器；
- 一个 pane 一个 session id（UUID），保存在 `window.toml` 的 `PaneState.daemon_id`；
- UI 重启后按 id attach；会话存在则回放历史，不存在才创建新 shell；
- 普通退出（`on_exit`）关闭会话；崩溃或 watchdog `exec` 不经过 `on_exit`，会话保留；
- SSH/SFTP/monitor 仍由现有连接 actor 持有，不在本 ADR 范围内。

### 协议

长度前缀二进制帧：`u32 payload_len`、`u8 kind`、payload。输出是热路径，不经过
JSON/base64。

客户端 → 守护进程：

| kind | 含义 |
| --- | --- |
| `ATTACH` | session id、shell、cols、rows |
| `INPUT` | 原始按键字节 |
| `RESIZE` | rows、cols |
| `DETACH` | 保留会话，等下一次 attach |
| `CLOSE` | 结束会话 |
| `CLOSE_UNUSED` | 仅当没有其他订阅者时结束会话；用于关闭 attach 失败后无人认领的新会话 |

守护进程 → 客户端：

| kind | 含义 |
| --- | --- |
| `REPLAY` | flags（created/truncated）+ 历史原始字节 |
| `OUTPUT` | 新输出 |
| `EXIT` | 退出码，`-1` 表示被信号结束 |
| `ERROR` | 可读错误 |

### 有界性

| 资源 | 上限 |
| --- | --- |
| 单会话原始历史 | 4 MiB，超出后从最旧整块丢弃并标记 truncated |
| 同时存在的会话 | 32 |
| 每订阅者待写队列 | 64 帧，满则暂停读取 PTY，向 shell 施加背压 |
| 每会话待写 PTY 输入 | 16 MiB |
| UI 待写 daemon 输入 | 16 MiB |
| attach 完成前暂存的按键 | 16 MiB，超出丢弃并记录；flush 时按 8 MiB 分帧 |
| 输入/输出单帧 | 9 MiB（含 8 MiB 粘贴的 bracketed 标记余量） |
| UI 输出 channel | 256 帧（沿用现有 `TermSink`） |

### 生命周期

```text
UI 启动本地 pane
  -> attach(id)
       |- 会话存在: resize + REPLAY + OUTPUT...
       |- 不存在: spawn_raw + REPLAY(created) + OUTPUT...
       |- shell 退出: EXIT，session 标记 dead
  -> UI 崩溃/ watchdog exec: socket 关闭，session 进入 detached
       -> 60s 内 attach: 继续
       -> 超时: close/reap
  -> UI 正常退出: CLOSE
       -> 5s 后从 map 移除
  -> 空闲且无会话 60s: daemon 退出并删除 socket
```

## Invariants

1. socket 文件 0600；Linux 上用 `SO_PEERCRED` 校验对端 uid。
2. UI 线程不连接 daemon、不等待 attach；attach 在 worker 线程完成，失败回退到进程内
   PTY。attach 期间的按键先进入有界缓冲区，backend 安装时按序写入，不能静默丢失。
3. 一个 session 只有一个 reader 线程；输入/缩放在独立 writer 线程，PTY 写入阻塞不能
   堵住 CLOSE/RESIZE。
4. 每个队列都有上限；没有上限的 `Vec`/channel 不能出现在输出、输入或历史路径。
5. 历史回放使用原始字节，查询回复被丢弃；终端的 screen、scrollback 和模式一起恢复。
6. `DETACH` 保活，`CLOSE` 结束；普通窗口关闭走 `CLOSE`，崩溃不走。
7. shell 子进程被杀死后必须 `waitpid`，不能留 zombie。

## Failure matrix

| 故障 | 行为 |
| --- | --- |
| daemon 未运行 | UI worker 启动它；失败则直接用进程内 PTY |
| socket 存在但无进程 | 删除 stale 文件后重新 bind |
| 另一个用户连接 | `SO_PEERCRED` uid 不符，拒绝 |
| 另一个用户占用 socket | 客户端也校验 peer uid；服务端拒绝删除非本人 socket |
| UI 崩溃 | socket EOF，session detached，60s 后回收 |
| shell 自己退出 | reader 收到 EOF，reap，发送 EXIT |
| shell 不读输入 | 输入队列 16 MiB 上限，超出丢弃并记录；CLOSE 仍可处理 |
| UI 不读输出 | 每订阅者 64 帧上限，满则暂停读 PTY，shell 被背压；历史仍保留 |
| 历史超过 4 MiB | 从最旧整块丢弃，`truncated` 标志；attach 时先 reset |
| daemon 被 SIGKILL | PTY master 关闭，shell 收到挂断并退出 |
| 普通窗口关闭 | `on_exit` 发送 CLOSE；会话结束 |
| attach 期间关闭视图 | 新建会话发 `CLOSE_UNUSED`；已被新视图接管的会话继续运行 |
| 回放无法送达 | 本次 attach 创建的新会话发 `CLOSE_UNUSED`；复用会话只断开连接 |

## Test matrix

| 测试 | 覆盖 |
| --- | --- |
| `tests/local_daemon.rs` | attach、输入、输出、DETACH、重连回放、shell 退出、慢视图背压、`CLOSE_UNUSED` 只关闭无人复用的会话 |
| `src/daemon.rs` unit tests | 帧编解码、attach 参数、非法 id、单帧大粘贴余量、长路径回退 |
| `src/ui/app.rs::a_hidden_pane_does_not_run_on_every_frame` | 隐藏 pane 10 Hz 降频 |
| 手工 Xvfb 脚本 | 启动本地 tab、`export` 变量、`kill -9` UI、重启后变量仍在 |
| 现有 `x11-ime` / `x11-roundtrips` | daemon 改动不改变 X11 输入路径；脚本设置 `MYTERM_DISABLE_DAEMON=1`，避免测试留下后台进程 |

## Residual risks

- SSH 会话仍在 UI 进程；本 ADR 只解决本地 PTY。SSH daemon 化是下一步。
- 历史回放是原始字节。超过 4 MiB 且截断时，最早的一段可能从转义序列中间开始；先
  发送 reset，仍不能保证所有终端程序都能完美恢复。
- 回放会丢弃查询回复，避免旧 UI 已答复的 DSR/DA 被重复注入。若旧 UI 在答复前就
  崩溃，程序仍可能等待该回复；这是为了避免重复响应而保留的已知取舍。
- daemon 继承启动它的 UI 的环境（`DISPLAY`、`XAUTHORITY`、`PATH`）。UI 以不同环境
  重启后，新建会话仍使用 daemon 的旧环境。
- 配置目录路径过长时，socket 放到 `XDG_RUNTIME_DIR/myterm`；没有可用的私有短路径时
  不启用 daemon，而不会退回到可预测的 `/tmp` 名称。
- 子进程退出与 `waitpid` 成功之间有一个极短的 pid 复用窗口；`close` 可能向刚被回收
  的 pid 发信号。Linux `pidfd` 能彻底消除它，但 Kylin V10 的 4.19 内核没有该接口。
- daemon 退出后，`mytermd.log` 可能保留诊断信息；不包含终端输入输出历史。
- 真实 UKUI/讯飞/长期运行仍需现场验证；Xvfb 只能证明进程与协议行为。

## Alternatives considered

- **把 PTY 留在 UI，只加 watchdog 重启。** 已证明会丢 shell。
- **每个 tab 一个 daemon 进程。** 进程数和监控成本高，socket 协议已经能隔离会话。
- **用 systemd --user 管理 daemon。** 部署依赖桌面 session 和 systemd 版本，Kylin
  V10 上不可靠；随 UI 启动更简单。
- **把 SSH 也一次搬进 daemon。** 连接 actor、主机密钥、SFTP、tunnel 状态面太大，
  先验证本地 PTY 的协议和生命周期。
