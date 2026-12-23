# myterm

[![Release](https://img.shields.io/github/v/release/JiHeTuXing/myterm?label=release)](https://github.com/JiHeTuXing/myterm/releases)
[![Build](https://img.shields.io/github/actions/workflow/status/JiHeTuXing/myterm/release.yml?label=build)](https://github.com/JiHeTuXing/myterm/actions/workflows/release.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-4b7dbe.svg)](LICENSE)

**myterm 是一个原生 SSH / SFTP / SCP 工作站。**

在一个窗口里连接服务器、查看日志、管理文件和运行任务。myterm 集成多标签终端、会话管理、SFTP 文件浏览器、传输队列、SSH 隧道和反向工作区，同时提供三个 OpenSSH 风格的命令行工具。

| 工作场景 | 功能 |
| --- | --- |
| 连接与排障 | SSH / 本地终端、多标签切换、会话分组与搜索、中英文混排和彩色日志 |
| 一屏多机 | 标签页内拆分多个视图共用一条连接、同步输入、发送命令到多个标签页 |
| 部署与文件管理 | 远程 / 本地双栏 SFTP、文件夹递归上传下载、逐文件进度和取消、远程权限编辑 |
| 服务器调用本机资源 | 多目录反向工作区、Linux sshfs 挂载、本机任务执行、日志与退出码 |
| 连接基础设施 | 本地 / 远程 / SOCKS5 隧道、JumpServer SSH / SFTP 接入、服务器状态监控 |
| 日常使用 | 中英文界面、四套界面主题、六套终端配色、可配置快捷键、会话文件可选加密、标签页恢复 |

![myterm：多标签 SSH 终端、拆分视图、SFTP 侧栏与服务器状态](docs/gui.png)

*功能界面：左侧管理会话，中间是终端，右侧浏览 SFTP 文件，底部显示服务器状态。截图在银河麒麟 V10 SP1 上对本机 SSH 服务拍摄，输出为真实命令结果。*

[下载](#下载) · [功能截图](#功能截图) · [开始使用](#开始使用) · [反向工作区](#反向工作区) · [GUI 功能](#gui-功能) · [源码构建](#从源码构建) · [配置](#配置与数据) · [开发与测试](#测试)

## 功能截图

### 一屏多机：拆分视图

一个标签页可以向右或向下拆成多个视图，共用同一条 SSH 连接——不用为每一台机器重新握手。每个视图有独立编号和关闭按钮，`Ctrl+Shift+I` 可以把输入同步到本标签页所有视图。

![拆分视图：左右两个终端共用一条连接，各自执行命令](docs/screenshots/split.png)

### 发送命令到多个标签页

底部一行，可输入多行命令，选择发往当前标签页或所有已连接标签页，并可设置命令之间的间隔。下面是三条命令同时发到两个视图后各自的执行结果。

![发送命令栏：多行输入、目标选择、间隔设置，两个视图同时执行](docs/screenshots/sendbar.png)

### 界面主题、终端配色与快捷键

界面主题和终端调色板可以独立选择，字体、行距、回滚行数可调整。快捷键可以在设置里点一下按钮直接按新的组合键改，无需编辑配置文件。

![设置：四套界面主题、六套终端配色、字体与键盘快捷键](docs/screenshots/settings.png)

### 远程与本地双栏文件管理

SFTP 可以作为独立标签页打开，也可以停靠在终端右侧（见首图右侧）。双栏界面用于浏览远程与本地目录，支持上传、下载、拖放、目录操作及文件属性查看。

### 多目录反向工作区

为每个客户端目录设置服务器路径，并分别控制文件修改和本机程序执行权限。启用挂载需要服务器具备 sshfs/FUSE；连接后可通过 GUI 或服务器端 `myterm-workspace` 提交本机任务、查看日志并取消任务。

## 下载

正式发布版：[GitHub Releases](https://github.com/JiHeTuXing/myterm/releases)

| 平台 | 安装包 | 运行方式 |
| --- | --- | --- |
| 银河麒麟 V10 / 统信 UOS（arm64） | [deb](https://github.com/JiHeTuXing/myterm/releases) | `sudo dpkg -i ./myterm_*_arm64.deb` |
| 银河麒麟 V10 / 统信 UOS（x86-64） | [deb](https://github.com/JiHeTuXing/myterm/releases) | `sudo dpkg -i ./myterm_*_amd64.deb` |
| Windows x86-64 | [ZIP](https://github.com/JiHeTuXing/myterm/releases) | 解压后运行 `myterm.exe` |

麒麟系统的安装步骤、`dpkg` 校验失败和窗口打不开的处理见 [README-build.md](README-build.md)。

每个压缩包都包含图形客户端 `myterm`、`LICENSE`、`README.md` 和使用文档。Release 资产页提供每个文件的 SHA-256 摘要。

Linux 版本面向 glibc 2.28 及以上环境，银河麒麟 V10（glibc 2.30）和统信 UOS 可以直接安装。

## v1.0.3 修复

- 修复慢链路或高负载服务器上，打开 exec 等通道超时会主动断开整条 SSH 连接、导致同一连接上的多个终端和标签页一起掉线的问题。超时或取消现在只结束本次通道操作，并会关闭晚到的通道确认。
- cwd 探测限制为 2 秒并支持取消，失败后按 5/10/20/30 秒退避；服务器状态监控在失败或慢采样时自动退避，降低繁忙主机的探测压力。
- 连接断开时界面显示真实原因（服务端断开消息或传输错误），且不会被随后到达的通用“连接已断开”提示覆盖。

## v1.0.2 加固

- 终端 resize 的宽字符边界清理集中到 Row 层；缩窄时会同步裁剪 scrollback，并清除失效的 wrap 标记，避免历史行残留半个全角字符。
- 修复高度变化误清 wrap、跨尺寸 `contents_diff`/`rows_diff`、1 行终端换行、光标位置查询和鼠标按钮编码的边界问题。
- 增加宽字符、scrollback、1 行/最大尺寸、diff 和随机 resize 的不变量测试。

## v1.0.1 修复

- 修复拖动文件管理器列宽/面板边框使终端缩窄时，全角字符被截成半个、下一次终端写入触发 panic 退出的问题。
- 终端 resize 后会清理边界上的孤立宽字符；alternate screen 同样生效，并统一最小终端尺寸。
- 普通 panic 现在会写入配置目录下的 `crash/` 报告，包含版本、构建号、commit、线程、位置和回溯，不再只依赖 `~/.xsession-errors`。

## v1.0.0 更新

- 顶部和侧边标签栏都可以拖动排序，拖动时显示插入位置；当前标签会跟随移动，布局照常自动保存。
- 书签窗口和会话侧栏支持拖动排序。把会话拖到另一个会话上，会按落点插入，并归入目标所在的文件夹。
- 文件管理器的列分隔线只出现在表头，文件行不再有纵向网格线。
- 版本进入 1.0：正式版本直接使用 `v1.0.0` 这样的标签发布。

## v0.12.0 源码更新

- 本地终端移入会话守护进程 `mytermd`。窗口崩溃或被 watchdog 重启后，本地 shell、scrollback 和正在运行的任务仍在；恢复窗口按 pane id 重新连接，普通关闭窗口仍会结束会话。
- `mytermd` 使用 0600 Unix socket 和 `SO_PEERCRED` 校验；输出历史限制 4 MiB、待写输入 16 MiB，daemon 每视图 64 帧、UI 每视图 256 帧。视图读得慢时暂停读取 PTY，让 shell 自己等待，而不是把视图误报成已退出。
- 隐藏标签页的输出改为 10 Hz 后台泵送；后台运行 `yes` 不再按每一块输出唤醒可见终端。
- 新增 [ADR 0005](docs/adr/0005-local-session-daemon.md)，记录本地会话守护进程的协议、生命周期和剩余风险。

## v0.11.3 源码更新

- XIM 助手等待转发事件的时间从 16ms 放宽到有限窗口；输入法确认、静默消费和失联分别处理，晚到的提交不再落到下一个键或新窗口。
- 输入法失效时清掉终端自己的 preedit，后续按键和同批普通文本不会被永久吞掉；确认候选的 Enter 仍不会执行命令。
- 粘贴、跟踪命令行、workspace 响应和本地隧道连接加入字节/数量上限；SFTP 子系统打开串行化，避免并发打开泄漏会话。
- X11 void 请求有期限并保留协议错误；server grab 下窗口创建会在截止时间失败，服务器恢复后可以继续创建。
- 反向工作区请求增加期限，SCP 本地目录检查和设置目录创建移出 UI 线程；修正默认主题文案与配置命令的 shell 引号。
- 新增 [ADR 0004](docs/adr/0004-x11-input-boundary.md)，记录 X11 输入与 XIM 的进程边界、失败语义和测试矩阵。

## v0.11.2 源码更新

- Linux X11 的按键过滤改为异步。输入法失联时，当前窗口排队的按键按顺序交给本地键盘处理。
- 启动时读取窗口管理器原子、刷新修饰键映射和请求窗口提醒使用有期限的 X11 回包。卡顿报告记录最近一次回包超时和输入法助手状态。

## v0.11.0 更新

- 会话 vault 升级到格式 v2；0.10.16 及更早版本无法读取，升级/降级前请同时备份三个数据文件。
- 解锁、启用加密和修改密码的密钥派生移到后台线程，界面在等待期间冻结表单并显示进度；写入协调器会拦住改密期间产生的旧格式快照。
- Unix 单实例转交增加协议版本、对端身份校验和有界队列，拒绝转交使用退出码 3；Windows 命名管道同时校验两端用户。
- 只读窗口不再写会话、历史、布局或主机密钥；关闭最后一个可恢复标签会可靠地清空布局。
- 远程命令执行增加总输出上限、打开/读取超时、并发槽和可回收的 CLOSE 清理。
- SFTP 列目录限制单次读取条目数并在错误时关闭句柄；浏览器提示截断，递归操作继续拒绝不完整列表。
- 终端支持 OSC 8 链接点击，`CSI 16 t` 按实际物理像素回复；搜索会随新输出刷新，避免命中位置过期。

## v0.5.0 更新

- 拆分视图：一个标签页拆成多个终端，共用同一条 SSH 连接；支持左右/上下拆分、视图切换和关闭。
- 同步输入：一个视图里敲的命令同时送到本标签页其他视图。
- 发送命令栏：底部一行输入多行命令，可发往当前标签页或所有已连接标签页，并设置命令间隔。
- 标签页恢复：下次启动恢复上次的标签页和拆分布局，恢复的标签页不自动连接。布局每 5 秒自动保存，强制结束或断电后同样可以恢复。
- 可配置快捷键：设置里点一下按钮即可按下新组合键，支持 `Alt+[` / `Alt+]` 切换标签页、`Alt+1`~`Alt+9` 直达。
- 终端中的网址可以直接点击打开；右键粘贴为可选项（默认关闭，Shift+右键仍是菜单）。
- 界面：窗口不使用系统标题栏，标题、菜单与窗口按钮合并为一行；侧边栏与工具栏的重复入口已移除。
- 移除 wgpu 与 wayland 后端。程序统一使用 OpenGL，安装包从 8.5 MB 减小到 6.7 MB。
- 修正：中文会话名截断地址、URL 在中文后无法命中、新建标签提前展开 SFTP 面板、打包脚本的 glibc 下限标注。

## v0.3.5 更新

- SSH 终端的右键菜单采用与 SFTP 相同的样式，支持点击菜单外或按 `Esc` 关闭。

详细说明见 [v0.3.5 发布说明](docs/release-0.3.5.md)。

## v0.3.4 更新

- Windows 下 JumpServer 的 SSH/SFTP 连接复用已运行的 myterm 窗口，新建并选中标签页，恢复最小化窗口。
- 支持窗口初始化期间接收连接及并发唤起；接收窗口关闭后，其他已打开窗口可接管后续连接。
- 临时连接参数通过本机命名管道转交，不写入磁盘；手动启动多个窗口的行为保留。

详细说明见 [v0.3.4 发布说明](docs/release-0.3.4.md)。升级后请重启已有窗口，使其具备接收连接的能力。

## v0.3.3 更新

- 新增 Classic 终端配色，提供深灰背景和高饱和的青色、绿色、黄色。
- 默认使用系统等宽字体，保留框线、方块和中文字符的字体回退。
- 修正 ANSI 反色时默认前景、背景及粗体颜色的解析，改善终端菜单和表头的可读性。
- 原生 Windows 标题栏随主题变化：Win11 使用主题颜色，Win10 使用系统深色或浅色标题栏。

详细说明见 [v0.3.3 发布说明](docs/release-0.3.3.md)。Win10 的标题栏绘制、输入和高 DPI 表现仍需实机确认。

## v0.3.2 更新

- 恢复系统原生标题栏，撤回自绘标题栏、无边框缩放热区和反复刷新原生框架，针对 Win10 界面抖动问题。
- 关闭 Windows 原生窗口主题同步；Win10 启动时清除窗口库的深色样式覆盖，使用标准浅色标题栏，应用内部主题继续保留。
- 修正输入法候选窗口定位，将候选排除区域限制在终端光标，保留非英文输入与 SSH 连接后自动聚焦。

详细说明见 [v0.3.2 发布说明](docs/release-0.3.2.md)。Win10 的点击、输入和高 DPI 显示仍需实机确认。

## v0.3.1 更新

- SSH shell 就绪后自动聚焦终端，切换标签页后可直接输入。
- 支持中文、日文、韩文等输入法预编辑和 UTF-8 输入，候选窗口跟随终端光标，选字回车不会误执行远端命令。
- 统一主字体与中文回退字体的文字基线，修正中英文混排时上下错位。
- 更新 README 与功能截图，展示 SSH、SFTP 双栏文件管理、反向工作区和外观设置。

详细说明见 [v0.3.1 发布说明](docs/release-0.3.1.md)。截图拍摄版本与演示数据说明见 [截图说明](docs/screenshots/README.md)。

## v0.2.3 更新

- 新增反向工作区，可配置多个客户端目录及各自的 Linux 服务器挂载位置，例如 `E:\AI\Strata-data` → `/data/sss`。
- 支持通过 sshfs/FUSE 真实挂载，服务器编辑器和命令可以直接访问目录；缺少 sshfs 或挂载失败时保持 SSH 连接，并显示安装或错误提示。
- 新增 GUI“在本机运行”和服务器端 `myterm-workspace` 命令，可在客户端运行程序，读取实时日志、退出码，后台执行或取消任务。
- 服务器端运行入口只需 Shell、curl 和常见系统工具，无需 Python 或 jq；支持中文命令，日志滚动后按字节偏移继续读取。
- 修正 SSH 远程转发的目标路由，让工作区控制通道和已有远程隧道连接到指定的客户端端口。

详细说明见 [v0.2.3 发布说明](docs/release-0.2.3.md)。上一版本的 JumpServer 集成及 Windows 标题栏改进见 [v0.2.2 发布说明](docs/release-0.2.2.md)。

## 开始使用

1. 解压对应平台的安装包，启动 `myterm`。
2. 点击「新建 SSH 会话」，填写主机、端口、用户名及认证方式，保存并连接。
3. 首次连接时核对服务器的主机密钥指纹，再决定是否信任。
4. 在终端执行命令，通过右侧 SFTP 浏览器管理文件；需要时打开传输队列查看任务。

也可以从命令行启动图形客户端：

```bash
myterm --local
myterm user@example.com
myterm --sftp user@example.com
myterm user@example.com -p 2222 -i ~/.ssh/id_ed25519
myterm --session "Production"
```

`--session` 按已保存会话的名称查找。Windows PowerShell 中，在解压目录运行程序时需要使用 `./myterm.exe`；三个 CLI 工具也可以加入 `PATH` 后使用。

### JumpServer 调用

支持由已安装的 JumpServer 官方客户端启动 myterm，通过堡垒机网关连接 SSH 终端或使用 SFTP 传输文件。
最低支持 JumpServer Client **v2.1.4（Windows）**：旧版通过 `config.json` 适配，
新版保留 v4.1.9 的索引插件方式，安装器按配置格式选择。
Windows 下正常打开 myterm 时会自动检查已安装客户端的 SSH 和 SFTP 配置；缺少连接配置时先关闭对应的
JumpServer 桌面客户端，备份并写入配置。两项均已配置时不关闭、不重复写入。客户端 4 秒内未正常退出时会结束对应桌面进程；由 JumpServer 唤起的连接窗口跳过自动配置。
配置位于受保护目录且无写权限时会提示失败原因，可用管理员身份重新打开。
之后重新打开 JumpServer，以 SSH 客户端方式连接资产，或以 SFTP 客户端方式浏览目录、上传和下载文件。
Windows 下已有 myterm 接收窗口时，JumpServer 连接会在该窗口中新建并选中标签页，恢复最小化窗口；否则正常启动应用。临时连接参数通过本机命名管道转交，不写入磁盘。
自定义路径、手动安装及恢复见 [JumpServer 集成说明](integrations/jumpserver/README.md)。临时连接仅保留在当前窗口内存中，
不会自动加入已保存会话；SSH 模式默认关闭附带的 SFTP 面板；SFTP 模式直接打开文件浏览器。两种模式均关闭 SSH agent 和服务器监控。

## GUI 功能

### 会话与终端

- 保存 SSH、SFTP、SCP 和本地终端会话。
- 用文件夹组织会话，支持搜索、重命名、删除和右键操作。
- 多标签终端，支持远程 shell、本地 PTY / Windows ConPTY、窗口标题、响铃、滚动回看和鼠标上报。
- 鼠标拖动选中文字时实时显示选区，支持反向拖选和跨行选择。
- 终端右键菜单在窗口边缘自动调整位置，不会被底部或右侧裁切。
- 支持 16 色、256 色、24 位真彩色、VT/ANSI 查询、OSC 颜色设置和 DEC 特殊图形字符集。
- 中文回退字体与英文使用统一基线，中文保持双列占位，混排日志和后续列位置保持对齐。
- 终端里出现的 `http(s)` / `ftp` 地址可以直接点击打开，句末标点不会被当成地址的一部分。
- 字体缩放（`Ctrl+Alt+=` / `Ctrl+Alt+-` / `Ctrl+Alt+0`），滚动条可拖动，`Ctrl+Shift+G` 在回滚历史里查找。

### 拆分视图与批量执行

- 一个标签页可以向右（`Ctrl+Shift+D`）或向下（`Ctrl+Shift+E`）拆分，所有视图共用同一条 SSH 连接。
- `Ctrl+Shift+X` 关闭当前视图，`Ctrl+Tab` 在视图之间切换；每个视图有一个最多 8 个的合理上限。
- 同步输入（`Ctrl+Shift+I`）：一个视图里敲的命令同时送到本标签页的其他视图。
- 发送命令栏（`Ctrl+Shift+Enter`）：底部一行，可输入多行命令，选择发往当前标签页或所有已连接标签页，并可设置命令间隔，避免命令挤在一条连接上。

### 会话恢复与快捷键

- 关闭窗口后再次启动，会恢复上次的标签页与拆分布局。恢复的标签页是空闲状态，不会自动拨号，点按钮才连接。
- 布局每 5 秒自动保存一次，程序崩溃、被强制结束或断电后同样可以恢复。
- 快捷键可以在设置里点一下按钮，直接按下新的组合键完成修改；冲突的组合会提示，`Alt+[` / `Alt+]` 切换标签页，`Alt+1`~`Alt+9` 直达对应标签页。

### SFTP 文件浏览器

- 终端右侧停靠远程 / 本地双栏文件浏览器；窄窗口自动切换为单栏模式。
- 浏览目录、前进后退、返回上级、刷新、新建目录、重命名、删除和属性查看。
- 文件上传、下载、另存为和拖放操作。
- 上传文件夹时递归保留目录结构；文件夹中的每个文件单独显示大小、速率、状态和进度。
- 空目录、空文件和嵌套目录都会保留；传输可以单独取消，进度列表支持滚动查看。
- 属性窗口支持查看大小、时间和权限，并可直接修改远端权限。

### 反向工作区

在 GUI 登录服务器 A 后，可以让 A 访问客户端电脑的指定目录，并在 A 的 SSH 终端提交命令，让程序在客户端执行。

1. 编辑会话 →「反向工作区」，启用共享，添加一个或多个“客户端 → 服务器”目录映射。
2. 需要真实挂载时勾选「在服务器上挂载目录」；需要编辑文件或执行程序时，分别勾选对应权限。
3. 保存并重新连接。界面显示每个目录的挂载状态，例如「已挂载 E:\AI\Strata-data:/data/sss」。
4. 点击终端上方「复制服务器端配置命令」，粘贴到服务器的 POSIX shell 执行一次；随后在同一 shell 中使用：

```sh
# 以下命令在服务器 A 的 SSH 终端输入，实际在 Windows 客户端运行
myterm-workspace run 'hostname; Get-Location' --cwd /data/sss
myterm-workspace run 'python main.py' --cwd /data/sss --timeout 600

# 后台运行后，使用返回的任务 ID 查看日志或取消
myterm-workspace run 'python main.py' --cwd /data/sss --detach
myterm-workspace logs 1 --follow
myterm-workspace cancel 1
```

服务器需要允许 SSH 远程 TCP 转发；真实挂载还需要 Linux、sshfs/FUSE 和挂载权限。缺少 sshfs 不会阻止 SSH 登录，运行通道仍可使用。`myterm-workspace` 只依赖 Shell、curl 和常见系统工具，不需要服务器安装 Python 或 jq；运行 Python 等程序时，解释器只需安装在实际执行程序的客户端电脑上。Windows 客户端使用 PowerShell，Unix 客户端使用 `/bin/sh`。

也可以点击 GUI「在本机运行」提交命令和查看日志。省略 `--cwd` 使用第一个映射目录；重新连接或打开新 shell 后需重新执行配置命令。配置命令中的 `curl --noproxy '*'` 只让本次工作区请求绕过代理，不修改服务器的代理环境变量。

详细说明：[目录挂载与接口](docs/reverse-workspace.md) · [从服务器 SSH 终端运行客户端程序](docs/server-client-execution.md)。

### 传输、隧道与监控

- SFTP 传输队列提供精确字节数、进度条、速率、状态和取消操作。
- 支持本地转发 `-L`、远端转发 `-R` 和动态 SOCKS5 转发 `-D`。
- 支持密码、公钥、ssh-agent、Windows Pageant 和键盘交互认证。
- 使用 OpenSSH `known_hosts` 格式校验主机密钥，并兼容 `~/.ssh/known_hosts`。
- 可选的服务器状态栏：CPU、内存、交换分区、网络速率、运行时间、登录用户和磁盘使用率。

### 外观

支持简体中文和英文界面，语言默认跟随系统。设置中可切换现代、朴素、复古、纸张四种外观，以及 myterm Dark、Charcoal、Retro Amber、Classic、myterm Light、Xterm 六套终端调色板，并可调整字体、字号、行距和回滚行数。Classic 提供深灰底色和高饱和的 ANSI 颜色。终端默认使用系统等宽字体，内置 Hack 作为回退，并为框线、方块等字符提供字体回退。

窗口不使用系统标题栏：标题、菜单和最小化 / 最大化 / 关闭按钮画在同一行，拖动这一行移动窗口，四周边缘可以调整大小。这样在麒麟、统信和各种桌面环境下外观一致，也省下一行被标题栏占用的高度。应用内的界面主题和终端配色可独立设置。

侧边标签栏可以设置为折叠成图标，鼠标移入时展开；文件列表默认显示名称、大小、修改时间，也可在设置中加入权限、所有者、分组。书签栏和文件浏览器各自跟随所在侧，隐藏后恢复按钮留在同一侧。

### 常用快捷键

全部快捷键可在设置中修改，下表是默认值。

| 快捷键 | 操作 |
| --- | --- |
| `Ctrl+Shift+T` / `Ctrl+Shift+N` | 新建本地终端 / 新建会话 |
| `Ctrl+Shift+W` / `Ctrl+Shift+X` | 关闭当前标签 / 关闭当前视图 |
| `Ctrl+Shift+C` / `Ctrl+Shift+V` | 复制 / 粘贴 |
| `Ctrl+Shift+D` / `Ctrl+Shift+E` | 向右 / 向下拆分视图 |
| `Ctrl+Shift+I` | 同步输入到本标签页所有视图 |
| `Ctrl+Shift+Enter` | 打开发送命令栏 |
| `Ctrl+Shift+G` | 在终端中查找 |
| `Ctrl+Shift+B` / `Ctrl+Shift+H` | 显示或隐藏 SFTP 浏览器 / 会话侧栏 |
| `Ctrl+Shift+R` | 重新连接或重新打开当前会话 |
| `Ctrl+Shift+S` / `Ctrl+Shift+U` | 设置 / 传输队列 |
| `Ctrl+Shift+F` | 专注模式（隐藏侧栏与状态栏） |
| `Ctrl+Shift+Y` | 命令历史 |
| `Ctrl+Shift+A` | 关于 |
| `F11` | 全屏 |
| `Alt+]` / `Alt+[` | 下一个 / 上一个标签 |
| `Alt+1` 至 `Alt+9`、`Alt+0` | 切换到第 1 至第 10 个标签 |
| `Alt+Down` / `Alt+Up` | 在拆分视图之间切换 |
| `Ctrl+Alt+=` / `Ctrl+Alt+-` / `Ctrl+Alt+0` | 放大 / 缩小 / 重置字号 |

常用的 `Ctrl+C`、`Ctrl+A`、`Ctrl+L` 等组合键交给终端中的程序处理。

## 从源码构建

要求：

- Rust 1.85 或更新版本
- Windows：stable MSVC 工具链
- Linux：Rust 工具链和 C 编译器
- macOS：Xcode Command Line Tools

```bash
git clone https://github.com/JiHeTuXing/myterm.git
cd myterm

cargo run
cargo run -- --local
cargo run -- user@example.com

cargo build --release
```

Release 构建会在 `target/release/` 生成四个程序。Windows 构建会尝试使用 Windows SDK 的 `rc.exe` 将 `assets/icon.png` 编译进程序图标；找不到时会保留默认图标，不会让构建失败。

## 配置与数据

默认数据目录：

| 系统 | 目录 |
| --- | --- |
| Windows | `%APPDATA%/myterm/` |
| Linux | `~/.config/myterm/` |
| macOS | `~/Library/Application Support/myterm/` |

主要文件：

| 文件 | 内容 |
| --- | --- |
| `config.toml` | 主题、字体、回滚、默认会话、窗口状态和更新设置 |
| `sessions.toml` | 会话、文件夹、启动脚本、隧道和反向工作区映射及权限；启用加密后为加密二进制文件 |
| `known_hosts` | myterm 使用的主机密钥库 |

设置 `MYTERM_HOME` 可以把整个数据目录移动到其他位置，例如 U 盘。调试时设置 `RUST_LOG=debug`；排查 SSH 传输问题时可以用 `RUST_LOG=myterm=debug,russh=debug`，需要固定 SSH cipher 做对照时设置 `MYTERM_SSH_CIPHER=aes256-gcm@openssh.com`（留空或只含空白时忽略；其他值只接受默认安全列表中的完整名称：`chacha20-poly1305@openssh.com`、`aes256-gcm@openssh.com`、`aes256-ctr`、`aes192-ctr`、`aes128-ctr`；不在列表中的值会在首次建立 SSH 连接时被忽略并保持默认优先级，设置 `RUST_LOG=warn` 可看到告警）。

同一个数据目录只允许一个主窗口，避免两个进程互相覆盖会话和布局。需要并行运行第二个实例时使用 `myterm --profile <名称>`：它会得到独立的会话、窗口布局、命令历史和实例锁。`--host` / `--session` 启动也遵守单实例规则。

### 本机会话加密

会话文件加密可在“设置 → 管理加密与密码”中启用、关闭或修改密码。首次使用时，在首次新建会话并确认保存后询问是否设置密码；已有 `sessions.toml` 的用户升级后，启动时询问一次。选择设置后立即加密当前会话文件；选择暂不加密后，可随时从设置中启用。

启用后，启动时需要密码才能读取会话。选择“暂不解锁”后仍可使用软件，但新增会话仅保留在内存中，不会写入 `sessions.toml`，也不会再次提示设置密码；之后解锁会恢复文件中的原会话列表，临时会话不会自动合并保存，已打开的连接仍可继续使用。

会话密码只用于派生密钥，不写入 `config.toml`；当前版本不提供系统凭据库自动解锁，启用加密后每次启动都需要手动输入。

加密使用 PBKDF2-HMAC-SHA256（600,000 次迭代、随机盐）派生密钥及 AES-256-GCM，每次保存生成新的随机 nonce 并校验文件完整性。密码无法找回，请单独妥善保管。下列示例仅适用于未加密文件：

```toml
[[session]]
name = "Production"
folder = "Clients"
protocol = "ssh"
host = "192.0.2.10"
port = 22
username = "root"
private_key = "C:/Users/me/.ssh/id_ed25519"
use_agent = true
sftp_panel = true
# 每 60 秒探测一次；0 = 永久保持，N = 连续 N 次无响应后断开
keepalive_max = 0
startup_script = "tmux attach || tmux"

[[session.tunnels]]
kind = "local"
listen_port = 8080
remote_host = "localhost"
remote_port = 80

[session.workspace]
enabled = true
mount = true
writable = true
allow_exec = true
remote_port = 0

[[session.workspace.mappings]]
local_path = "E:/AI/Strata-data"
remote_path = "/data/sss"

[[session.workspace.mappings]]
local_path = "E:/AI/tools"
remote_path = "/data/tools"
```

## 技术架构

myterm 不依赖本机 OpenSSH、Electron 或 WebView。SSH 协议、SFTP、终端仿真和 GUI 都由 Rust 组件完成。

主要技术栈：`russh` / `russh-sftp` 负责 SSH 与 SFTP，`tokio` 负责异步任务，`vt100` 负责终端仿真，Linux 本地伪终端由 `libc` fork/exec 提供，Windows 使用 ConPTY，`egui` / `eframe` 绘制原生界面，`clap` 解析命令行，`serde` / `toml` 保存配置。

| 模块 | 作用 |
| --- | --- |
| `src/ssh/client.rs` | SSH 连接 actor、认证、shell、exec、SFTP 和隧道 |
| `src/ssh/workspace.rs` | 客户端目录共享、反向 SFTP 挂载、文件 API 和本机任务执行 |
| `src/ssh/sftp.rs` | 远程目录、属性、权限和文件操作 |
| `src/ssh/transfer.rs` | 上传下载队列、逐文件进度、速率和取消 |
| `src/ssh/hostkeys.rs` | OpenSSH 主机密钥读写与匹配 |
| `src/ssh/local.rs` | 本地 PTY，Windows 使用 ConPTY |
| `src/ssh/monitor.rs` | 服务器实时指标 |
| `src/terminal.rs` | 终端仿真、按键、鼠标、剪贴板和颜色查询 |
| `src/ui/` | 会话侧栏、终端、SFTP 浏览器、设置和对话框 |

每条 SSH 连接由一个 Tokio actor 持有底层句柄，界面通过可复制的 `Connection` 发送操作；终端仿真与远程 SSH、本地 PTY 使用同一套逻辑。

## 测试

运行本地单元、GUI 几何和本地终端测试：

```bash
cargo fmt --all --check
cargo test --workspace --locked
```

Windows 下还可运行连接器的隔离测试（使用临时配置，不会关闭已安装的客户端）：

```powershell
powershell -NoProfile -File integrations/jumpserver/Test-Install.ps1
powershell -NoProfile -File integrations/jumpserver/Test-AutoConfigure.ps1
```

反向工作区测试使用本地模拟 SSH 服务器，覆盖目录读写、多个映射、权限与越界路径、远程转发、本机程序运行、日志、取消、超时及断线清理。Shell 集成测试会限制服务器侧的 `PATH`，确认找不到 Python、Python3 或 jq 时仍能运行；Windows 测试需要 Git for Windows，非默认安装位置可设置 `MYTERM_TEST_GIT`。这些测试不执行真实 Linux FUSE 挂载。

[Release 工作流](.github/workflows/release.yml) 会先跑一遍测试，通过后才构建 Windows、Linux x86-64 和 Linux arm64 三个平台的安装包；Linux 包在 manylinux_2_28 容器里构建，以保证 glibc 2.28 的下限。

需要真实 SSH 服务器的测试默认忽略。配置环境变量后运行：

```powershell
$env:MYTERM_TEST_HOST = "your-server.example.com"
$env:MYTERM_TEST_USER = "root"
$env:MYTERM_TEST_PASS = "your-password"
$env:MYTERM_TEST_PORT = "22"
cargo test --test live_server -- --ignored --nocapture --test-threads=1
```

## 安全与限制

- 未启用会话文件加密时，`sessions.toml` 可能明文保存连接密码。可在设置中启用加密；共享机器上建议使用私钥、ssh-agent 或 Pageant，并关闭密码保存。
- 启用加密后，`history.toml` 会用同一 vault 保护的独立随机密钥加密；vault 锁定时新历史只留在内存，不会写成明文。`window.toml` 不保存密码、启动脚本或启动命令。
- 0.11.0 起会话与加密历史使用 vault v2 格式。0.10.16 及更早版本会拒绝打开 v2 文件；升级/降级前请同时备份 `sessions.toml`、`history.toml` 和 `config.toml`，并关闭旧窗口后再启动新版本。只恢复其中一个文件可能造成密码或历史密钥不匹配。
- Unix 单实例转交使用协议版本 1；升级后需要退出旧窗口再启动新版本，旧窗口不会接受新协议的转交请求。正常转交退出码为 0，拒绝为 3。
- 首次连接会校验主机密钥；指纹变化时会阻断连接并要求确认。
- 主机密钥会从应用数据目录和 `~/.ssh/known_hosts` 读取，新接受的密钥写入应用数据目录；支持 OpenSSH `|1|` 哈希主机名条目。
- 文件传输使用 SFTP 子系统，服务器需要启用 SFTP 服务。
- 反向工作区默认关闭，文件写入与本机执行分别授权。执行使用客户端当前用户的权限，工作目录不构成沙箱；仅向可信服务器启用执行权限。连接断开后取消运行中的任务，并清理共享服务。Linux 内置 SFTP 在 `openat2` 可用时使用启动时固定的根目录描述符约束路径；旧内核回退到 canonicalize 后重新按名字操作。HTTP 文件接口也使用同一回退语义。两者都要求共享目录及其父目录由可信本机用户管理，不能抵御并发目录替换。
- “复制服务器端配置命令”会把本次连接的令牌放进粘贴的 shell 历史。共享历史的服务器请在该会话关闭历史记录，或在执行后清理对应条目；令牌每次连接都会更换。
- JumpServer 接入目前仅提供 Windows 配置适配。SSH/SFTP 已通过本地网关协议测试，真实资产权限、传输和审计仍需在实际部署中验证。
- JumpServer Client 2.1.4 的接口通过进程参数传递临时令牌，本机有相应权限的进程可能读取；旧版配置会借用 XShell / WinSCP 图标槽位，卸载可恢复。
- 窗口没有系统标题栏，由程序自己绘制标题、菜单和窗口按钮。拖动标题行移动窗口，四周边缘缩放；不提供系统窗口菜单（右键标题栏）和 Aero Snap 的拖拽吸附。
- 当前不包含 X11、RDP、VNC、FTP、Telnet 或串口功能。
- 文件浏览器可以跟随终端目录：优先使用 shell 的 OSC 7 报告；收到 `cd` / `pushd` / `popd` 后会做一次 `/proc` 探活。无法读取 shell 目录时会显示提示，而不是静默不动。
- 主要在银河麒麟桌面系统 V10 上开发和验证。其他桌面环境的字体、剪贴板和文件对话框可能存在差异。

## 参与贡献

欢迎提交 Issue 和 Pull Request。提交前建议运行：

```bash
cargo fmt --all --check
cargo clippy --all-targets
cargo test --workspace
```

新增功能或修复终端、主机密钥、路径和传输逻辑时，请同时补充回归测试；配置格式、快捷键或界面行为变化时，请同步更新 README。X11 输入与 XIM 的进程边界、失败语义和测试矩阵见 [ADR 0004](docs/adr/0004-x11-input-boundary.md)；本地会话守护进程见 [ADR 0005](docs/adr/0005-local-session-daemon.md)。

## 开源协议

myterm 使用 [Apache License 2.0](LICENSE) 发布。第三方依赖继续遵循各自的许可证。

Copyright 2026 limuzi.
