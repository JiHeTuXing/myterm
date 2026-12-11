//! A very small translation layer.
//!
//! English is the source language: every UI string in the codebase is written
//! as `t!("Save")`, and the English literal doubles as the lookup key. When the
//! active language is Chinese the literal is mapped through [`tr`]; anything
//! missing from the table simply falls back to English, so adding a new string
//! never breaks the interface.
//!
//! Templates that carry values use explicit placeholders - `t!("{0} files", n)`
//! - because a translated template has to reorder them freely.

use std::fmt::Display;
use std::sync::atomic::{AtomicU8, Ordering};

/// Translate a UI string: `t!("Save")` or `t!("{0} of {1}", done, total)`.
#[macro_export]
macro_rules! t {
    ($key:literal) => { $crate::i18n::tr($key) };
    ($key:literal, $($arg:expr),+ $(,)?) => {
        $crate::i18n::trf($key, &[$(&$arg as &dyn ::core::fmt::Display),+])
    };
}

/// A label for a button, a menu entry or a window title.
///
/// The same translation as [`t!`], with the Chinese/Latin gap closed up: a
/// label is set in the proportional face, whose CJK fallback already leaves a
/// sliver of side bearing, and the ordinary space on top of that opens a hole
/// about twice the width of a word space. Only labels get this treatment. A
/// sentence of running text keeps the plain space - there the boundary is
/// being read, not glanced at.
///
/// Yields a `String` rather than a widget text, so it composes with everything
/// a label can be built from: `ui.button(tl!("Open"))`,
/// `RichText::new(tl!("Open")).size(14.0)`, `ui.label(tl!("Open"))`.
#[macro_export]
macro_rules! tl {
    ($key:literal) => {
        $crate::ui::theme::tighten_cjk($crate::i18n::tr($key))
    };
    ($key:literal, $($arg:expr),+ $(,)?) => {
        $crate::ui::theme::tighten_cjk(&$crate::i18n::trf(
            $key,
            &[$(&$arg as &dyn ::core::fmt::Display),+],
        ))
    };
}
/// A user interface language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Lang {
    #[default]
    /// English.
    En = 0,
    /// Simplified Chinese.
    Zh = 1,
}

impl Lang {
    /// The value stored in the settings file.
    pub fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Zh => "zh",
        }
    }

    /// The name shown in the language picker, always in its own language.
    pub fn native_name(self) -> &'static str {
        match self {
            Lang::En => "English",
            Lang::Zh => "简体中文",
        }
    }

    /// Parse a stored setting; unknown values mean "follow the system".
    pub fn parse(name: &str) -> Option<Lang> {
        match name.trim().to_ascii_lowercase().as_str() {
            "en" | "english" => Some(Lang::En),
            "zh" | "zh-cn" | "zh-hans" | "chinese" => Some(Lang::Zh),
            _ => None,
        }
    }
}

static CURRENT: AtomicU8 = AtomicU8::new(Lang::En as u8);

/// Set the language used by every widget.
pub fn set(lang: Lang) {
    CURRENT.store(lang as u8, Ordering::Relaxed);
}

/// The language currently in effect.
pub fn current() -> Lang {
    match CURRENT.load(Ordering::Relaxed) {
        1 => Lang::Zh,
        _ => Lang::En,
    }
}

/// True when Chinese strings should be shown.
pub fn is_zh() -> bool {
    current() == Lang::Zh
}

/// The language of the current user's desktop, used by the "auto" setting.
pub fn detect() -> Lang {
    from_env().unwrap_or_else(|| {
        #[cfg(windows)]
        {
            windows_ui_language().unwrap_or(Lang::En)
        }
        #[cfg(not(windows))]
        {
            Lang::En
        }
    })
}

/// `MYTERM_LANG` lets a test pin the language; otherwise the usual locale
/// variables decide.
fn from_env() -> Option<Lang> {
    for name in ["MYTERM_LANG", "LC_ALL", "LANGUAGE", "LANG"] {
        let Ok(value) = std::env::var(name) else {
            continue;
        };
        let lower = value.to_lowercase();
        if lower.contains("zh") {
            return Some(Lang::Zh);
        }
        if lower.starts_with("en") {
            return Some(Lang::En);
        }
    }
    None
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetUserDefaultUILanguage() -> u16;
}

/// The user's UI locale. The primary language id is the low ten bits and
/// `0x04` is Chinese.
#[cfg(windows)]
fn windows_ui_language() -> Option<Lang> {
    let lang = unsafe { GetUserDefaultUILanguage() };
    if lang == 0 {
        return None;
    }
    Some(match lang & 0x03ff {
        0x04 => Lang::Zh,
        _ => Lang::En,
    })
}

/// Translate one English literal.
pub fn tr(key: &'static str) -> &'static str {
    if !is_zh() {
        return key;
    }
    zh(key)
}

/// Translate a template containing `{0}`, `{1}`, ... and fill in the values.
pub fn trf(key: &'static str, args: &[&dyn Display]) -> String {
    let template = tr(key);
    let mut out = String::with_capacity(template.len() + args.len() * 8);
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        match rest[start + 1..start + end].parse::<usize>() {
            Ok(index) => {
                if let Some(value) = args.get(index) {
                    use std::fmt::Write;
                    let _ = write!(out, "{value}");
                } else {
                    // Keep the placeholder visible instead of silently
                    // deleting it: a translation with the wrong arity is a
                    // bug, and an empty gap is harder to diagnose than `{9}`.
                    log::warn!("translation {key:?} has no argument {index}");
                    out.push_str(&rest[start..=start + end]);
                }
            }
            // Not an index: a `{}`-style or named placeholder we leave alone.
            Err(_) => out.push_str(&rest[start..=start + end]),
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}

/// The Chinese side of the table. Anything absent stays English.
fn zh(key: &'static str) -> &'static str {
    match key {
        "Session file encryption" => "会话文件加密",
        "Tab bar" => "标签栏",
        "Top" => "顶部",
        "Side" => "侧边",
        "Side puts the open tabs in a column beside the session list, which trades width for a line of terminal height." =>
            "侧边会把打开的标签排在会话列表旁边的一列里，用一点宽度换回一行终端高度。",
        "File list columns" => "文件列表列",
        "Collapse the side tab bar to icons until hovered" =>
            "侧边标签栏折叠为图标，悬停时展开",
        "Expanded width" => "展开宽度",
        "Name is always shown. Other columns can be added; columns that do not fit are hidden with a note." =>
            "名称始终显示。其他列可以加入；放不下的列会隐藏并给出提示。",
        "File browser side" => "文件浏览器位置",
        "{0} columns hidden; widen the panel to show them" =>
            "还有 {0} 列被隐藏，拉宽面板可显示",
        "Name width" => "名称列宽",
        "Size width" => "大小列宽",
        "The column can also be widened by dragging its edge in the file list." =>
            "也可以在文件列表里直接拖动列边缘加宽。",
        "+ New session" => "+ 新建会话",
        "Unlock your saved sessions" => "解锁后即可访问已保存的会话",
        "Protect your sessions and connection passwords" => "为会话与连接密码添加保护",
        "Enable session encryption" => "启用会话加密",
        "Without password encryption, saved server passwords are stored in plain text in sessions.toml and may be exposed to anyone who can read the file." => "不启用密码加密可能导致服务器密码泄露：已保存的服务器密码将以明文存储在 sessions.toml 中，任何能够读取此文件的人都可能获取这些密码。",
        "Enabled" => "已启用",
        "Disabled" => "已关闭",
        "Encryption is off. Sessions will be saved without a file password after applying." => "加密已关闭。应用后，会话文件将不再使用密码保护。",
        "Protect sessions.toml with a password? Existing sessions will be encrypted immediately." => "是否使用密码保护 sessions.toml？设置后将立即加密现有会话。",
        "Set password" => "设置密码",
        "Keep unencrypted" => "暂不加密",
        "Enter the password to read sessions.toml." => "请输入密码以读取 sessions.toml。",
        "Remember password in system credential store" => "保存密码到系统凭据库，下次自动解锁",
        "Without unlocking, new sessions are temporary and will not be saved." => "未解锁时，新增会话仅临时使用，不会写入会话文件。解锁后会恢复原有会话列表。",
        "Unlock" => "解锁",
        "Sessions unlocked; password preference could not be saved" => "会话已解锁，但无法保存密码偏好",
        "Incorrect password or damaged session file" => "密码错误或会话文件已损坏",
        "Continue without unlocking" => "暂不解锁",
        "Encrypt sessions.toml" => "加密 sessions.toml",
        "Current password" => "当前密码",
        "New password" => "新密码",
        "Confirm password" => "确认密码",
        "Leave the new password empty to keep the current password." => "新密码留空则保留当前密码。",
        "A forgotten password cannot be recovered. Auto-unlock is protected by your OS account." => "请妥善保管密码，遗忘后无法找回。自动解锁由当前操作系统账户保护。",
        "Password cannot be empty" => "密码不能为空",
        "Passwords do not match" => "两次输入的密码不一致",
        "Session file is encrypted" => "会话文件已加密",
        "Session file is not encrypted" => "会话文件未加密",
        "Manage encryption and password" => "管理加密与密码",
        "Could not save settings or sessions" => "无法保存设置或会话",
        "Session is temporary because sessions.toml is locked or unreadable" => "sessions.toml 尚未解锁或无法读取；此会话仅临时使用，不会保存到文件。",
        "Cannot read sessions.toml; the file will not be overwritten" => "无法读取 sessions.toml；为保护数据，不会覆盖原文件。",
        // --- generic verbs and nouns -------------------------------------
        "OK" => "确定",
        "Cancel" => "取消",
        "Connect" => "连接",
        "Open" => "打开",
        "Delete" => "删除",
        "Edit" => "编辑",
        "Rename" => "重命名",
        "Duplicate" => "创建副本",
        "Browse" => "浏览",
        "Refresh" => "刷新",
        "Reject" => "拒绝",
        "Accept once" => "本次接受",
        "Accept and store" => "接受并保存",
        "Keep" => "保留",
        "Go" => "前往",
        "Name" => "名称",
        "Name:" => "名称：",
        "Size" => "大小",
        "Modified" => "修改时间",
        "Host" => "主机",
        "Port" => "端口",
        "Username" => "用户名",
        "Password" => "密码",
        "Folder" => "文件夹",
        "Protocol" => "协议",
        "Theme" => "主题",
        "Language" => "语言",
        "System default (auto)" => "跟随系统",
        "Fingerprint" => "指纹",
        "Key type" => "密钥类型",
        "Select all" => "全选",
        "Remote" => "远程",
        "Local" => "本地",

        // --- menus and toolbars ------------------------------------------
        "Session" => "书签",
        "Sessions" => "书签",
        "Terminal" => "终端",
        "Transfers" => "传输",
        "Settings" => "设置",
        "Help" => "帮助",
        "Configuration..." => "配置...",
        // The settings window's three pages and the menu entries that open
        // them. These were never in the table, so a Chinese interface showed
        // "Language...", "General", "Look" and "Behaviour" in English beside
        // translated labels on the same page - the mixed-language window the
        // user reported.
        "Language..." => "语言...",
        "Shortcuts..." => "快捷键...",
        "General" => "常规",
        "Configuration" => "配置",
        "Shortcuts" => "快捷键",
        "Look" => "外观",
        "Behaviour" => "行为",
        "Listen" => "监听",
        "to" => "到",
        "Paper is the default. Modern is deep navy, Plain is neutral grey, Retro is amber on warm black." =>
            "默认是「纸张」。「现代」为深海军蓝，「朴素」为中性灰，「复古」是暖黑底琥珀字。",
        "Hide the file browser" => "隐藏文件浏览器",
        "Strip side" => "标签栏位置",
        "Session list side" => "书签栏位置",
        "Left" => "左侧",
        "Right" => "右侧",
        "Click to sort by this column" => "点击按此列排序",
        "Show the file browser" => "显示文件浏览器",
        "Refresh both panes" => "刷新两侧",
        "Uploading {0} file(s) to {1}" => "正在上传 {0} 个文件到 {1}",
        "Fullscreen\tF11" => "全屏\tF11",
        "Focus mode\tCtrl+Shift+F" => "专注模式\tCtrl+Shift+F",
        "New local terminal" => "新建本地终端",
        "New local terminal (Ctrl+Shift+T)" => "新建本地终端 (Ctrl+Shift+T)",
        "New SSH session" => "新建 SSH 书签",
        "New SSH session..." => "新建 SSH 书签...",
        "New SSH session here" => "在此新建 SSH 书签",
        "New SFTP session" => "新建 SFTP 书签",
        "New SFTP browser" => "新建 SFTP 浏览器",
        "New SCP session" => "新建 SCP 书签",
        "New session" => "新建书签",
        "New bookmark" => "新建书签",
        "New bookmark..." => "新建书签…",
        "New bookmark...\tCtrl+Shift+N" => "新建书签…\tCtrl+Shift+N",
        "Shell" => "Shell",
        "Drag onto a folder to file it" => "拖到文件夹上即可归类",
        "Drag to reorder; dropping on another bookmark also moves it into that folder" =>
            "拖动以重新排序；拖到另一个书签上会同时归入其文件夹",
        "Session properties" => "书签属性",
        "Edit session" => "编辑书签",
        "Reconnect" => "重新连接",
        "Reopen" => "重新打开",
        "Reconnect\tCtrl+Shift+R" => "重新连接\tCtrl+Shift+R",
        "Close tab" => "关闭标签页",
        "Rename tab" => "重命名标签页",
        "Copy\tCtrl+Shift+C" => "复制\tCtrl+Shift+C",
        "Paste\tCtrl+Shift+V" => "粘贴\tCtrl+Shift+V",
        "Toggle SFTP browser" => "显示/隐藏 SFTP 浏览器",
        "Toggle SFTP browser\tCtrl+Shift+B" => "显示/隐藏 SFTP 浏览器\tCtrl+Shift+B",
        // --- split views, a tab's connection, and closing sideways ---------
        "Copy SSH connection" => "复制 SSH 连接",
        "Copy SSH command" => "复制 SSH 命令",
        "Duplicate tab" => "复制标签页",
        "Split right\tCtrl+Shift+D" => "向右拆分\tCtrl+Shift+D",
        "Split down\tCtrl+Shift+E" => "向下拆分\tCtrl+Shift+E",
        "Split right" => "向右拆分",
        "Split down" => "向下拆分",
        "Close view\tCtrl+Shift+X" => "关闭视图\tCtrl+Shift+X",
        "Close view" => "关闭视图",
        "Broadcast input\tCtrl+Shift+I" => "同步输入到所有视图\tCtrl+Shift+I",
        "Broadcast input" => "同步输入到所有视图",
        "Find" => "查找",
        "{0} of {1}" => "第 {0} / {1} 个",
        "{0} of {1}+" => "第 {0} / {1}+ 个",
        "No matches" => "无匹配",
        // --- restoring the window ------------------------------------------
        "not connected" => "未连接",
        "Restored from the previous session" => "已从上次会话恢复",
        "Reopen tabs on the next launch" => "下次启动时恢复标签页",
        "Restored tabs wait for you to connect; nothing is dialled on its own." =>
            "恢复的标签页会等你点击连接，不会自动拨号。",
        "Restarted after the window stopped responding" => "窗口无响应后已重启",
        "Running without the desktop input method" => "正在不使用桌面输入法的情况下运行",
        "Reconnecting to the desktop input method" => "正在重连桌面输入法",
        "Using local keyboard input while reconnecting to the desktop input method." =>
            "正在自动重连桌面输入法，期间可以继续使用键盘输入。",
        "Input method disabled for this launch" => "本次启动已临时禁用输入法",
        "The input method did not answer. It is disabled for this launch; restart myterm after fixing it to use Chinese input again." =>
            "输入法没有响应，本次启动已临时禁用它。修复输入法后重启 myterm 即可恢复中文输入。",
        "Reconnect attempts started: {0}" => "已发起重连：{0} 个",
        "No saved password: {0}" => "未保存密码：{0} 个",
        "Tabs not restored: {0}" => "未恢复的标签页：{0} 个",
        "Reconnect attempts not started: {0}" => "未能发起重连：{0} 个",
        "Report: {0}" => "报告：{0}",
        // --- keyboard shortcuts --------------------------------------------
        "Keyboard shortcuts" => "键盘快捷键",
        "Modern" => "现代",
        "Plain" => "朴素",
        "Retro" => "复古",
        "Paper" => "纸张",
        "Window" => "窗口",
        "Reset" => "重置",
        "Find in terminal" => "在终端中查找",
        "Zoom in" => "放大",
        "Zoom out" => "缩小",
        "Reset zoom" => "重置缩放",
        "Toggle sidebar" => "显示或隐藏会话列表",
        "Copy" => "复制",
        "Paste" => "粘贴",
        "Next tab" => "下一个标签页",
        "Previous tab" => "上一个标签页",
        "Local (L)" => "本地 (L)",
        "Remote (R)" => "远程 (R)",
        "Dynamic (D)" => "动态 (D)",
        "Choose the client folder" => "选择本地文件夹",
        "Select a file to upload" => "选择要上传的文件",
        "Export the terminal buffer" => "导出终端缓冲区",
        "Saved {0}" => "已保存 {0}",
        "Could not write {0}: {1}" => "无法写入 {0}：{1}",
        "Right-click pastes (Shift+right-click opens the menu)" =>
            "右键粘贴（Shift+右键打开菜单）",
        // --- send to terminals ---------------------------------------------
        "Send to terminals" => "发送到终端",
        "Send to terminals\tCtrl+Shift+Enter" => "发送到终端\tCtrl+Shift+Enter",
        "Send\tCtrl+Enter" => "发送\tCtrl+Enter",
        "Current tab" => "当前标签页",
        "All connected tabs" => "所有已连接标签页",
        "Delay" => "间隔",
        "{0} commands" => "{0} 条命令",
        "One command per line; Enter sends, Shift+Enter breaks the line" =>
            "每行一条命令；回车发送，Shift+回车换行",
        "Run every line in its own shell" => "把每一行分别发送到各自的 shell",
        "Unbound" => "未绑定",
        "Press a key..." => "请按下按键…",
        "Click, then press the new combination" => "点击后按下新的组合键",
        "Reset all shortcuts" => "重置全部快捷键",
        "A bare Ctrl key belongs to the shell, so only Ctrl+Shift, Alt and function keys can be bound." =>
            "单独的 Ctrl 组合归 shell 使用，因此只能绑定 Ctrl+Shift、Alt 和功能键。",
        "New SSH tab" => "新建 SSH 标签页",
        "New session..." => "新建书签…",
        "Next view" => "下一个视图",
        "Previous view" => "上一个视图",
        "Transfer queue" => "传输队列",
        "Previous match" => "上一个匹配",
        "Next match" => "下一个匹配",
        "Find in terminal\tCtrl+Shift+G" => "在终端中查找\tCtrl+Shift+G",
        "Zoom in\tCtrl+Alt+=" => "放大字号\tCtrl+Alt+=",
        "Zoom out\tCtrl+Alt+-" => "缩小字号\tCtrl+Alt+-",
        "Reset zoom\tCtrl+Alt+0" => "重置字号\tCtrl+Alt+0",
        "Next view\tAlt+Down" => "下一个视图\tAlt+下",
        "Previous view\tAlt+Up" => "上一个视图\tAlt+上",
        "What you type here is sent to every view of this tab" =>
            "在此视图输入的内容会同时发送到本标签页的所有视图",
        "Close other views" => "关闭其他视图",
        "Close views to the right" => "关闭右侧视图",
        "Close other tabs" => "关闭其他标签页",
        "Close tabs to the right" => "关闭右侧标签页",
        "View {0}" => "视图 {0}",
        "This view is the one the keyboard is in" => "键盘输入会进入此视图",
        "Toggle sidebar\tCtrl+Shift+H" => "显示/隐藏侧边栏\tCtrl+Shift+H",
        "Hide the session list" => "隐藏书签列表",
        "Show the session list" => "显示书签列表",
        "View bookmarks\tCtrl+Shift+H" => "查看书签\tCtrl+Shift+H",
        "View bookmarks" => "查看书签",
        "Show or hide the list of saved sessions" => "显示或隐藏已保存书签的列表",
        "Manage bookmarks..." => "管理书签…",
        "Edit, duplicate or delete a saved session" => "编辑、复制或删除已保存的书签",
        "Bookmarks" => "书签",
        "{0} saved" => "已保存 {0} 个",
        "Search bookmarks" => "搜索书签",
        "No saved bookmarks yet" => "暂无已保存的书签",
        "No bookmark matches that" => "没有匹配的书签",
        "Use Session > New SSH session to save one, and it will be listed here." => "用「会话 > 新建 SSH 书签」保存一个，它就会出现在这里。",
        "+ New" => "+ 新建",
        "+ Folder" => "+ 文件夹",
        "{0} - press Enter to {1}" => "{0} —— 按回车{1}",
        "reopen" => "重新打开",
        "connect" => "连接",
        "reconnect" => "重新连接",
        "live" => "在线",
        "Screen lock" => "锁屏",
        "Lock after" => "锁屏超时",
        "Off" => "禁用",
        "{0} min" => "{0} 分钟",
        "Locking hides the screen only: sessions, transfers and connections keep running." => "锁屏只遮挡屏幕：会话、传输和连接都会继续运行。",
        "Lock password" => "锁屏密码",
        "set" => "已设置",
        "not set" => "未设置",
        "Set..." => "设置…",
        "Change..." => "修改…",
        "Locked" => "已锁定",
        "Sessions keep running while the screen is locked" => "锁屏期间会话仍在运行",
        "Wrong password" => "密码错误",
        "The password is set in Settings" => "密码在设置中修改",
        "Screen lock password" => "锁屏密码",
        "Asked for when the window has been idle. It locks the screen, not the sessions." => "窗口空闲后需要输入。它只锁屏幕，不锁会话。",
        "new password" => "新密码",
        "repeat it" => "再次输入",
        "The two do not match" => "两次输入不一致",
        "Save" => "保存",
        "Remove lock" => "移除锁屏",
        "Quit" => "退出",
        "Closes myterm; the sessions end" => "关闭程序，会话结束",
        "Follow the terminal's directory" => "跟随终端的目录",
        "Follow is on, but this shell has not reported its directory yet." =>
            "跟随已开启，但这个 shell 还没有上报它所在的目录。",
        "Follow is on, but this shell's current directory could not be read." =>
            "跟随已开启，但读不到这个 shell 当前的目录。",
        "How to enable it" => "如何启用",
        "Following the terminal's directory - click to stop" => "正在跟随终端目录，点击停止",
        "Go to this path" => "前往这个路径",
        "Show transfer queue" => "显示传输队列",
        "Clear finished" => "清除已完成",
        "About myterm" => "关于 myterm",
        "Command history..." => "命令历史…",
        "Command history" => "命令历史",
        "Everything typed here, with a search box" => "这里记录过的所有命令，可搜索",
        "Filter" => "筛选",
        "Nothing recorded yet" => "还没有记录",
        "No command matches that" => "没有匹配的命令",
        "Click to put this on the command line" => "点击放到命令行",
        "Clear all" => "清除全部",
        "Removes every recorded command, here and in the file" => "删除全部记录，包括文件中的内容",
        "Stored in {0}, plain text. A line starting with a space is not recorded." => "以明文保存在 {0}。以空格开头的行不会被记录。",
        "Suggest commands from history as you type" => "输入时提示历史命令",
        "Commands are recorded either way; this only turns the list off." => "无论是否开启都会记录，这里只控制是否弹出提示。",
        "License" => "许可",
        "Copyright" => "版权",
        "Build" => "构建",
        "Commit" => "提交",
        "Working..." => "处理中…",
        "The encryption task ended unexpectedly" => "加密任务意外结束",
        "Could not start the encryption task" => "无法启动加密任务",
        "Host key could not be saved" => "主机密钥未能保存",
        "This window is read-only" => "此窗口为只读",
        "The host key for {0} was accepted for this connection only. The known-hosts file could not be written, so the next connection will ask again." => "{0} 的主机密钥仅在本次连接中被接受。known-hosts 文件无法写入，下次连接时会再次询问。",
        "This folder has more entries than the browser can show; only part of it is listed." => "此目录的条目数超过浏览器上限，仅显示了一部分。",
        "The session file changed while it was being opened. Try again." => "会话文件在解锁期间发生变化，请重试。",
        "The session file changed. Restart myterm to reload it before changing encryption." => "会话文件已发生变化。请重启 myterm 重新加载后再修改加密。",
        "Export log..." => "导出日志…",
        "Saves this view's whole buffer, scrollback included" => "保存这个视图的完整缓冲，含回滚历史",
        "Show timestamps" => "显示时间戳",
        "Hide timestamps" => "隐藏时间戳",
        "Times are recorded either way; exports always include them" => "时间始终会被记录，导出时一定包含",
        "Command times" => "命令时间",
        "Exported {0} to {1}" => "已导出 {0} 到 {1}",
        "Could not write {0}" => "无法写入 {0}",
        "Open the repository" => "打开代码仓库",
        "Copy version" => "复制版本号",
        "JumpServer integration" => "JumpServer 集成",
        "JumpServer connection configured. Restart JumpServer Client to use myterm. Configuration: {0}" => "已配置 JumpServer 连接。重新启动 JumpServer 客户端即可使用 myterm。配置文件：{0}",
        "Could not configure JumpServer: {0}" => "无法配置 JumpServer：{0}",
        "Open settings folder" => "打开设置目录",
        "Session log" => "会话日志",

        // --- sidebar ------------------------------------------------------
        "Search sessions" => "搜索书签",
        "+ folder" => "+ 新建文件夹",
        "New folder" => "新建文件夹",
        "New folder in {0}" => "在 {0} 中新建文件夹",
        "Rename {0}" => "重命名 {0}",
        "Open the transfer queue" => "打开传输队列",
        "{0} {1} transfers  {2}/{3}" => "{0} {1} 个传输  {2}/{3}",
        "{0} {1}/{2}" => "{0} {1}/{2}",
        "Restart this tab?" => "重启此标签页？",
        "The other views in this tab are still running. Restarting reconnects them too, and clears their screens." => "此标签页中的其他视图仍在运行。重启会一并重连它们，并清空它们的屏幕。",
        "Restart" => "重启",
        "Delete this folder?" => "删除此文件夹？",
        "{0} bookmarks are in {1}." => "{1} 中有 {0} 个书签。",
        "They are deleted with it, and there is no undo." => "它们会一并被删除，且无法撤销。",
        "Delete folder" => "删除文件夹",
        "New subfolder" => "新建子文件夹",
        "Default session" => "默认书签",
        "Create a session with the + buttons at the bottom of the sessions panel." =>
            "点击书签面板底部的 + 按钮创建书签。",
        "No session - double-click a session on the left, or press Ctrl+Shift+T" =>
            "暂无书签——双击左侧书签，或按 Ctrl+Shift+T",

        // --- session editor ----------------------------------------------
        "Session name" => "书签名称",
        "Remote host" => "远程主机",
        "Remote path" => "远程路径",
        "Local path" => "本地路径",
        "SCP direction" => "SCP 方向",
        "Save password" => "保存密码",
        "Uncheck to be asked for the password on every connect" =>
            "取消勾选将在每次连接时询问密码",
        "Passwords are stored in clear text in sessions.toml." =>
            "密码以明文保存在 sessions.toml 里。",
        "Show / hide the password" => "显示/隐藏密码",
        "Private key (.pem / id_*)" => "私钥文件 (.pem / id_*)",
        "Select a private key" => "选择私钥文件",
        "Authentication" => "认证",
        "Terminal type (TERM)" => "终端类型 (TERM)",
        "Window size" => "窗口大小",
        "Keepalive probes (every 60 s, 0 = forever)" => "保活探测次数（每 60 秒，0 = 永久）",
        "One probe every 60 seconds while idle. 0 = keep probing forever; N = drop after N unanswered probes." =>
            "会话空闲时每 60 秒探测一次。0 表示永久探测；N 表示连续 N 次无响应后断开。",
        "Run command instead of shell" => "运行命令而非 shell",
        "Execute script on start" => "启动时执行脚本",
        "SFTP browser" => "SFTP 浏览器",
        "optional - groups sessions in the sidebar" => "可选——用于在侧边栏中分组会话",
        "leave empty to be asked on connect" => "留空则在连接时询问",
        "+ Add a tunnel" => "+ 添加隧道",
        "Local (L): listen here, forward to the remote target.\nRemote (R): listen on the server, forward back here.\nDynamic (D): SOCKS5 proxy on the local port." =>
            "本地 (L)：在本机监听并转发到远程目标。\n远程 (R)：在服务器上监听并转发回本机。\n动态 (D)：在本机端口提供 SOCKS5 代理。",

        // --- host key -----------------------------------------------------
        "The server's identity has not been verified yet." => "服务器身份尚未验证。",
        "The host key changed since the last connection." => "主机密钥与上次连接时不同。",
        "This can mean a man-in-the-middle attack. Only accept the new key if you\nexpect the server to have been reinstalled." =>
            "这可能意味着存在中间人攻击。仅当您确认服务器已重装时才接受新密钥。",

        // --- prompts ------------------------------------------------------
        "Password for {0}" => "{0} 的密码",
        "Passphrase for {0}" => "{0} 的私钥口令",
        "Two-factor authentication - {0}" => "双因素认证 - {0}",
        "The private key {0} is encrypted." => "私钥 {0} 已加密。",
        "Wrong passphrase." => "口令错误。",
        "Access denied, try again." => "验证失败，请重试。",
        "Close this session?" => "关闭此标签页？",
        "The connection is still open. Close the tab anyway?" =>
            "连接仍处于打开状态，确定要关闭标签页吗？",

        // --- browser ------------------------------------------------------
        "Filter by name" => "按名称筛选",
        "Listing..." => "正在读取…",
        "Back to the previous folder" => "返回上一个文件夹",
        "Forward to the next folder" => "前往下一个文件夹",
        "Parent folder" => "上级文件夹",
        "Clear the path" => "清空路径",
        "New remote folder" => "新建远程文件夹",
        "Open the local folder in Explorer" => "在资源管理器中打开本地文件夹",
        "Download" => "下载",
        "Upload" => "上传",
        "Download the selected remote item" => "下载所选远程项目",
        "Upload the selected local item" => "上传所选本地项目",
        "Rename the selected item" => "重命名所选项目",
        "Delete the selected item" => "删除所选项目",
        "not a folder: {0}" => "不是文件夹：{0}",
        "Upload file" => "上传文件",
        "Select files to upload" => "选择要上传的文件",
        "Choose where to save {0}" => "选择保存 {0} 的位置",
        "upload failed: {0}" => "上传失败：{0}",
        "download failed: {0}" => "下载失败：{0}",
        "create folder failed: {0}" => "新建文件夹失败：{0}",
        "rename failed: {0}" => "重命名失败：{0}",
        "Use a plain file name without a path" => "请使用不带路径的纯文件名",
        "A file or folder with that name already exists" => "同名文件或文件夹已存在",
        "The terminal buffer is unavailable" => "终端缓冲区不可用",
        "Could not read the terminal buffer: {0}" => "无法读取终端缓冲区：{0}",
        "Terminal output changed during export; try again" => "导出期间终端输出发生变化，请重试",
        "+{0} more" => "还有 {0} 项",
        "Follow terminal" => "跟随终端",
        "Make the file browser follow the terminal's working directory" => {
            "让文件浏览器自动进入终端当前所在目录"
        }
        "Dismiss" => "关闭",

        // --- properties --------------------------------------------------
        "Properties" => "属性",
        "{0} - Properties" => "{0} 属性",
        "Type" => "类型",
        "Location" => "位置",
        "File" => "文件",
        "Symbolic link" => "符号链接",
        "Special file" => "特殊文件",
        "Created" => "创建时间",
        "Accessed" => "访问时间",
        "Owner" => "所有者",
        "Group" => "组",
        "Others" => "其他人",
        "Permissions" => "权限",
        "Octal" => "八进制",
        "Read only" => "只读",
        "Apply" => "应用",
        "Loading" => "读取中",
        "Permissions updated" => "权限已更新",
        "Remote servers receive only rwx bits; setuid, setgid and sticky are dropped." =>
            "远程服务器只接收 rwx 位；setuid、setgid 和 sticky 位会被丢弃。",
        "Use one to four octal digits." => "请输入 1-4 位八进制数字。",
        "This file system has no permission bits." => "此文件系统没有权限位。",
        "On the server it is {0} ({1})" => "服务器上的权限为 {0}（{1}）",
        "Permissions are set with a single SFTP request." => "权限通过一次 SFTP 请求完成设置。",
        "The server reports a birth time only when it can." => "只有服务器允许时才能读到创建时间。",
        "Cancel this transfer" => "取消该传输",

        // --- transfers ----------------------------------------------------
        "No transfers." => "没有传输任务。",
        "Nothing queued. Fill in the remote and local paths in the session properties." =>
            "队列为空。请在会话属性中填写远程路径和本地路径。",
        "queued" => "排队中",
        "transferring" => "传输中",
        "done" => "已完成",
        "cancelled" => "已取消",
        "failed: {0}" => "失败：{0}",
        "{0} transfer(s)" => "{0} 个传输任务",

        // --- status bar / monitor ----------------------------------------
        "connecting..." => "正在连接...",
        "connected" => "已连接",
        "closed" => "已断开",
        "exit code {0}" => "退出码 {0}",
        "The connection was closed" => "连接已断开",
        "The session ended - exit code {0}" => "会话已结束，退出码 {0}",
        "The shell has exited" => "Shell 已退出",
        "reading server stats…" => "正在读取服务器状态…",
        "Logged-in accounts" => "已登录账户",
        "Uptime" => "运行时间",
        "Sent since the previous sample" => "自上次采样以来发送",
        "Received since the previous sample" => "自上次采样以来接收",
        "CPU {0}%" => "CPU {0}%",
        "{0}% of RAM in use" => "内存使用率 {0}%",
        "{0} tunnel(s)" => "{0} 个隧道",
        "SFTP browser - {0}" => "SFTP 浏览器 - {0}",
        "Swap in use" => "已用交换空间",

        // --- settings -----------------------------------------------------
        "This scheme is for the other kind of theme; it takes effect once a matching theme is chosen" => "此配色属于另一种明暗主题；选择匹配的主题后才会生效",
        "The chosen scheme does not match this theme; the theme's own is used." => "所选配色与当前主题明暗不符，已改用主题自带的配色。",
        "Colour scheme" => "配色方案",
        "Palette: {0}" => "配色：{0}",
        "Terminal font size" => "终端字号",
        "LOCAL" => "\u{672c}\u{5730}",
        "Double-click to connect" => "\u{53cc}\u{51fb}\u{8fde}\u{63a5}",
        "Font size" => "\u{5b57}\u{53f7}",
        "Line spacing" => "\u{884c}\u{8ddd}",
        "Extra air between terminal rows. Larger values suit Chinese." =>
            "\u{7ec8}\u{7aef}\u{6bcf}\u{884c}\u{6587}\u{5b57}\u{4e0a}\u{4e0b}\u{7684}\u{989d}\u{5916}\u{7559}\u{767d}\u{ff0c}\u{4e2d}\u{6587}\u{8f83}\u{591a}\u{65f6}\u{53ef}\u{9002}\u{5f53}\u{52a0}\u{5927}",
        "Scrollback lines" => "回滚行数",

        // --- about / welcome ---------------------------------------------
        "SSH / SFTP client" => "SSH / SFTP 客户端",
        "No session" => "无会话",
        "Nothing queued" => "队列为空",
        "A forgotten password cannot be recovered." => "密码遗忘后无法找回。",
        "Open a new SSH session" => "新建 SSH 书签",
        "Open a new SFTP session" => "新建 SFTP 书签",
        "Optional" => "可选",
        "Reverse workspace unavailable: sshfs is not installed on the server" =>
            "反向工作区不可用：服务器上未安装 sshfs",
        "Reverse workspace inactive: {0}" => "反向工作区未启用：{0}",
        "{0} not mounted: sshfs is not installed on the server" =>
            "{0} 未挂载：服务器上未安装 sshfs",
        "{0} not mounted: {1}" => "{0} 未挂载：{1}",
        "Host, credentials and terminal options" => "主机、认证与终端选项",
        "Open a saved session from the list" => "从列表里打开已保存的书签",
        "Appearance, terminal and defaults" => "外观、终端与默认值",
        "No saved sessions" => "暂无已保存的书签",
        "{0} saved session(s)" => "{0} 个已保存书签",
        "Following terminal" => "正在跟随终端",
        "followed directory is read every 2 s" => "每 2 秒读取一次目录",
        "Shell integration" => "Shell 集成",
        "Optional. Makes the file browser update instantly by reporting the directory from the shell prompt." =>
            "可选。在 shell 提示符处上报目录，文件浏览器即可即时更新。",
        "Settings: {0}" => "设置目录：{0}",
        "myterm {0}" => "myterm {0}",
        "{0} (copy)" => "{0} 副本",

        "New local terminal\tCtrl+Shift+T" => "新建本地终端\tCtrl+Shift+T",
        "New SSH session...\tCtrl+Shift+N" => "新建 SSH 书签...\tCtrl+Shift+N",
        "Close tab\tCtrl+Shift+W" => "关闭标签页\tCtrl+Shift+W",
        "Scroll to bottom" => "滚动到底部",
        "Tunnel" => "隧道",
        "Advanced SSH settings" => "高级 SSH 设置",
        "Reverse workspace" => "反向工作区",
        "Mounted {0}:{1}" => "已挂载 {0}:{1}",
        "Run on client" => "在本机运行",
        "Command" => "命令",
        "Working directory (relative to shared folder)" => "工作目录（相对于共享目录）",
        "Timeout (seconds)" => "超时（秒）",
        "Run" => "运行",
        "Close" => "关闭",
        "Output" => "输出",
        "Errors" => "错误",
        "starting..." => "正在启动…",
        "Copy server setup command" => "复制服务器端配置命令",
        "Share a local directory with the server" => "向服务器共享本机目录",
        "Local workspace directory" => "本机工作区目录",
        "Allow file modifications" => "允许修改文件",
        "Allow programs to run on this computer" => "允许在本机运行程序",
        "Programs run with your account permissions and may access files outside this directory." => "程序使用当前账户权限运行，可能访问此目录以外的文件。",
        "Server port (0 = automatic)" => "服务器端口（0 = 自动分配）",
        "After connecting, copy the server setup command above the terminal to access files, run programs and inspect logs." => "连接后，复制终端上方的服务器端配置命令，即可访问文件、运行程序并查看日志。",
        "Directory mappings (client → server)" => "目录映射（客户端 → 服务器）",
        "+ Add directory mapping" => "+ 添加目录映射",
        "Remove" => "移除",
        "{0} mounts" => "{0} 个挂载",
        "Mount directories on the server" => "在服务器上挂载目录",
        "Requires sshfs and FUSE on the Linux server, and SSH remote forwarding." => "需要 Linux 服务器安装 sshfs/FUSE，并允许 SSH 远程转发。",
        "Host key" => "主机密钥",
        "Keep it in the session list" => "保存到书签列表",
        "Open the tunnels when the session starts" => "连接时打开这些隧道",
        "Use ssh-agent / Pageant" => "使用 ssh-agent / Pageant",
        "Open the file browser with this session" => "连接时打开文件浏览器",
        "Blinking cursor" => "光标闪烁",
        "Copy on select" => "选中即复制",
        "Open the SFTP browser with new sessions" => "新会话自动打开 SFTP 浏览器",
        "Start the file browser in follow-the-terminal mode" => "新会话的文件浏览器自动跟随终端目录",
        "Frost Ice" => "磨砂冰蓝",
        "Frost Slate" => "磨砂石墨",
        "Nord" => "Nord 极地",
        "Dracula" => "Dracula 暗夜",
        "Sepia" => "暖纸",
        "OLED" => "OLED 纯黑",
        "Move this panel to the other side" => "把面板移到另一侧",
        "config.toml was damaged; the last good settings were loaded from config.toml.bak." => {
            "config.toml 已损坏；已从 config.toml.bak 加载上次有效设置。"
        }
        "config.toml could not be read and no good backup exists; settings are temporary and the file will not be overwritten." => {
            "config.toml 无法读取且没有可用备份；本次设置是临时的，原文件不会被覆盖。"
        }
        "Close the bookmark editor before deleting this session" => "请先关闭书签编辑器，再删除这个会话",
        "This bookmark was deleted" => "这个书签已被删除",
        "The session was removed from the list while its editor was open. Save the edit as a new bookmark, or discard it." => {
            "书签在编辑器打开期间被删除。要把修改保存为新书签，还是放弃？"
        }
        "Save as new bookmark" => "另存为新书签",
        "Discard" => "放弃",
        "Recovered bookmark" => "恢复的书签",
        "Transfers that were in progress were not restored." => "进行中的传输未恢复。",
        "Approximately {0} MB per view at the default width" => "默认宽度下每个视图约 {0} MB",
        "{0} was unbound because {1} now uses it" => "{0} 已解绑，因为 {1} 现在使用该组合键",
        "Command history is stored separately and is encrypted only while session encryption is enabled." => {
            "命令历史单独存储，仅在启用会话加密时加密。"
        }
        "Encrypted with the session vault. A line starting with a space is not recorded." => {
            "已使用会话 vault 加密。以空格开头的命令不会记录。"
        }
        "Fullscreen" => "全屏",
        "Focus mode" => "专注模式",
        "Follow terminal (probe)" => "跟随终端（探测模式）",
        "Show live server stats in the status bar" => "在状态栏显示服务器实时状态",
        "Ask before closing a live tab" => "关闭活动标签页前询问",
        "Save passwords in sessions.toml" => "将密码保存到 sessions.toml",
        "Rename folder" => "重命名文件夹",
        "Show the sidebar" => "显示侧边栏",
        "Show the toolbar" => "显示工具栏",
        "Show the status bar" => "显示状态栏",
        "Use the desktop input method (takes effect after a restart)" => "使用桌面输入法（重启后生效）",
        "Turn this off if myterm freezes while a Chinese input method is running. Keyboard input keeps working; the input method does not." =>
            "如果 myterm 在中文输入法运行时卡死，请关闭此项。关闭后键盘输入仍然正常，只是不能使用输入法。",
        "Transfer queue\tCtrl+Shift+U" => "传输队列\tCtrl+Shift+U",
        "\u{1f4e4} Transfers" => "\u{1f4e4} \u{4f20}\u{8f93}",
        "\u{2699} Settings" => "\u{2699} \u{8bbe}\u{7f6e}",
        "\u{25b6} Local" => "\u{25b6} \u{672c}\u{5730}",
        "\u{25b6} New local terminal" => "\u{25b6} \u{65b0}\u{5efa}\u{672c}\u{5730}\u{7ec8}\u{7aef}",
        "\u{1f5a5} New SSH session" => "\u{1f5a5} \u{65b0}\u{5efa} SSH \u{4f1a}\u{8bdd}",
        "{0} saved session(s) - double-click one in the sidebar to connect." =>
            "{0} \u{4e2a}\u{5df2}\u{4fdd}\u{5b58}\u{4f1a}\u{8bdd}\u{2014}\u{2014}\u{53cc}\u{51fb}\u{5de6}\u{4fa7}\u{4f1a}\u{8bdd}\u{5373}\u{53ef}\u{8fde}\u{63a5}\u{3002}",
        "{0} free of {1} ({2}% used)" =>
            "{1} \u{4e2d}\u{5269}\u{4f59} {0}\u{ff08}\u{5df2}\u{7528} {2}%\u{ff09}",

        // --- the redesigned shell ---------------------------------------
        "Password, key or agent - the SFTP pane follows." => "\u{5bc6}\u{7801}\u{3001}\u{5bc6}\u{94a5}\u{6216}\u{4ee3}\u{7406}\u{ff0c}\u{53ef}\u{8fde}\u{5e26} SFTP \u{9762}\u{677f}\u{3002}",
        "Theme, colours, fonts and session defaults." => "\u{4e3b}\u{9898}\u{3001}\u{914d}\u{8272}\u{3001}\u{5b57}\u{4f53}\u{4e0e}\u{4f1a}\u{8bdd}\u{9ed8}\u{8ba4}\u{503c}\u{3002}",
        "Ctrl+Shift+T new terminal - Ctrl+Shift+N new session - Ctrl+Shift+B file browser" =>
            "Ctrl+Shift+T \u{65b0}\u{5efa}\u{7ec8}\u{7aef} \u{b7} Ctrl+Shift+N \u{65b0}\u{5efa}\u{4f1a}\u{8bdd} \u{b7} Ctrl+Shift+B \u{6587}\u{4ef6}\u{6d4f}\u{89c8}\u{5668}",
        "Write the session to the log" => "\u{5c06}\u{4f1a}\u{8bdd}\u{5199}\u{5165}\u{65e5}\u{5fd7}",
        "Terminal colour scheme" => "\u{7ec8}\u{7aef}\u{914d}\u{8272}\u{65b9}\u{6848}",
        "New {0} session" => "\u{65b0}\u{5efa} {0} \u{4f1a}\u{8bdd}",

        // --- a delete the user has to confirm, and who wrote this ---------
        "Delete this item?" =>
            "\u{786e}\u{5b9a}\u{5220}\u{9664}\u{8be5}\u{6761}\u{76ee}\u{ff1f}",
        "The file will be deleted. This cannot be undone." =>
            "\u{8be5}\u{6587}\u{4ef6}\u{5c06}\u{88ab}\u{5220}\u{9664}\u{ff0c}\u{6b64}\u{64cd}\u{4f5c}\u{65e0}\u{6cd5}\u{64a4}\u{9500}\u{3002}",
        "The folder and everything inside it will be deleted. This cannot be undone." =>
            "\u{8be5}\u{6587}\u{4ef6}\u{5939}\u{53ca}\u{5176}\u{4e2d}\u{7684}\u{5168}\u{90e8}\u{5185}\u{5bb9}\u{90fd}\u{4f1a}\u{88ab}\u{5220}\u{9664}\u{ff0c}\u{6b64}\u{64cd}\u{4f5c}\u{65e0}\u{6cd5}\u{64a4}\u{9500}\u{3002}",
        // A multi-row delete: the window counts them instead of naming each.
        "Delete {0} items?" =>
            "\u{5220}\u{9664}\u{8fd9}\u{4e9b}\u{9879}\u{76ee}\u{ff1f}\u{5171} {0} \u{4e2a}",
        "Everything selected will be deleted. This cannot be undone." =>
            "\u{6240}\u{9009}\u{5185}\u{5bb9}\u{90fd}\u{4f1a}\u{88ab}\u{5220}\u{9664}\u{ff0c}\u{6b64}\u{64cd}\u{4f5c}\u{65e0}\u{6cd5}\u{64a4}\u{9500}\u{3002}",
        // Context menu entries that name how many rows they will act on.
        "Download {0} items" => "\u{4e0b}\u{8f7d} {0} \u{4e2a}\u{9879}\u{76ee}",
        "Upload {0} items" => "\u{4e0a}\u{4f20} {0} \u{4e2a}\u{9879}\u{76ee}",
        "Delete {0} items" => "\u{5220}\u{9664} {0} \u{4e2a}\u{9879}\u{76ee}",
        "Author: {0}" => "\u{4f5c}\u{8005}\u{ff1a}{0}",
        "License: Apache License 2.0" =>
            "\u{5f00}\u{6e90}\u{534f}\u{8bae}\u{ff1a}Apache License 2.0",
        "Free to use, change and redistribute: see the LICENSE file for the full terms." =>
            "\u{53ef}\u{81ea}\u{7531}\u{4f7f}\u{7528}\u{3001}\u{4fee}\u{6539}\u{4e0e}\u{518d}\u{5206}\u{53d1}\u{ff0c}\u{5b8c}\u{6574}\u{6761}\u{6b3e}\u{89c1} LICENSE \u{6587}\u{4ef6}\u{3002}",
        "GitHub repository" => "GitHub \u{4ed3}\u{5e93}",
        _ => key,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tests flip a process-wide switch, so they run as one unit.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn templates_substitute_by_index() {
        let _guard = LOCK.lock().unwrap();
        set(Lang::En);
        assert_eq!(trf("{0} transfer(s)", &[&3]), "3 transfer(s)");
        assert_eq!(
            trf("{0} free of {1} ({2}% used)", &[&"1 G", &"2 G", &"50"]),
            "1 G free of 2 G (50% used)"
        );
        // A stray brace is copied through instead of panicking.
        assert_eq!(trf("literal { } brace", &[]), "literal { } brace");
        assert_eq!(trf("missing {9} arg", &[&"x"]), "missing {9} arg");
    }

    #[test]
    fn chinese_only_applies_when_selected() {
        let _guard = LOCK.lock().unwrap();
        set(Lang::En);
        assert_eq!(tr("Cancel"), "Cancel");
        set(Lang::Zh);
        assert_eq!(tr("Cancel"), "\u{53d6}\u{6d88}");
        assert_eq!(
            trf("{0} transfer(s)", &[&2]),
            "2 \u{4e2a}\u{4f20}\u{8f93}\u{4efb}\u{52a1}"
        );
        // Unknown strings fall back to English rather than disappearing.
        assert_eq!(tr("Not in the table"), "Not in the table");
        set(Lang::En);
    }

    #[test]
    fn every_translation_is_reachable() {
        let _guard = LOCK.lock().unwrap();
        set(Lang::Zh);
        // A key that maps to itself is a forgotten translation, unless the
        // string is a product name, a protocol or pure punctuation.
        let neutral = [
            "OK", "Go", "SCP", "SFTP", "SSH", "TERM", "myterm", "Local", "+",
        ];
        for key in [
            "Cancel",
            "Close",
            "Connect",
            "Password",
            "Username",
            "Port",
            "Host",
            "Sessions",
            "Terminal",
            "Transfers",
            "Settings",
            "Help",
            "Download",
            "Upload",
            "Rename",
            "Delete",
            "Browse",
            "Refresh",
            "Properties",
            "Upload file",
            "Permissions",
            "Created",
            "Fingerprint",
            "Uptime",
            // Strings whose wording changed, so a key drifting away from its
            // entry would silently show English in a Chinese interface.
            "Passwords are stored in clear text in sessions.toml.",
            // What a session that has ended says about itself.
            "Reopen",
            "The connection was closed",
            // Follow-the-terminal mode on the SFTP browser.
            "Follow terminal",
            // Themes and panel layout.
            "Frost Ice",
            "Frost Slate",
            "Nord",
            "Dracula",
            "Sepia",
            "OLED",
            "Move this panel to the other side",
            "config.toml was damaged; the last good settings were loaded from config.toml.bak.",
            "config.toml could not be read and no good backup exists; settings are temporary and the file will not be overwritten.",
            "Close the bookmark editor before deleting this session",
            "This bookmark was deleted",
            "The session was removed from the list while its editor was open. Save the edit as a new bookmark, or discard it.",
            "Save as new bookmark",
            "Discard",
            "Recovered bookmark",
            "Transfers that were in progress were not restored.",
            "Approximately {0} MB per view at the default width",
            "{0} was unbound because {1} now uses it",
            "Command history is stored separately and is encrypted only while session encryption is enabled.",
            "Encrypted with the session vault. A line starting with a space is not recorded.",
            "File browser side",
            "Collapse the side tab bar to icons until hovered",
            "Expanded width",
            "Name is always shown. Other columns can be added; columns that do not fit are hidden with a note.",
            "{0} columns hidden; widen the panel to show them",
            "Fullscreen",
            "Focus mode",
            // Split views and the tab's own menu.
            "Copy SSH connection",
            "Duplicate tab",
            "Split right\tCtrl+Shift+D",
            "Split down\tCtrl+Shift+E",
            "Split right",
            "Split down",
            "Close view\tCtrl+Shift+X",
            "Close view",
            "Close other views",
            "Close views to the right",
            "Close other tabs",
            "Close tabs to the right",
            "View {0}",
            "New SSH session",
            "Make the file browser follow the terminal's working directory",
            "Dismiss",
            "Restarted after the window stopped responding",
            "Running without the desktop input method",
            "Reconnecting to the desktop input method",
            "Using local keyboard input while reconnecting to the desktop input method.",
            "Input method disabled for this launch",
            "The input method did not answer. It is disabled for this launch; restart myterm after fixing it to use Chinese input again.",
            "The terminal buffer is unavailable",
            "Could not read the terminal buffer: {0}",
            "Terminal output changed during export; try again",
            "rename failed: {0}",
            "Use a plain file name without a path",
            "A file or folder with that name already exists",
            "Reconnect attempts started: {0}",
            "No saved password: {0}",
            "Tabs not restored: {0}",
            "Reconnect attempts not started: {0}",
            "Report: {0}",
            "Start the file browser in follow-the-terminal mode",
            "The session ended - exit code {0}",
            "The shell has exited",
        ] {
            if neutral.contains(&key) {
                continue;
            }
            assert_ne!(tr(key), key, "{key:?} has no Chinese translation");
        }
        set(Lang::En);
    }

    #[test]
    fn every_shortcut_label_has_a_chinese_translation() {
        let _guard = LOCK.lock().unwrap();
        set(Lang::Zh);
        for command in crate::shortcuts::Command::ALL {
            let label = command.label();
            assert_ne!(
                tr(label),
                label,
                "shortcut label {label:?} has no Chinese translation"
            );
        }
        set(Lang::En);
    }

    #[test]
    fn language_codes_round_trip() {
        assert_eq!(Lang::parse("zh-CN"), Some(Lang::Zh));
        assert_eq!(Lang::parse(" EN "), Some(Lang::En));
        assert_eq!(Lang::parse("auto"), None);
        assert_eq!(Lang::Zh.code(), "zh");
        assert_eq!(Lang::parse(Lang::Zh.code()), Some(Lang::Zh));
    }
}
