//! 设置窗口。对应 iCopy 点菜单栏图标后的 Setting。
//!
//! 侧边栏只放 Cliptray 已经有行为的页：剪切板、通用设置、黑名单。
//! 免费 Apps、购买是推广；快捷回复、备份、剪切板堆栈这三项功能本身还没有复刻。
//! 外观见 `settings_ui`。

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use anyhow::{Result, anyhow};
use eframe::egui::{
    self, Color32, CornerRadius, RichText, ScrollArea, Sense, Stroke, StrokeKind, TextEdit, vec2,
};

use crate::autostart;
use crate::config::{Action, ClickAction, Config, Language, Paths};
use crate::hotkey::HotkeySpec;
use crate::i18n::{Lang, MenuWord, Text};
use crate::ipc::{self, Command};
use crate::model::Tag;
use crate::picker;
use crate::settings_ui::{self as ui_kit, Glyph, Recorded};
use crate::store::Store;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Clipboard,
    General,
    Blacklist,
}

impl Page {
    const ALL: [Page; 3] = [Page::General, Page::Clipboard, Page::Blacklist];

    fn word(self) -> MenuWord {
        match self {
            Page::Clipboard => MenuWord::Clipboard,
            Page::General => MenuWord::General,
            Page::Blacklist => MenuWord::Blacklist,
        }
    }

    /// 侧栏图标和颜色，取自 iCopy 侧栏截图里各项的主色。
    fn badge(self) -> (Glyph, Color32) {
        match self {
            Page::Clipboard => (Glyph::Clipboard, Color32::from_rgb(0xE8, 0x5D, 0x96)),
            Page::General => (Glyph::Gear, Color32::from_rgb(0x1F, 0x8F, 0xF2)),
            Page::Blacklist => (Glyph::Stop, Color32::from_rgb(0xF0, 0x44, 0x4F)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Confirm {
    Restore,
    Initialize,
}

/// 存储时间的档位。天数是按 iCopy 文案（天/周/月/季度/半年/年/无限制）取的整档，
/// 滑块上的顺序和 iCopy 一致：无限制在最右。刻度的精确含义没有从界面里读到。
const HISTORY: &[u32] = &[1, 7, 30, 90, 180, 365, 0];
/// 磁盘上限（MiB）。1GB 是 iCopy 设置页上看到的当前值，其余档位是常用步进。
const DISK_MB: &[u64] = &[0, 100, 512, 1024, 2048, 5120];

/// 守护进程再点一次「设置」时发 `SIGUSR1`。处理函数只写原子变量并往管道写一个字节。
static RAISE: AtomicBool = AtomicBool::new(false);
static WAKE_WRITE: AtomicI32 = AtomicI32::new(-1);
static UI_CTX: Mutex<Option<egui::Context>> = Mutex::new(None);

extern "C" fn on_raise(sig: libc::c_int) {
    RAISE.store(true, Ordering::SeqCst);
    let fd = WAKE_WRITE.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = [1u8];
        unsafe {
            libc::write(fd, byte.as_ptr().cast(), 1);
        }
    }
    // 有的 libc 在信号送达后把处理函数还原成默认（会杀掉进程）。马上装回去。
    unsafe {
        libc::signal(sig, on_raise as *const () as libc::sighandler_t);
    }
}

/// 装上 `SIGUSR1` 处理，并放开启动时由守护进程挡住的那个信号。
/// 管道用来立刻叫醒事件循环；只靠 200ms 的重绘，窗口被挡住时要等下一帧才出现。
fn install_raise_handler() {
    let mut fds = [0; 2];
    // 写端必须非阻塞：信号处理函数里不能卡在 write 上。读端保持阻塞，线程才不会空转。
    let piped = unsafe { libc::pipe(fds.as_mut_ptr()) == 0 };
    unsafe {
        if piped {
            let flags = libc::fcntl(fds[1], libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
            WAKE_WRITE.store(fds[1], Ordering::SeqCst);
        }
        libc::signal(libc::SIGUSR1, on_raise as *const () as libc::sighandler_t);
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGUSR1);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
    if !piped {
        return;
    }
    let read_fd = fds[0];
    let _ = std::thread::Builder::new()
        .name("settings-raise".into())
        .spawn(move || {
            let mut buf = [0u8; 32];
            loop {
                let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n == 0 {
                    break;
                }
                if n < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                RAISE.store(true, Ordering::SeqCst);
                if let Some(ctx) = UI_CTX.lock().ok().and_then(|g| g.clone()) {
                    ctx.request_repaint();
                }
            }
        });
}

fn raise_if_asked(ctx: &egui::Context) {
    if let Ok(mut slot) = UI_CTX.lock()
        && slot.is_none()
    {
        *slot = Some(ctx.clone());
    }
    if RAISE.swap(false, Ordering::SeqCst) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }
}

fn settings_icon() -> egui::IconData {
    let (width, height, rgba) = crate::statusicon::app_icon_rgba();
    egui::IconData {
        rgba,
        width,
        height,
    }
}

pub fn run(cfg: Config, paths: Paths) -> Result<()> {
    install_raise_handler();
    let viewport = egui::ViewportBuilder::default()
        .with_title("Cliptray")
        .with_app_id("cliptray-settings")
        .with_inner_size([920.0, 780.0])
        .with_min_inner_size([760.0, 560.0])
        .with_resizable(true)
        .with_maximize_button(false)
        // macOS：内容延伸到标题栏下面，红黄绿按钮浮在侧栏上，和 iCopy 一样。其他系统忽略这几项。
        .with_fullsize_content_view(true)
        .with_titlebar_shown(false)
        .with_title_shown(false)
        // 其他系统：不用系统标题栏（Wayland 下 GNOME 没有服务端装饰，补画的又小又看不清），
        // 在界面里自己画拖动条和关闭按钮，见 `ui_kit::window_controls`。
        .with_decorations(cfg!(target_os = "macos"))
        // 打开期间留在 Dock / 任务栏里，点图标就能把设置窗口换到前台。
        // 关掉窗口后这个进程退出，图标跟着消失。守护进程本身仍不进 Dock。
        .with_taskbar(true)
        .with_icon(std::sync::Arc::new(settings_icon()));
    let options = eframe::NativeOptions {
        viewport,
        event_loop_builder: Some(Box::new(|_builder| {
            #[cfg(target_os = "macos")]
            {
                use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
                // Regular 才会在 Dock 里占一个图标。Accessory 只有菜单栏，点不到。
                _builder.with_activation_policy(ActivationPolicy::Regular);
            }
        })),
        ..Default::default()
    };
    eframe::run_native(
        "Cliptray",
        options,
        Box::new(move |cc| {
            #[cfg(target_os = "macos")]
            {
                let (w, h, rgba) = crate::statusicon::app_icon_rgba();
                crate::platform::set_dock_icon(w, h, &rgba);
            }
            let have_cjk = picker::install_system_fonts(&cc.egui_ctx);
            let lang = Lang::resolve(
                cfg.language,
                crate::platform::ui_language().as_deref(),
                have_cjk,
            );
            ui_kit::apply_visuals(&cc.egui_ctx);
            Ok(Box::new(SettingsApp::new(cfg, paths, lang, have_cjk)))
        }),
    )
    .map_err(|e| anyhow!("无法打开设置窗口: {e}"))?;
    Ok(())
}

struct SettingsApp {
    cfg: Config,
    paths: Paths,
    lang: Lang,
    have_cjk: bool,
    page: Page,
    /// 快捷键按钮是否在等按键。
    recording: bool,
    /// 黑名单里选中的行和待添加的应用名。
    blacklist_selected: Option<usize>,
    blacklist_input: String,
    confirm: Option<Confirm>,
    error: Option<String>,
    focused_once: bool,
    /// 从 iCopy 导入时填写的 data.sqlite 或目录。iCopy 只有 macOS 版。
    #[cfg(target_os = "macos")]
    import_path: String,
    #[cfg(target_os = "macos")]
    import_note: Option<ImportNote>,
    /// 后台导入。界面线程只收结果，避免大图历史卡住设置窗口。
    #[cfg(target_os = "macos")]
    import_job: Option<Receiver<std::result::Result<crate::icopy::ImportReport, ImportFail>>>,
    /// 这次导入用的路径。权限被拒绝时，文件面板要指回这里。
    #[cfg(target_os = "macos")]
    import_source: Option<PathBuf>,
    /// 已经让用户点选过一次。再被拒绝就只提示，不再弹面板。
    #[cfg(target_os = "macos")]
    import_after_pick: bool,
    /// 点选带来的读取权限。导入线程还在读的时候不能丢掉，否则作用域会提前结束。
    #[cfg(target_os = "macos")]
    import_access: Option<crate::platform::PickedPath>,
    /// Cliptray 自己的数据文件。留空时点导出/导入会弹出系统文件面板。
    transfer_path: String,
    transfer_note: Option<TransferNote>,
    transfer_job: Option<Receiver<std::result::Result<TransferDone, String>>>,
    /// 保存或打开面板给出的权限，要留到后台读写结束。
    transfer_access: Option<crate::platform::PickedPath>,
    transfer_exporting: bool,
}

enum TransferNote {
    Ok(String),
    Err(String),
}

enum TransferDone {
    Exported(usize),
    Imported(crate::transfer::Report),
}

#[cfg(target_os = "macos")]
enum ImportNote {
    Ok(String),
    Err(String),
}

#[cfg(target_os = "macos")]
enum ImportFail {
    /// 读 iCopy 容器被系统拦住，要在主线程弹出文件面板。
    NeedPick,
    Message(String),
}

#[cfg(target_os = "macos")]
fn import_at(
    data_dir: &std::path::Path,
    source: &std::path::Path,
) -> Result<crate::icopy::ImportReport> {
    let mut store = Store::open(data_dir)?;
    crate::icopy::import(&mut store, source)
}

/// macOS 拒绝读取其他 App 容器时，`stat` 仍可能成功，真正 `open` 才失败，SQLite 报 error 14。
#[cfg(target_os = "macos")]
fn access_blocked(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}");
    text.contains("Permission denied")
        || text.contains("Operation not permitted")
        || text.contains("unable to open database file")
        || text.contains("Full Disk Access")
}

impl SettingsApp {
    fn new(cfg: Config, paths: Paths, lang: Lang, have_cjk: bool) -> Self {
        SettingsApp {
            cfg,
            paths,
            lang,
            have_cjk,
            page: Page::Clipboard,
            recording: false,
            blacklist_selected: None,
            blacklist_input: String::new(),
            confirm: None,
            error: None,
            focused_once: false,
            #[cfg(target_os = "macos")]
            import_path: crate::icopy::default_documents_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            #[cfg(target_os = "macos")]
            import_note: None,
            #[cfg(target_os = "macos")]
            import_job: None,
            #[cfg(target_os = "macos")]
            import_source: None,
            #[cfg(target_os = "macos")]
            import_after_pick: false,
            #[cfg(target_os = "macos")]
            import_access: None,
            transfer_path: String::new(),
            transfer_note: None,
            transfer_job: None,
            transfer_access: None,
            transfer_exporting: false,
        }
    }

    fn busy(&self) -> bool {
        if self.transfer_job.is_some() {
            return true;
        }
        #[cfg(target_os = "macos")]
        if self.import_job.is_some() {
            return true;
        }
        false
    }

    #[cfg(target_os = "macos")]
    fn importing(&self) -> bool {
        self.import_job.is_some()
    }

    #[cfg(target_os = "macos")]
    fn start_import(&mut self, ctx: &egui::Context) {
        if self.busy() {
            return;
        }
        let raw = self.import_path.trim();
        let source = if raw.is_empty() {
            crate::icopy::default_documents_dir()
        } else {
            Some(PathBuf::from(raw))
        };
        let Some(source) = source else {
            self.import_note = Some(ImportNote::Err(
                self.word(MenuWord::ImportNotFound).to_owned(),
            ));
            return;
        };
        // 留空时用的是找出来的目录，写回输入框，方便选中复制。
        self.import_path = source.display().to_string();
        self.import_access = None;
        self.spawn_import(ctx, source, false);
    }

    #[cfg(target_os = "macos")]
    fn spawn_import(&mut self, ctx: &egui::Context, source: PathBuf, after_pick: bool) {
        let data_dir = self.paths.data_dir.clone();
        let (tx, rx) = mpsc::channel();
        let reading = source.clone();
        let spawned = std::thread::Builder::new()
            .name("icopy-import".into())
            .spawn(move || {
                let result = match import_at(&data_dir, &reading) {
                    Ok(report) => Ok(report),
                    Err(e) if access_blocked(&e) => Err(ImportFail::NeedPick),
                    Err(e) => Err(ImportFail::Message(format!("{e:#}"))),
                };
                let _ = tx.send(result);
            });
        if let Err(e) = spawned {
            self.import_note = Some(ImportNote::Err(format!("{e:#}")));
            return;
        }
        self.import_source = Some(source);
        self.import_after_pick = after_pick;
        self.import_job = Some(rx);
        self.import_note = None;
        ctx.request_repaint();
    }

    /// 把已经结束的导入收上来。文件面板必须留在主线程。
    #[cfg(target_os = "macos")]
    fn poll_import(&mut self, ctx: &egui::Context) {
        let ready = {
            let Some(rx) = &self.import_job else {
                return;
            };
            match rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(16));
                    return;
                }
                Err(TryRecvError::Disconnected) => None,
            }
        };
        self.import_job = None;
        let source = self.import_source.take();
        let after_pick = self.import_after_pick;
        // 工作线程已经读完，可以结束上一次点选的作用域。
        self.import_access = None;
        let Some(result) = ready else {
            self.import_note = Some(ImportNote::Err(
                self.word(MenuWord::ImportInterrupted).to_owned(),
            ));
            return;
        };
        match result {
            Ok(report) => {
                self.import_note = Some(ImportNote::Ok(self.lang_summary(report)));
            }
            Err(ImportFail::NeedPick) => {
                if after_pick {
                    self.import_note = Some(ImportNote::Err(
                        self.word(MenuWord::ImportDenied).to_owned(),
                    ));
                } else if let Some(source) = source {
                    self.import_with_user_pick(ctx, &source);
                }
            }
            Err(ImportFail::Message(msg)) => {
                self.import_note = Some(ImportNote::Err(msg));
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn lang_summary(&self, report: crate::icopy::ImportReport) -> String {
        self.summarize(
            report.inserted,
            report.skipped,
            report.failed,
            &report.failures,
        )
    }

    /// 直接读被系统拦住时，让用户在打开面板里点一次。点选会把读权限交给这个进程。
    /// 面板本身在主线程；选完之后的导入仍回到后台线程。
    #[cfg(target_os = "macos")]
    fn import_with_user_pick(&mut self, ctx: &egui::Context, source: &Path) {
        let Some(picked) =
            crate::platform::pick_existing(Some(source), self.word(MenuWord::ImportPick))
        else {
            self.import_note = Some(ImportNote::Err(
                self.word(MenuWord::ImportDenied).to_owned(),
            ));
            return;
        };
        let path = picked.path.clone();
        self.import_path = path.display().to_string();
        self.import_access = Some(picked);
        self.spawn_import(ctx, path, true);
    }

    fn start_export(&mut self, ctx: &egui::Context) {
        self.start_transfer(ctx, true);
    }

    fn start_data_import(&mut self, ctx: &egui::Context) {
        self.start_transfer(ctx, false);
    }

    fn start_transfer(&mut self, ctx: &egui::Context, export: bool) {
        if self.busy() {
            return;
        }
        let Some(path) = self.resolve_transfer_path(export) else {
            return;
        };
        self.spawn_transfer(ctx, path, export);
    }

    /// 输入框里有路径就用它；否则弹出系统的保存或打开面板。
    fn resolve_transfer_path(&mut self, save: bool) -> Option<PathBuf> {
        let typed = self.transfer_path.trim();
        if !typed.is_empty() {
            self.transfer_access = None;
            let path = expand_tilde(typed);
            if save && path.extension().is_none() {
                return Some(path.with_extension("zip"));
            }
            return Some(path);
        }
        let suggested = suggested_archive();
        let message = self.word(if save {
            MenuWord::TransferPickSave
        } else {
            MenuWord::TransferPickOpen
        });
        let picked = if save {
            crate::platform::pick_save_file(&suggested, message)
        } else {
            crate::platform::pick_open_file(Some(suggested.parent().unwrap_or(Path::new("."))), message)
        };
        match picked {
            crate::platform::FilePick::Chosen(picked) => {
                let path = picked.path.clone();
                self.transfer_path = path.display().to_string();
                self.transfer_access = Some(picked);
                Some(path)
            }
            crate::platform::FilePick::Cancelled => None,
            crate::platform::FilePick::Unavailable => {
                self.transfer_note = Some(TransferNote::Err(
                    self.word(MenuWord::TransferNeedPath).to_owned(),
                ));
                None
            }
        }
    }

    fn spawn_transfer(&mut self, ctx: &egui::Context, path: PathBuf, export: bool) {
        let data_dir = self.paths.data_dir.clone();
        let reading = path.clone();
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("cliptray-transfer".into())
            .spawn(move || {
                let result = if export {
                    match Store::open(&data_dir)
                        .and_then(|store| crate::transfer::export(&store, &reading))
                    {
                        Ok(n) => Ok(TransferDone::Exported(n)),
                        Err(e) => Err(format!("{e:#}")),
                    }
                } else {
                    match Store::open(&data_dir)
                        .and_then(|mut store| crate::transfer::import(&mut store, &reading))
                    {
                        Ok(report) => Ok(TransferDone::Imported(report)),
                        Err(e) => Err(format!("{e:#}")),
                    }
                };
                let _ = tx.send(result);
            });
        if let Err(e) = spawned {
            self.transfer_access = None;
            self.transfer_note = Some(TransferNote::Err(format!("{e:#}")));
            return;
        }
        self.transfer_path = path.display().to_string();
        self.transfer_exporting = export;
        self.transfer_job = Some(rx);
        self.transfer_note = None;
        ctx.request_repaint();
    }

    fn poll_transfer(&mut self, ctx: &egui::Context) {
        let ready = {
            let Some(rx) = &self.transfer_job else {
                return;
            };
            match rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(16));
                    return;
                }
                Err(TryRecvError::Disconnected) => None,
            }
        };
        self.transfer_job = None;
        // 后台已经读写完，可以结束文件面板给的作用域。
        self.transfer_access = None;
        let Some(result) = ready else {
            self.transfer_note = Some(TransferNote::Err(
                self.word(MenuWord::ImportInterrupted).to_owned(),
            ));
            return;
        };
        self.transfer_note = Some(match result {
            Ok(TransferDone::Exported(count)) => {
                let mut text = self.lang.export_summary(count);
                if !self.transfer_path.is_empty() {
                    text.push('\n');
                    text.push_str(&self.transfer_path);
                }
                TransferNote::Ok(text)
            }
            Ok(TransferDone::Imported(report)) => TransferNote::Ok(self.summarize(
                report.inserted,
                report.skipped,
                report.failed,
                &report.failures,
            )),
            Err(msg) => TransferNote::Err(msg),
        });
    }

    fn summarize(&self, inserted: usize, skipped: usize, failed: usize, failures: &[String]) -> String {
        let mut text = self.lang.import_summary(inserted, skipped, failed);
        if !failures.is_empty() {
            text.push('\n');
            text.push_str(&failures.join("\n"));
        }
        text
    }

    fn word(&self, word: MenuWord) -> &'static str {
        self.lang.menu(word)
    }

    fn persist(&mut self, launch_changed: bool) {
        if let Err(e) = self.cfg.save(&self.paths.config_file) {
            self.error = Some(format!("{e:#}"));
            return;
        }
        if launch_changed
            && let Err(e) = std::env::current_exe()
                .map_err(anyhow::Error::from)
                .and_then(|p| autostart::apply(self.cfg.launch_at_startup, &p))
        {
            self.error = Some(format!("{e:#}"));
            return;
        }
        self.error = None;
        // 守护进程没在运行不算错误；它在运行却拒绝了（例如热键被占用），要让用户看到。
        if let Ok(reply) = ipc::send(&self.paths.socket, Command::Reload)
            && let Some(msg) = reply.strip_prefix("error: ")
        {
            self.error = Some(msg.to_owned());
        }
    }

    fn set_language(&mut self, language: Language) {
        self.cfg.language = language;
        self.lang = Lang::resolve(
            language,
            crate::platform::ui_language().as_deref(),
            self.have_cjk,
        );
        self.persist(false);
    }

    fn set_hotkey(&mut self, spec: &str) {
        if spec == self.cfg.hotkey {
            return;
        }
        if let Err(e) = spec.parse::<HotkeySpec>() {
            self.error = Some(format!("{e:#}"));
            return;
        }
        let previous = std::mem::replace(&mut self.cfg.hotkey, spec.to_owned());
        self.persist(false);
        if self.error.is_some() {
            // 新热键没能生效，守护进程还在用旧的：配置文件和界面也退回去，下次启动才不会再失败。
            self.cfg.hotkey = previous;
            let _ = self.cfg.save(&self.paths.config_file);
        }
    }

    fn hotkey_label(&self) -> String {
        match self.cfg.hotkey.parse::<HotkeySpec>() {
            Ok(spec) => spec.label(cfg!(target_os = "macos")),
            Err(_) => self.cfg.hotkey.clone(),
        }
    }

    fn add_blacklist_entry(&mut self) {
        let name = std::mem::take(&mut self.blacklist_input);
        if push_blacklist(&mut self.cfg.blacklist, &name) {
            self.blacklist_selected = None;
            self.persist(false);
        }
    }

    fn remove_blacklist_entry(&mut self) {
        if let Some(i) = self.blacklist_selected.take()
            && i < self.cfg.blacklist.len()
        {
            self.cfg.blacklist.remove(i);
            self.persist(false);
        }
    }

    fn restore_default(&mut self) {
        self.cfg = Config::default();
        self.blacklist_selected = None;
        self.lang = Lang::resolve(
            self.cfg.language,
            crate::platform::ui_language().as_deref(),
            self.have_cjk,
        );
        self.persist(true);
    }

    fn initialize(&mut self) {
        self.restore_default();
        if let Ok(mut store) = Store::open(&self.paths.data_dir)
            && let Err(e) = store.clear(Tag::All, false)
        {
            self.error = Some(format!("{e:#}"));
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        // macOS 的红黄绿按钮浮在这里，留出位置。
        ui.add_space(if cfg!(target_os = "macos") {
            44.0
        } else {
            18.0
        });
        ui.vertical_centered(|ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(66.0, 66.0), Sense::hover());
            ui_kit::app_logo(ui.painter(), rect);
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!("Cliptray: {}", env!("CARGO_PKG_VERSION")))
                    .size(13.0)
                    .color(ui_kit::TEXT),
            );
        });
        ui.add_space(46.0);
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            ui.add_space(0.0);
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(10, 0))
                .show(ui, |ui| {
                    for page in Page::ALL {
                        let (glyph, color) = page.badge();
                        let title = self.lang.menu(page.word());
                        if ui_kit::nav_item(ui, self.page == page, glyph, color, title).clicked() {
                            self.page = page;
                        }
                    }
                });
        });
    }
}

impl eframe::App for SettingsApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        raise_if_asked(ctx);
        self.poll_transfer(ctx);
        #[cfg(target_os = "macos")]
        self.poll_import(ctx);
        // 窗口被完全挡住时 eframe 不再调用 `ui`。逻辑帧继续预约重绘，才能看到 SIGUSR1。
        ctx.request_repaint_after(std::time::Duration::from_millis(200));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if !self.focused_once {
            self.focused_once = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(
                self.word(MenuWord::Setting).to_owned(),
            ));
        }
        egui::Panel::left("nav")
            .exact_size(ui_kit::SIDEBAR_W)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(ui_kit::SIDEBAR_BG))
            .show(ui, |ui| self.sidebar(ui));

        let mut confirm_choice: Option<Option<Confirm>> = None;
        if !cfg!(target_os = "macos") {
            ui_kit::window_controls(&ctx);
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(ui_kit::CONTENT_BG)
                    .inner_margin(egui::Margin {
                        left: 26,
                        right: 26,
                        top: if cfg!(target_os = "macos") {
                            30
                        } else {
                            ui_kit::TITLE_BAR_H as i8
                        },
                        bottom: 20,
                    }),
            )
            .show(ui, |ui| {
                if let Some(err) = &self.error {
                    ui.colored_label(ui_kit::ERROR, err);
                }
                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 10.0;
                        match self.page {
                            Page::Clipboard => clipboard_page(self, ui),
                            Page::General => general_page(self, ui),
                            Page::Blacklist => blacklist_page(self, ui),
                        }
                    });
            });

        if let Some(kind) = self.confirm {
            let message = self.lang.menu(match kind {
                Confirm::Restore => MenuWord::SureRestore,
                Confirm::Initialize => MenuWord::SureInitialize,
            });
            let sure = self.lang.text(Text::Sure).to_owned();
            let cancel = self.lang.text(Text::Cancel).to_owned();
            let title = self.lang.text(Text::KindTips);
            egui::Modal::new(egui::Id::unique("settings-confirm")).show(&ctx, |ui| {
                ui.set_min_width(360.0);
                ui.label(RichText::new(title).strong());
                ui.add_space(6.0);
                ui.label(message);
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui_kit::pill_button(ui, &sure, true).clicked() {
                        confirm_choice = Some(Some(kind));
                    }
                    if ui_kit::pill_button(ui, &cancel, true).clicked() {
                        confirm_choice = Some(None);
                    }
                });
            });
        }
        if let Some(choice) = confirm_choice {
            self.confirm = None;
            match choice {
                Some(Confirm::Restore) => self.restore_default(),
                Some(Confirm::Initialize) => self.initialize(),
                None => {}
            }
        }
    }
}

fn clipboard_page(app: &mut SettingsApp, ui: &mut egui::Ui) {
    ui_kit::section_header(
        ui,
        Glyph::Command,
        Color32::from_rgb(0xF2, 0x8C, 0x28),
        app.word(MenuWord::ShowHidePanel),
    );
    ui_kit::card(ui, |ui| {
        let label = app.hotkey_label();
        let hint = app.word(MenuWord::PressShortcut);
        ui_kit::form_row(ui, app.word(MenuWord::ShortcutKey), |ui| {
            if let Recorded::Spec(spec) =
                ui_kit::shortcut_button(ui, &label, hint, &mut app.recording)
            {
                app.set_hotkey(&spec);
            }
        });
        // Linux 上换热键当场生效；macOS 还要重启守护进程。
        if cfg!(target_os = "macos") {
            ui.horizontal(|ui| {
                ui.add_space(ui_kit::LABEL_W + 14.0);
                ui_kit::weak(ui, app.word(MenuWord::ShortcutRestart));
            });
        }
    });

    ui_kit::section_header(
        ui,
        Glyph::Sliders,
        Color32::from_rgb(0x8E, 0x5B, 0xE0),
        app.word(MenuWord::InteractionSettings),
    );
    ui_kit::card(ui, |ui| {
        let modifiers = [
            ("none".to_owned(), app.word(MenuWord::Nothing).to_owned()),
            ("alt".to_owned(), "Alt".to_owned()),
            ("ctrl".to_owned(), "Ctrl".to_owned()),
        ];
        ui_kit::leading_row(ui, |ui| {
            if let Some(v) =
                ui_kit::dropdown(ui, "num", &app.cfg.number_modifier, &modifiers, 190.0)
            {
                app.cfg.number_modifier = v;
                app.persist(false);
            }
            ui_kit::row_label(ui, app.word(MenuWord::NumberShortcut));
            ui_kit::weak(ui, "+ 1~9");
        });
        let clicks = [
            (
                ClickAction::Paste,
                app.word(MenuWord::InputContent).to_owned(),
            ),
            (
                ClickAction::Copy,
                app.word(MenuWord::CopyContent).to_owned(),
            ),
            (
                ClickAction::Select,
                app.word(MenuWord::SelectOnly).to_owned(),
            ),
        ];
        ui_kit::leading_row(ui, |ui| {
            if let Some(v) = ui_kit::dropdown(ui, "press", &app.cfg.click_action, &clicks, 190.0) {
                app.cfg.click_action = v;
                app.persist(false);
            }
            ui_kit::row_label(ui, app.word(MenuWord::OnPress));
        });
        let actions = [
            (Action::Paste, app.word(MenuWord::InputContent).to_owned()),
            (Action::Copy, app.word(MenuWord::CopyContent).to_owned()),
        ];
        ui_kit::leading_row(ui, |ui| {
            if let Some(v) = ui_kit::dropdown(ui, "enter", &app.cfg.enter_action, &actions, 190.0) {
                app.cfg.enter_action = v;
                app.cfg.double_click_action = v;
                app.persist(false);
            }
            ui_kit::row_label(ui, app.word(MenuWord::DoubleClickEnter));
        });
        let groups = group_options(app.lang);
        ui_kit::leading_row(ui, |ui| {
            if let Some(v) = ui_kit::dropdown(ui, "group", &app.cfg.default_tag, &groups, 190.0) {
                app.cfg.default_tag = v;
                app.persist(false);
            }
            ui_kit::row_label(ui, app.word(MenuWord::DefaultGroup));
        });
        check(ui, app, MenuWord::AutoClose, |c| &mut c.auto_hide, false);
        check(
            ui,
            app,
            MenuWord::HoverSwitch,
            |c| &mut c.hover_switch_group,
            false,
        );
        check(
            ui,
            app,
            MenuWord::PastePlain,
            |c| &mut c.paste_plain_text,
            false,
        );
        check(
            ui,
            app,
            MenuWord::TrimWhitespace,
            |c| &mut c.trim_whitespace,
            false,
        );
        check(
            ui,
            app,
            MenuWord::StripStyles,
            |c| &mut c.strip_styles,
            false,
        );
    });

    ui_kit::section_header(
        ui,
        Glyph::Clock,
        Color32::from_rgb(0x2F, 0xB5, 0xC8),
        app.word(MenuWord::HistoryLimit),
    );
    ui_kit::card(ui, |ui| {
        let disks = disk_options(app.cfg.disk_limit_mb, app.lang);
        ui_kit::leading_row(ui, |ui| {
            if let Some(v) = ui_kit::dropdown(ui, "disk", &app.cfg.disk_limit_mb, &disks, 190.0) {
                app.cfg.disk_limit_mb = v;
                app.persist(false);
            }
            ui_kit::row_label(ui, app.word(MenuWord::DiskLimit));
        });
        let stops = history_options(app.cfg.history_days, app.lang);
        ui_kit::form_row(ui, app.word(MenuWord::TimeLimit), |ui| {
            if let Some(v) = ui_kit::history_slider(ui, &stops, app.cfg.history_days) {
                app.cfg.history_days = v;
                app.persist(false);
            }
        });
    });

    ui_kit::section_header(
        ui,
        Glyph::Clipboard,
        Color32::from_rgb(0x3D, 0xB8, 0x7A),
        app.word(MenuWord::TransferTitle),
    );
    ui_kit::card(ui, |ui| {
        ui_kit::weak(ui, app.word(MenuWord::TransferHelp));
        let hint = app.word(MenuWord::TransferPathHint);
        ui.add(
            TextEdit::singleline(&mut app.transfer_path)
                .hint_text(hint)
                .desired_width(ui.available_width())
                .margin(vec2(8.0, 6.0)),
        );
        let enabled = !app.busy();
        ui.horizontal(|ui| {
            if ui_kit::pill_button(ui, app.word(MenuWord::ExportAction), enabled).clicked() {
                app.start_export(ui.ctx());
            }
            if ui_kit::pill_button(ui, app.word(MenuWord::ImportAction), enabled).clicked() {
                app.start_data_import(ui.ctx());
            }
        });
        if app.transfer_job.is_some() {
            let word = if app.transfer_exporting {
                MenuWord::Exporting
            } else {
                MenuWord::Importing
            };
            copyable(ui, app.word(word), ui_kit::TEXT_WEAK);
        }
        if let Some(note) = &app.transfer_note {
            let (text, color) = match note {
                TransferNote::Ok(text) => (text.as_str(), ui_kit::TEXT),
                TransferNote::Err(text) => (text.as_str(), ui_kit::ERROR),
            };
            copyable(ui, text, color);
        }
    });

    #[cfg(target_os = "macos")]
    ui_kit::section_header(
        ui,
        Glyph::Clipboard,
        Color32::from_rgb(0x2B, 0x9F, 0xE6),
        app.word(MenuWord::ImportFromIcopy),
    );
    #[cfg(target_os = "macos")]
    ui_kit::card(ui, |ui| {
        ui_kit::weak(ui, app.word(MenuWord::ImportHelp));
        let path_hint = app.word(MenuWord::ImportPathHint);
        let running = app.importing();
        ui.horizontal(|ui| {
            let button = 28.0;
            let gap = ui.spacing().item_spacing.x;
            // 先提交文本框，同一帧里改完路径再点导入才会用到新路径。
            // 找到的路径留在文本框里，选中后可以复制。
            ui.add(
                TextEdit::singleline(&mut app.import_path)
                    .hint_text(path_hint)
                    .desired_width((ui.available_width() - button - gap).max(40.0))
                    .margin(vec2(8.0, 6.0)),
            );
            if running {
                let (rect, _) = ui.allocate_exact_size(vec2(button, button), Sense::hover());
                ui.put(
                    rect,
                    egui::Spinner::new()
                        .size(16.0)
                        .color(ui_kit::TEXT_WEAK),
                );
            } else if ui_kit::import_button(ui, app.word(MenuWord::ImportAction), !app.busy())
                .clicked()
            {
                app.start_import(ui.ctx());
            }
        });
        if running {
            copyable(ui, app.word(MenuWord::Importing), ui_kit::TEXT_WEAK);
        }
        if let Some(note) = &app.import_note {
            let (text, color) = match note {
                ImportNote::Ok(text) => (text.as_str(), ui_kit::TEXT),
                ImportNote::Err(text) => (text.as_str(), ui_kit::ERROR),
            };
            copyable(ui, text, color);
        }
    });
}

/// 可选中的多行文字，方便把路径和报错复制出去。
fn copyable(ui: &mut egui::Ui, text: &str, color: Color32) {
    ui.add(
        egui::Label::new(RichText::new(text).color(color))
            .selectable(true)
            .wrap(),
    );
}

fn general_page(app: &mut SettingsApp, ui: &mut egui::Ui) {
    ui_kit::section_header(
        ui,
        Glyph::Display,
        Color32::from_rgb(0xF0, 0x48, 0x5A),
        app.word(MenuWord::StartupDisplay),
    );
    ui_kit::card(ui, |ui| {
        ui.horizontal(|ui| {
            check(
                ui,
                app,
                MenuWord::LaunchAtStartup,
                |c| &mut c.launch_at_startup,
                true,
            );
            ui_kit::weak(ui, app.word(MenuWord::LaunchHint));
        });
        check(
            ui,
            app,
            MenuWord::ShowMenuIcon,
            |c| &mut c.show_status_item,
            false,
        );
        check(
            ui,
            app,
            MenuWord::ConfirmDelete,
            |c| &mut c.confirm_delete,
            false,
        );
        let languages = [
            (Language::Auto, app.word(MenuWord::FollowSystem).to_owned()),
            (Language::Zh, "中文".to_owned()),
            (Language::En, "English".to_owned()),
        ];
        ui_kit::leading_row(ui, |ui| {
            if let Some(v) = ui_kit::dropdown(ui, "lang", &app.cfg.language, &languages, 190.0) {
                app.set_language(v);
            }
            ui_kit::row_label(ui, app.word(MenuWord::Language));
        });
    });

    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), 30.0),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            if ui_kit::pill_button(ui, app.word(MenuWord::Initialize), true).clicked() {
                app.confirm = Some(Confirm::Initialize);
            }
            if ui_kit::pill_button(ui, app.word(MenuWord::RestoreDefault), true).clicked() {
                app.confirm = Some(Confirm::Restore);
            }
        },
    );
}

fn blacklist_page(app: &mut SettingsApp, ui: &mut egui::Ui) {
    ui_kit::card(ui, |ui| {
        ui.label(
            RichText::new(app.word(MenuWord::BlacklistTitle))
                .size(14.0)
                .strong()
                .color(ui_kit::TEXT),
        );
        ui_kit::weak(ui, app.word(MenuWord::BlacklistHelp));

        // 列表区：圆角描边框，选中行用蓝色高亮。
        let height = 280.0;
        let (outer, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
        ui.painter().rect_stroke(
            outer,
            CornerRadius::same(10),
            Stroke::new(1.0, Color32::from_gray(0x48)),
            StrokeKind::Inside,
        );
        let mut list_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(outer.shrink(4.0))
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        ScrollArea::vertical()
            .id_salt("blacklist-rows")
            .auto_shrink([false, false])
            .show(&mut list_ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                for (i, name) in app.cfg.blacklist.iter().enumerate() {
                    let (row, resp) =
                        ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::click());
                    if app.blacklist_selected == Some(i) {
                        ui.painter()
                            .rect_filled(row, CornerRadius::same(6), ui_kit::CHECK_BLUE);
                    } else if resp.hovered() {
                        ui.painter().rect_filled(
                            row,
                            CornerRadius::same(6),
                            Color32::from_white_alpha(12),
                        );
                    }
                    ui.painter().text(
                        row.left_center() + vec2(10.0, 0.0),
                        egui::Align2::LEFT_CENTER,
                        name,
                        egui::FontId::proportional(14.0),
                        ui_kit::TEXT,
                    );
                    if resp.clicked() {
                        app.blacklist_selected = Some(i);
                    }
                }
            });

        ui.horizontal(|ui| {
            let input = ui.add(
                TextEdit::singleline(&mut app.blacklist_input)
                    .hint_text(app.lang.menu(MenuWord::AppNameHint))
                    .desired_width(240.0)
                    .margin(vec2(8.0, 6.0)),
            );
            let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let can_add = !app.blacklist_input.trim().is_empty();
            let add_clicked = ui_kit::pill_button(ui, "+", can_add).clicked();
            if can_add && (add_clicked || enter) {
                app.add_blacklist_entry();
            }
            if ui_kit::pill_button(ui, "−", app.blacklist_selected.is_some()).clicked() {
                app.remove_blacklist_entry();
            }
        });
    });
}

fn check(
    ui: &mut egui::Ui,
    app: &mut SettingsApp,
    word: MenuWord,
    field: impl Fn(&mut Config) -> &mut bool,
    launch: bool,
) {
    let label = app.lang.menu(word);
    let mut value = *field(&mut app.cfg);
    if ui_kit::check_box(ui, &mut value, label) {
        *field(&mut app.cfg) = value;
        app.persist(launch);
    }
}

fn suggested_archive() -> PathBuf {
    let dir = directories::UserDirs::new()
        .and_then(|dirs| dirs.download_dir().map(|p| p.to_path_buf()))
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    dir.join("cliptray.zip")
}

fn expand_tilde(path: &str) -> PathBuf {
    if path == "~"
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

fn group_options(lang: Lang) -> Vec<(String, String)> {
    let mut out = vec![("last".to_owned(), lang.menu(MenuWord::LastGroup).to_owned())];
    for tag in Tag::ORDER {
        out.push((tag.as_str().to_owned(), lang.tag(tag).to_owned()));
    }
    out
}

fn disk_options(current: u64, lang: Lang) -> Vec<(u64, String)> {
    let mut values: Vec<u64> = DISK_MB.to_vec();
    if !values.contains(&current) {
        values.push(current);
        values.sort_unstable();
    }
    values
        .into_iter()
        .map(|mb| (mb, disk_label(mb, lang)))
        .collect()
}

/// 滑块的刻度。当前值不在预设档位里时（手改配置文件）追加一档，免得滑块上看不到当前值。
fn history_options(current: u32, lang: Lang) -> Vec<(u32, String)> {
    let mut values: Vec<u32> = HISTORY.to_vec();
    if !values.contains(&current) {
        let at = values.iter().position(|&d| d == 0).unwrap_or(values.len());
        values.insert(at, current);
    }
    values
        .into_iter()
        .map(|days| (days, history_label(days, lang)))
        .collect()
}

/// 添加一个应用名：去掉首尾空白，忽略空串和不分大小写的重复。返回是否真的加入了。
pub fn push_blacklist(list: &mut Vec<String>, name: &str) -> bool {
    let name = name.trim();
    if name.is_empty() || list.iter().any(|n| n.eq_ignore_ascii_case(name)) {
        return false;
    }
    list.push(name.to_owned());
    true
}

pub fn history_label(days: u32, lang: Lang) -> String {
    let word = match days {
        0 => MenuWord::Unlimited,
        1 => MenuWord::Day,
        7 => MenuWord::Week,
        30 => MenuWord::Month,
        90 => MenuWord::Quarter,
        180 => MenuWord::HalfYear,
        365 => MenuWord::Year,
        _ => return format!("{days}"),
    };
    lang.menu(word).to_owned()
}

pub fn disk_label(mb: u64, lang: Lang) -> String {
    match mb {
        0 => lang.menu(MenuWord::Unlimited).to_owned(),
        100 => "100MB".into(),
        512 => "512MB".into(),
        1024 => "1GB".into(),
        2048 => "2GB".into(),
        5120 => "5GB".into(),
        other => format!("{other}MB"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blacklist_trims_and_ignores_blanks_and_duplicates() {
        let mut list = vec!["KeePassXC".to_owned()];
        assert!(push_blacklist(&mut list, "  1Password "));
        assert!(!push_blacklist(&mut list, "   "));
        assert!(!push_blacklist(&mut list, "keepassxc"));
        assert_eq!(list, vec!["KeePassXC".to_owned(), "1Password".to_owned()]);
    }

    #[test]
    fn disk_label_matches_the_observed_one_gigabyte() {
        assert_eq!(disk_label(1024, Lang::En), "1GB");
        assert_eq!(disk_label(0, Lang::Zh), "无限制");
    }

    #[test]
    fn history_stops_end_with_unlimited_like_icopy() {
        assert_eq!(HISTORY, &[1, 7, 30, 90, 180, 365, 0]);
        assert_eq!(DISK_MB[3], 1024);
        let stops = history_options(7, Lang::En);
        assert_eq!(stops.first().unwrap().1, "Day");
        assert_eq!(stops.last().unwrap().1, "Unlimited");
        assert_eq!(stops[1].1, "Week");
    }

    #[test]
    fn unusual_history_value_gets_its_own_stop_before_unlimited() {
        let stops = history_options(14, Lang::En);
        assert_eq!(stops.len(), HISTORY.len() + 1);
        assert_eq!(stops[stops.len() - 2].0, 14);
        assert_eq!(stops.last().unwrap().0, 0);
    }
}
