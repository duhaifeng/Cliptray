//! 与桌面环境相关的能力。
//! Linux 提供 X11 热键、前台应用、屏幕尺寸和模拟粘贴，Wayland 下降级。
//! macOS 提供 Carbon 全局热键、前台应用、应用图标和 CGEvent 模拟粘贴。
//! 其他平台只提供桩，让核心逻辑能编译和测试。

use std::sync::mpsc::{Receiver, Sender};

use anyhow::Result;

use crate::hotkey::HotkeySpec;
use crate::monitor::ActiveApp;
#[cfg(not(target_os = "macos"))]
use crate::monitor::NoActiveApp;

#[cfg(target_os = "linux")]
mod gnome;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod status_linux;
#[cfg(target_os = "macos")]
mod status_macos;
#[cfg(target_os = "linux")]
mod x11;

/// 会话类型，用于给出准确的降级提示。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Session {
    X11,
    Wayland,
    Macos,
    Unknown,
}

pub fn session() -> Session {
    #[cfg(target_os = "macos")]
    {
        Session::Macos
    }
    #[cfg(not(target_os = "macos"))]
    {
        let has = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
        if has("WAYLAND_DISPLAY") {
            Session::Wayland
        } else if has("DISPLAY") {
            Session::X11
        } else {
            Session::Unknown
        }
    }
}

/// GNOME 的 Wayland 会话：热键走自带的 Shell 扩展，粘贴走 Mutter RemoteDesktop。
pub fn is_gnome_wayland() -> bool {
    #[cfg(target_os = "linux")]
    {
        gnome::is_gnome_wayland()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// 注册全局热键并运行 `body`，`body` 收到注册结果。注册成功后每次触发向 `tx` 发送一个 `()`。
/// 应在主线程调用：macOS 的 Carbon 事件必须由主线程分发，那里 `body` 会被放到工作线程上运行。
/// X11 和 macOS 由应用自己注册；纯 Wayland 不允许，需要把 `cliptray toggle` 绑定到桌面环境的快捷键。
pub fn run_with_hotkey<R: Send + 'static>(
    spec: &HotkeySpec,
    tx: Sender<()>,
    body: impl FnOnce(Result<()>) -> R + Send + 'static,
) -> R {
    run_session(spec, tx, None, body)
}

/// 和 [`run_with_hotkey`] 一样，另外在主线程上维护菜单栏图标。
pub fn run_session<R: Send + 'static>(
    spec: &HotkeySpec,
    tx: Sender<()>,
    status: Option<StatusIcon>,
    body: impl FnOnce(Result<()>) -> R + Send + 'static,
) -> R {
    #[cfg(target_os = "linux")]
    {
        *HOTKEY_TX.lock().unwrap() = Some(tx.clone());
        let registered = linux_hotkey(spec, tx);
        if let Some(status) = status {
            status_linux::start(status);
        }
        body(registered)
    }
    #[cfg(target_os = "macos")]
    {
        macos::run_session(spec, tx, status, body)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (spec, tx, status);
        body(Err(anyhow::anyhow!(
            "全局热键目前只支持 Linux/X11 和 macOS"
        )))
    }
}

/// 让子进程里的窗口走 X11（XWayland）。Wayland 不允许应用自己决定窗口位置，
/// 历史面板要贴在屏幕底边，就只能用 X11 窗口；有 `DISPLAY` 时才这样做。
/// 其他平台什么也不做。
pub fn prefer_x11_window(cmd: &mut std::process::Command) {
    #[cfg(target_os = "linux")]
    {
        let has_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        if session() == Session::Wayland && has_display {
            cmd.env_remove("WAYLAND_DISPLAY")
                .env("XDG_SESSION_TYPE", "x11")
                .env("WINIT_UNIX_BACKEND", "x11");
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cmd;
    }
}

/// 换热键的函数；注册成功的后端把它放在这里。只在 Linux 上使用，macOS 换快捷键要重启。
#[cfg(target_os = "linux")]
type Rebinder = Box<dyn Fn(&HotkeySpec) -> Result<()> + Send>;
#[cfg(target_os = "linux")]
static REBINDER: std::sync::Mutex<Option<Rebinder>> = std::sync::Mutex::new(None);
/// 触发热键时要通知的通道，初次注册失败后再换热键时要用它重新注册。
#[cfg(target_os = "linux")]
static HOTKEY_TX: std::sync::Mutex<Option<Sender<()>>> = std::sync::Mutex::new(None);

/// 不重启守护进程就换全局热键。新热键注册不上时旧热键保持有效并返回错误；
/// 启动时注册就失败的，这里会重新尝试注册。macOS 目前需要重启。
pub fn rebind_hotkey(spec: &HotkeySpec) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        if let Some(rebind) = REBINDER.lock().unwrap().as_ref() {
            return rebind(spec);
        }
        let tx = HOTKEY_TX
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("全局热键还没有初始化"))?;
        linux_hotkey(spec, tx)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = spec;
        anyhow::bail!("macOS 上更换快捷键需要重新启动守护进程")
    }
}

/// Linux 热键：GNOME Wayland 走 Shell 扩展（XGrabKey 在那里只对 X11 窗口有效），
/// 扩展不可用时退回 X11 并说明限制；其他会话走 X11；纯 Wayland 不允许抓取。
#[cfg(target_os = "linux")]
fn linux_hotkey(spec: &HotkeySpec, tx: Sender<()>) -> Result<()> {
    let x11_rebinder = |tx: Sender<()>| -> Result<()> {
        let cmd = x11::spawn_hotkey_listener(spec, tx)?;
        *REBINDER.lock().unwrap() = Some(Box::new(move |new: &HotkeySpec| {
            let (reply_tx, reply_rx) = std::sync::mpsc::channel();
            cmd.send((new.clone(), reply_tx))
                .map_err(|_| anyhow::anyhow!("热键线程已退出，需要重启守护进程"))?;
            reply_rx
                .recv_timeout(std::time::Duration::from_secs(3))
                .map_err(|_| anyhow::anyhow!("热键线程没有响应"))?
        }));
        Ok(())
    };
    if gnome::is_gnome_wayland() {
        let gnome_err = match gnome::spawn_hotkey_listener(spec, tx.clone()) {
            Ok(rebind) => {
                *REBINDER.lock().unwrap() = Some(rebind);
                return Ok(());
            }
            Err(e) => e,
        };
        return match x11_rebinder(tx) {
            Ok(()) => {
                eprintln!(
                    "GNOME 扩展不可用（{gnome_err:#}）；已退回 XWayland 抓取，\
                     只有焦点在 X11 窗口时热键才有效。"
                );
                Ok(())
            }
            Err(_) => Err(gnome_err),
        };
    }
    if session() == Session::Wayland && std::env::var_os("DISPLAY").is_none() {
        anyhow::bail!("纯 Wayland 会话不允许应用抓取全局热键");
    }
    x11_rebinder(tx)
}

/// 菜单栏菜单点下去的动作。文案跟 iCopy 状态栏菜单的实测顺序，广告项和未复刻的功能不在这里。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuAction {
    About,
    Toggle,
    Settings,
    Quit,
}

#[derive(Clone, Debug)]
pub struct TrayLabels {
    pub about: String,
    pub setting: String,
    pub clipboard: String,
    pub quit: String,
}

pub enum TrayControl {
    Visible(bool),
    Relabel(TrayLabels),
}

pub struct TrayIo {
    pub actions: Sender<MenuAction>,
    pub control: Receiver<TrayControl>,
}

pub struct StatusIcon {
    pub io: TrayIo,
    pub labels: TrayLabels,
    pub visible: bool,
}

/// 返回剪切板变化计数的函数；连接断开后返回 `None`。
pub type ChangeCounter = Box<dyn FnMut() -> Option<u64> + Send>;

/// 剪切板变化计数。数不出来的平台返回 `None`，监控会退回到每轮读内容。
/// Linux 上只在 arboard 走 X11 时可用：X11 会话，以及不支持 data-control 的 GNOME Wayland。
/// 其他 Wayland 桌面上 arboard 直接读 Wayland 剪切板，XWayland 的通知不一定跟得上，不能用。
pub fn clipboard_counter() -> Option<ChangeCounter> {
    #[cfg(target_os = "linux")]
    {
        if session() != Session::X11 && !is_gnome_wayland() {
            return None;
        }
        x11::clipboard_counter().ok()
    }
    #[cfg(target_os = "macos")]
    {
        Some(Box::new(macos::pasteboard_change_count))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

pub fn active_app() -> Box<dyn ActiveApp> {
    #[cfg(target_os = "linux")]
    {
        match x11::X11ActiveApp::new() {
            Ok(a) => Box::new(a),
            Err(_) => Box::new(NoActiveApp),
        }
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::FrontApp)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Box::new(NoActiveApp)
    }
}

/// 主屏幕尺寸，用来在面板第一帧之前摆好窗口；拿不到时返回 `None`（例如 Wayland）。
/// macOS 是逻辑点；X11 是物理像素，缩放不为 1 时由面板第一帧按 egui 报告的显示器尺寸纠正。
pub fn main_screen_size() -> Option<(f32, f32)> {
    #[cfg(target_os = "linux")]
    {
        x11::screen_size().map(|(w, h)| (w as f32, h as f32))
    }
    #[cfg(target_os = "macos")]
    {
        Some(macos::main_screen_size())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// 工作区相对屏幕四边的内缩 (左, 右, 上, 下)，单位与 [`main_screen_size`] 相同。
/// Dock、顶栏占的位置在里面；拿不到或不需要避开时返回 `None`（macOS 的面板有意盖在 Dock 上）。
pub fn work_area_insets() -> Option<(f32, f32, f32, f32)> {
    #[cfg(target_os = "linux")]
    {
        x11::work_area_insets().map(|(l, r, t, b)| (l as f32, r as f32, t as f32, b as f32))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// 向当前焦点窗口发送粘贴按键。
pub fn send_paste(spec: &HotkeySpec) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        if session() == Session::Wayland {
            if gnome::is_gnome_wayland() {
                return gnome::send_key(spec);
            }
            return wtype(spec);
        }
        x11::send_key(spec)
    }
    #[cfg(target_os = "macos")]
    {
        macos::send_key(spec)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = spec;
        anyhow::bail!("模拟粘贴目前只支持 Linux 和 macOS")
    }
}

/// 界面语言：macOS 取系统偏好语言（iCopy 跟随它），其他平台取区域设置环境变量。
pub fn ui_language() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        macos::preferred_language()
    }
    #[cfg(not(target_os = "macos"))]
    {
        ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .filter_map(|k| std::env::var(k).ok())
            .find(|v| !v.is_empty())
    }
}

/// 把面板窗口提到 Dock 之上（iCopy 的面板层级）。
///
/// # Safety
/// `ns_view` 必须是主线程上仍然有效的 `NSView`。
#[cfg(target_os = "macos")]
pub unsafe fn raise_above_dock(ns_view: *mut std::ffi::c_void) {
    unsafe { macos::raise_above_dock(ns_view) }
}

/// 常驻面板藏起窗口后调用，让系统把前台还给之前的应用（见 `macos::yield_focus`）。
/// 其他平台的窗口管理器在窗口消失时自己会处理焦点。必须在主线程调用。
pub fn yield_focus() {
    #[cfg(target_os = "macos")]
    macos::yield_focus();
}

/// 在面板抢到焦点之前调用，记下当前前台应用，供 macOS 模拟粘贴时把按键送回去。
pub fn note_paste_target() {
    #[cfg(target_os = "macos")]
    macos::note_paste_target();
}

/// 面板进程没有自己的记录时，用守护进程传来的进程号。
pub fn set_paste_target(pid: i32) {
    #[cfg(target_os = "macos")]
    macos::set_paste_target(pid);
    #[cfg(not(target_os = "macos"))]
    let _ = pid;
}

/// 打开面板之前记下的前台进程。没有记录时是 0。
pub fn paste_target() -> i32 {
    #[cfg(target_os = "macos")]
    {
        macos::paste_target()
    }
    #[cfg(not(target_os = "macos"))]
    {
        0
    }
}

/// 用户在系统文件面板里选中的路径。macOS 上会保住安全作用域，直到这个值被丢掉。
pub struct PickedPath {
    pub path: std::path::PathBuf,
    #[cfg(target_os = "macos")]
    access: *mut std::ffi::c_void,
}

impl Drop for PickedPath {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if !self.access.is_null() {
            macos::end_security_scope(self.access);
        }
    }
}

/// 弹出系统的打开面板，让用户选一个已有的文件或目录。
///
/// macOS 会拦住对「其他 App 容器」的直接读取（SQLite 因此报 error 14）。
/// 用户在这个面板里点一下，系统才把读权限发给当前进程。其他平台没有这个限制，返回 `None`。
pub fn pick_existing(initial: Option<&std::path::Path>, message: &str) -> Option<PickedPath> {
    #[cfg(target_os = "macos")]
    {
        macos::pick_existing(initial, message)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (initial, message);
        None
    }
}

/// 文件面板的结果。取消和「这台机器没有文件面板」要分开，后者才提示用户自己填路径。
pub enum FilePick {
    Chosen(PickedPath),
    Cancelled,
    Unavailable,
}

/// 选择一个已有文件。macOS 用打开面板；Linux 依次试 `zenity`、`kdialog`。
pub fn pick_open_file(initial: Option<&std::path::Path>, message: &str) -> FilePick {
    #[cfg(target_os = "macos")]
    {
        match macos::pick_file(initial, message) {
            Some(path) => FilePick::Chosen(path),
            None => FilePick::Cancelled,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        linux_file_dialog(message, initial, false)
    }
}

/// 选择保存位置。`suggested` 的最后一段是默认文件名。
pub fn pick_save_file(suggested: &std::path::Path, message: &str) -> FilePick {
    #[cfg(target_os = "macos")]
    {
        match macos::pick_save(suggested, message) {
            Some(path) => FilePick::Chosen(path),
            None => FilePick::Cancelled,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        linux_file_dialog(message, Some(suggested), true)
    }
}

#[cfg(not(target_os = "macos"))]
fn linux_file_dialog(message: &str, initial: Option<&std::path::Path>, save: bool) -> FilePick {
    let suggested = initial
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let zenity = if save {
        vec![
            "--file-selection".to_owned(),
            "--save".to_owned(),
            "--confirm-overwrite".to_owned(),
            format!("--title={message}"),
            format!("--filename={suggested}"),
        ]
    } else {
        vec![
            "--file-selection".to_owned(),
            format!("--title={message}"),
            format!("--filename={suggested}"),
        ]
    };
    match run_dialog("zenity", &zenity) {
        DialogRun::Path(path) => return FilePick::Chosen(PickedPath { path }),
        DialogRun::Cancelled => return FilePick::Cancelled,
        DialogRun::Missing => {}
    }
    let start = if suggested.is_empty() {
        std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .display()
            .to_string()
    } else {
        suggested
    };
    let kdialog = if save {
        vec![
            format!("--title={message}"),
            "--getsavefilename".to_owned(),
            start,
        ]
    } else {
        vec![
            format!("--title={message}"),
            "--getopenfilename".to_owned(),
            start,
        ]
    };
    match run_dialog("kdialog", &kdialog) {
        DialogRun::Path(path) => FilePick::Chosen(PickedPath { path }),
        DialogRun::Cancelled => FilePick::Cancelled,
        DialogRun::Missing => FilePick::Unavailable,
    }
}

#[cfg(not(target_os = "macos"))]
enum DialogRun {
    Path(std::path::PathBuf),
    Cancelled,
    Missing,
}

#[cfg(not(target_os = "macos"))]
fn run_dialog(program: &str, args: &[String]) -> DialogRun {
    match std::process::Command::new(program).args(args).output() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => DialogRun::Missing,
        Err(_) => DialogRun::Cancelled,
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            let text = text.trim();
            if text.is_empty() {
                DialogRun::Cancelled
            } else {
                DialogRun::Path(std::path::PathBuf::from(text))
            }
        }
        Ok(_) => DialogRun::Cancelled,
    }
}

/// 菜单栏「关于」。macOS 在主线程直接开系统关于面板，不会走到这里。
/// Linux 没有统一的关于窗口，用桌面通知报出版本。
pub fn show_about() {
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("notify-send")
            .args([
                "-a",
                "Cliptray",
                "Cliptray",
                concat!("Cliptray ", env!("CARGO_PKG_VERSION")),
            ])
            .status();
    }
}

/// 把设置进程的图标放进 Dock。窗口图标走 eframe；macOS 的 Dock 用的是应用图标。
/// 其他平台没有单独的 Dock 图标，任务栏用的就是窗口图标。
pub fn set_dock_icon(width: u32, height: u32, rgba: &[u8]) {
    #[cfg(target_os = "macos")]
    macos::set_application_icon(width, height, rgba);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (width, height, rgba);
    }
}

/// 把 `pid` 那个进程已经打开的窗口带到前面。
///
/// 设置窗口开着时留在 Dock / 任务栏里。再点一次菜单不会新开进程，
/// macOS 上从外面激活那个进程；其他平台靠设置进程自己收到 `SIGUSR1` 后把窗口显示出来。
pub fn raise_process(pid: u32) {
    #[cfg(target_os = "macos")]
    macos::raise_process(pid);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
    }
}

/// 启动时没有授权：先清掉升级留下的旧条目，再弹出系统授权框。返回是否清掉了旧条目。
/// 其他平台什么都不做。
pub fn repair_accessibility() -> bool {
    #[cfg(target_os = "macos")]
    {
        let cleared = macos::clear_stale_accessibility_entry();
        macos::request_accessibility();
        cleared
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// 没有授权就弹出系统的授权框。只在 macOS 上有意义，其他平台恒为真。
pub fn request_accessibility() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::request_accessibility()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// macOS 合成按键需要「辅助功能」授权；其他平台不需要，恒为真。
pub fn accessibility_trusted() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::accessibility_trusted()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// 把来源应用的图标导出成 PNG 写到 `out`。找不到图标时返回 `Ok(false)`。
pub fn export_app_icon(app: &str, out: &std::path::Path) -> Result<bool> {
    #[cfg(target_os = "macos")]
    {
        macos::export_app_icon(app, out)
    }
    #[cfg(not(target_os = "macos"))]
    {
        match crate::appicon::find_desktop_icon(app, &crate::appicon::xdg_data_dirs()) {
            Some(src) => {
                std::fs::copy(&src, out)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

/// Wayland 没有通用的按键注入协议，借助外部的 `wtype`（需要合成器支持 virtual-keyboard）。
#[cfg(target_os = "linux")]
fn wtype(spec: &HotkeySpec) -> Result<()> {
    let args = wtype_args(spec);
    let status = std::process::Command::new("wtype")
        .args(&args)
        .status()
        .map_err(|e| {
            anyhow::anyhow!(
                "Wayland 下模拟粘贴需要安装 wtype（{e}）；也可以在面板里用“拷贝”，再手动粘贴"
            )
        })?;
    anyhow::ensure!(status.success(), "wtype 执行失败: {status}");
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn wtype_args(spec: &HotkeySpec) -> Vec<String> {
    let mut args = Vec::new();
    let mods = [
        (spec.mods.ctrl, "ctrl"),
        (spec.mods.alt, "alt"),
        (spec.mods.shift, "shift"),
        (spec.mods.super_key, "logo"),
    ];
    for (on, name) in mods {
        if on {
            args.extend(["-M".to_owned(), name.to_owned()]);
        }
    }
    args.extend(["-k".to_owned(), spec.x_key_name()]);
    for (on, name) in mods.iter().rev() {
        if *on {
            args.extend(["-m".to_owned(), (*name).to_owned()]);
        }
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wtype_presses_then_releases_modifiers_in_reverse() {
        let spec: HotkeySpec = "ctrl+shift+v".parse().unwrap();
        assert_eq!(
            wtype_args(&spec),
            [
                "-M", "ctrl", "-M", "shift", "-k", "v", "-m", "shift", "-m", "ctrl"
            ]
        );
    }

    #[test]
    fn wtype_named_key() {
        let spec: HotkeySpec = "shift+insert".parse().unwrap();
        assert_eq!(
            wtype_args(&spec),
            ["-M", "shift", "-k", "Insert", "-m", "shift"]
        );
    }

    #[test]
    fn wtype_uses_x_key_names() {
        for (hotkey, name) in [("shift+delete", "Delete"), ("f5", "F5"), ("ctrl+.", "period")] {
            let args = wtype_args(&hotkey.parse().unwrap());
            let at = args.iter().position(|a| a == "-k").unwrap();
            assert_eq!(args[at + 1], name, "{hotkey}");
        }
    }
}
