//! 常驻守护进程。
//!
//! 单线程拥有剪切板、历史库和监控状态；热键线程、IPC 线程只把事件送进同一个通道。
//! 选择面板是独立的子进程：Linux 的剪切板内容归写入它的进程所有，进程退出内容就没了，
//! 所以“把选中的条目写进剪切板”必须由常驻的守护进程来做，面板只负责返回选择。
//! 面板进程要么每次打开现起（`resident_panel = false`），要么常驻并隐藏、需要时发命令显示
//! （默认于 macOS：省掉每次创建窗口与 GL 上下文的 200ms 以上）。

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as Process, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::appicon::IconCache;
use crate::clipboard::{ClipboardBackend, SystemClipboard};
use crate::config::{Action, Config, Paths};
use crate::hotkey::HotkeySpec;
use crate::i18n::{Lang, MenuWord};
use crate::ipc::{self, Command, PanelCommand, PanelReply, Pick, Request};
use crate::monitor::{
    ActiveApp, Captured, Monitor, SkipReason, apply_outgoing_filters, item_to_content,
};
use crate::platform::{self, MenuAction, StatusIcon, TrayControl, TrayIo, TrayLabels};
use crate::store::{Store, now_secs};

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

type PasteFn = Box<dyn FnMut(&HotkeySpec) -> Result<()>>;

/// 守护进程的状态与对剪切板 / 历史库的操作，不含线程与子进程，便于单测。
pub struct Core<B: ClipboardBackend> {
    pub cfg: Config,
    pub store: Store,
    pub backend: B,
    pub monitor: Monitor,
    pub app: Box<dyn ActiveApp>,
    pub icons: IconCache,
    paste: PasteFn,
}

impl<B: ClipboardBackend> Core<B> {
    pub fn new(
        cfg: Config,
        store: Store,
        backend: B,
        app: Box<dyn ActiveApp>,
        paste: PasteFn,
    ) -> Self {
        Core {
            cfg,
            store,
            backend,
            monitor: Monitor::new(),
            app,
            icons: IconCache::disabled(),
            paste,
        }
    }

    pub fn tick(&mut self, now: f64) {
        match self.monitor.poll(
            &mut self.backend,
            &mut self.app,
            &mut self.store,
            &self.cfg,
            now,
        ) {
            Ok(Captured::Stored(o)) => {
                eprintln!("已记录 #{}", o.id());
                if let Ok(Some(app)) = self.store.get(o.id()).map(|i| i.and_then(|i| i.source_app))
                {
                    self.icons.ensure(&app);
                }
            }
            Ok(Captured::Skipped(SkipReason::Blacklisted)) => {
                eprintln!("来源应用在黑名单中，已忽略")
            }
            Ok(_) => {}
            // 剪切板偶尔被其他程序独占，下个周期会重试，不值得退出。
            Err(e) => eprintln!("读取剪切板失败: {e:#}"),
        }
    }

    pub fn maintenance(&mut self, now: f64) {
        if let Some(cutoff) = self.cfg.cutoff(now) {
            match self.store.purge_before(cutoff) {
                Ok(n) if n > 0 => eprintln!("清理了 {n} 条过期历史"),
                Ok(_) => {}
                Err(e) => eprintln!("清理过期历史失败: {e:#}"),
            }
        }
        if self.cfg.disk_limit_mb > 0 {
            match self
                .store
                .enforce_disk_limit(self.cfg.disk_limit_mb * 1024 * 1024)
            {
                Ok(n) if n > 0 => eprintln!("磁盘占用超限，删除了 {n} 张旧图片"),
                Ok(_) => {}
                Err(e) => eprintln!("执行磁盘限制失败: {e:#}"),
            }
        }
    }

    /// 把用户选中的条目写进系统剪切板；动作为粘贴时再发送粘贴按键。
    pub fn apply_pick(&mut self, pick: &Pick, now: f64) -> Result<()> {
        let item = self
            .store
            .get(pick.id)?
            .with_context(|| format!("条目 #{} 已不存在", pick.id))?;
        let content = apply_outgoing_filters(
            &self.cfg,
            item_to_content(&item, &self.store, pick.plain, pick.transform)?,
        );
        self.backend.write(&content).context("写入剪切板失败")?;
        // 监控和写入在同一个线程上，写完再登记即可。
        self.monitor.note_self_write(&mut self.backend, &content);
        self.store.touch(item.id, now)?;
        if pick.action == Action::Paste {
            std::thread::sleep(Duration::from_millis(self.cfg.paste_delay_ms));
            let key = self.cfg.paste_key_spec()?;
            (self.paste)(&key).context("模拟粘贴失败，内容已在剪切板中，可手动粘贴")?;
        }
        Ok(())
    }
}

enum Event {
    Hotkey,
    Menu(MenuAction),
    Ipc(Request),
    /// 常驻面板在 stdout 上写了一行。
    PickerReply {
        generation: u64,
        line: String,
    },
    /// 面板进程的输出结束了（进程退出）。非常驻面板的全部输出在 `output` 里。
    PickerDone {
        generation: u64,
        output: String,
    },
}

struct SettingsProc {
    child: Child,
}

/// 必须在主线程调用：macOS 的全局热键要由主线程分发事件，守护进程的工作循环这时跑在工作线程上。
pub fn run(cfg: Config, paths: Paths, config_override: Option<PathBuf>) -> Result<()> {
    let listener = ipc::bind(&paths.socket)?;
    let socket_path = paths.socket.clone();
    let hotkey = cfg.hotkey_spec()?;
    let show_status = cfg.show_status_item;
    let labels = tray_labels(&cfg);
    let (hk_tx, hk_rx) = channel::<()>();
    let (menu_tx, menu_rx) = channel::<MenuAction>();
    let (ctl_tx, ctl_rx) = channel::<TrayControl>();
    let status = StatusIcon {
        io: TrayIo {
            actions: menu_tx,
            control: ctl_rx,
        },
        labels,
        visible: show_status,
    };
    let result = platform::run_session(&hotkey, hk_tx, Some(status), move |registered| {
        run_inner(
            cfg,
            &paths,
            config_override,
            listener,
            Host {
                hotkey_registered: registered,
                hotkey_rx: hk_rx,
                menu_rx,
                tray_tx: ctl_tx,
            },
        )
    });
    let _ = std::fs::remove_file(&socket_path);
    result
}

/// 工作循环与主线程上的平台部分（热键、托盘）之间的连接。
struct Host {
    hotkey_registered: Result<()>,
    hotkey_rx: Receiver<()>,
    menu_rx: Receiver<MenuAction>,
    tray_tx: Sender<TrayControl>,
}

fn run_inner(
    cfg: Config,
    paths: &Paths,
    config_override: Option<PathBuf>,
    listener: std::os::unix::net::UnixListener,
    host: Host,
) -> Result<()> {
    let store = Store::open(&paths.data_dir)?;
    let backend = SystemClipboard::new().context("无法访问系统剪切板")?;
    let hotkey = cfg.hotkey.clone();

    let mut core = Core::new(
        cfg,
        store,
        backend,
        platform::active_app(),
        Box::new(platform::send_paste),
    );
    core.icons = IconCache::new(&paths.data_dir);
    core.monitor.prime(&mut core.backend);
    core.maintenance(now_secs());

    let (tx, rx) = channel::<Event>();

    let (ipc_tx, ipc_rx) = channel::<Request>();
    ipc::serve(listener, ipc_tx);
    bridge(ipc_rx, tx.clone(), Event::Ipc);
    bridge(host.menu_rx, tx.clone(), Event::Menu);

    // 不管启动时有没有注册成功都接上：之后在设置里换热键可能才注册成功。
    bridge(host.hotkey_rx, tx.clone(), |()| Event::Hotkey);
    match host.hotkey_registered {
        Ok(()) => {
            eprintln!("全局热键已注册: {hotkey}");
        }
        Err(e) => {
            eprintln!("未能注册全局热键 {hotkey}: {e:#}\n  仍可用 `cliptray toggle` 唤出面板。")
        }
    }

    install_signal_handlers();
    eprintln!(
        "Cliptray 守护进程已启动，数据目录: {}",
        paths.data_dir.display()
    );
    // 点击历史后自动粘贴要靠「辅助功能」授权；没有的话在启动时就提醒，别等到第一次粘贴失败。
    if !platform::accessibility_trusted() {
        if platform::repair_accessibility() {
            eprintln!("「辅助功能」授权无效（可能是升级留下的旧条目），已清除并重新请求授权");
        } else {
            eprintln!("还没有「辅助功能」授权，自动粘贴不会生效；正在请求授权");
        }
    }

    let exe = std::env::current_exe().context("无法确定自身路径")?;
    let mut panel = Panel::new(exe.clone(), config_override.clone(), tx.clone());
    panel.resident = core.cfg.resident_panel;
    panel.prewarm();
    let mut settings: Option<SettingsProc> = None;
    let mut last_tick = Instant::now();
    let mut last_maintenance = Instant::now();

    while !SHUTDOWN.load(Ordering::SeqCst) {
        // 面板没打开时持续记下前台应用。点菜单栏会先激活 Cliptray，那时再记就已经晚了。
        if !panel.is_open() {
            platform::note_paste_target();
        }
        // 每轮重新取，重新加载配置后立即生效。
        let poll = Duration::from_millis(core.cfg.poll_interval_ms);
        let wait = poll.saturating_sub(last_tick.elapsed());
        match rx.recv_timeout(wait) {
            Ok(Event::Hotkey) => panel.toggle(),
            Ok(Event::Menu(action)) => match action {
                MenuAction::About => platform::show_about(),
                MenuAction::Toggle => panel.toggle(),
                MenuAction::Settings => {
                    open_settings(&mut settings, &exe, config_override.as_deref())
                }
                MenuAction::Quit => SHUTDOWN.store(true, Ordering::SeqCst),
            },
            Ok(Event::Ipc((cmd, reply))) => {
                let text = match cmd {
                    Command::Toggle => {
                        panel.toggle();
                        "ok".to_owned()
                    }
                    Command::Show => {
                        panel.show();
                        "ok".to_owned()
                    }
                    Command::Hide => {
                        panel.hide();
                        "ok".to_owned()
                    }
                    Command::Status => format!(
                        "running hotkey={} items={} picker={}",
                        core.cfg.hotkey,
                        core.store.count().unwrap_or(-1),
                        if panel.is_open() { "open" } else { "closed" }
                    ),
                    Command::Quit => {
                        SHUTDOWN.store(true, Ordering::SeqCst);
                        "ok".to_owned()
                    }
                    Command::Settings => {
                        open_settings(&mut settings, &exe, config_override.as_deref());
                        "ok".to_owned()
                    }
                    Command::Reload => {
                        let before = core.cfg.clone();
                        let text =
                            reload(&mut core, paths, &host.tray_tx, cfg!(target_os = "linux"));
                        // 面板进程读的是启动时的配置；配置变了就让它按新配置重启。
                        if core.cfg != before {
                            panel.restart(core.cfg.resident_panel);
                        }
                        text
                    }
                };
                let _ = reply.send(text);
            }
            Ok(Event::PickerReply { generation, line }) => {
                if let Some(pick) = panel.on_reply(generation, &line) {
                    apply(&mut core, &pick);
                }
            }
            Ok(Event::PickerDone { generation, output }) => {
                if let Some(pick) = panel.on_exit(generation, &output) {
                    apply(&mut core, &pick);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if last_tick.elapsed() >= poll {
            last_tick = Instant::now();
            core.tick(now_secs());
        }
        reap_settings(&mut settings);
        if last_maintenance.elapsed() >= Duration::from_secs(600) {
            last_maintenance = Instant::now();
            core.maintenance(now_secs());
        }
    }

    panel.shutdown();
    close_settings(&mut settings);
    eprintln!("Cliptray 守护进程已退出");
    Ok(())
}

fn bridge<T: Send + 'static>(
    rx: Receiver<T>,
    tx: Sender<Event>,
    wrap: impl Fn(T) -> Event + Send + 'static,
) {
    std::thread::spawn(move || {
        for v in rx {
            if tx.send(wrap(v)).is_err() {
                break;
            }
        }
    });
}

fn apply(core: &mut Core<impl ClipboardBackend>, pick: &Pick) {
    if let Err(e) = core.apply_pick(pick, now_secs()) {
        eprintln!("{e:#}");
    }
}

/// 常驻面板的显示会话账本：只认“当前这一次显示”的回复。
///
/// 回复晚到、重复，或属于已被守护进程隐藏掉的那一次，都要丢掉，
/// 否则上一次的选择会在下一次打开时被当成新的粘贴。
#[derive(Default)]
struct Sessions {
    current: u64,
    shown: bool,
}

impl Sessions {
    /// 开始新的一次显示，返回它的会话号。
    fn start(&mut self) -> u64 {
        self.current += 1;
        self.shown = true;
        self.current
    }

    /// 结束当前显示；返回之前是否在显示。
    fn stop(&mut self) -> bool {
        std::mem::replace(&mut self.shown, false)
    }

    /// 面板回报一次显示结束：属于当前会话才有效，并结束这次显示。
    fn accept(&mut self, reply: PanelReply) -> Option<Pick> {
        if self.shown && reply.session == self.current {
            self.shown = false;
            reply.pick
        } else {
            None
        }
    }
}

struct PickerProc {
    child: Child,
    /// 仅常驻面板有：写命令用。
    stdin: Option<ChildStdin>,
}

/// 选择面板子进程的管理。
struct Panel {
    exe: PathBuf,
    config: Option<PathBuf>,
    tx: Sender<Event>,
    /// 面板是否常驻（`resident_panel`）。
    resident: bool,
    proc: Option<PickerProc>,
    /// 递增的进程代：被换掉的旧进程晚到的输出据此丢弃。
    generation: u64,
    sessions: Sessions,
}

impl Panel {
    fn new(exe: PathBuf, config: Option<PathBuf>, tx: Sender<Event>) -> Self {
        Panel {
            exe,
            config,
            tx,
            resident: false,
            proc: None,
            generation: 0,
            sessions: Sessions::default(),
        }
    }

    fn is_open(&self) -> bool {
        if self.resident {
            self.sessions.shown
        } else {
            self.proc.is_some()
        }
    }

    fn toggle(&mut self) {
        if self.is_open() {
            self.hide();
        } else {
            self.show();
        }
    }

    /// 常驻模式下提前把面板进程起好（此时窗口是隐藏的），第一次按热键就不用再等它启动。
    fn prewarm(&mut self) {
        if self.resident && self.proc.is_none() {
            self.spawn();
        }
    }

    fn show(&mut self) {
        if !self.resident {
            if self.proc.is_none() {
                platform::note_paste_target();
                self.spawn();
            }
            return;
        }
        if self.sessions.shown {
            return;
        }
        // 面板接下来会变成前台。先记下现在的应用，粘贴时才能确认 ⌘V 送给它。
        platform::note_paste_target();
        // 常驻进程可能已经没了（被杀、崩溃）：丢掉重起，最多试两次。
        for _ in 0..2 {
            if self.proc.is_none() && !self.spawn() {
                return;
            }
            let session = self.sessions.start();
            if self.send(PanelCommand::Show {
                session,
                target_pid: platform::paste_target(),
            }) {
                return;
            }
            self.sessions.stop();
            self.drop_proc();
        }
    }

    fn hide(&mut self) {
        if self.resident {
            if self.sessions.stop() {
                self.send(PanelCommand::Hide);
            }
        } else {
            self.drop_proc();
        }
    }

    /// 面板读的是启动时的配置；配置变了就按新配置重启（可能同时切换常驻 / 非常驻）。
    fn restart(&mut self, resident: bool) {
        self.drop_proc();
        self.sessions.stop();
        self.resident = resident;
        self.prewarm();
    }

    fn shutdown(&mut self) {
        self.drop_proc();
    }

    /// 常驻面板写回一行；返回需要执行的选择。
    fn on_reply(&mut self, generation: u64, line: &str) -> Option<Pick> {
        if generation != self.generation || self.proc.is_none() {
            return None;
        }
        let Some(reply) = PanelReply::parse(line) else {
            eprintln!("面板返回了无法解析的内容: {line:?}");
            return None;
        };
        self.sessions.accept(reply)
    }

    /// 面板进程的输出结束了。非常驻面板的输出就是选择结果；常驻面板的退出则记下来，下次显示时重起。
    fn on_exit(&mut self, generation: u64, output: &str) -> Option<Pick> {
        if generation != self.generation {
            return None;
        }
        let mut proc = self.proc.take()?;
        let _ = proc.child.wait();
        if self.resident {
            self.sessions.stop();
            eprintln!("常驻面板进程已退出，下次唤出时会重新启动");
            return None;
        }
        match serde_json::from_str::<Pick>(output.trim()) {
            Ok(pick) => Some(pick),
            Err(_) if output.trim().is_empty() => None,
            Err(e) => {
                eprintln!("面板返回了无法解析的内容: {e}");
                None
            }
        }
    }

    fn send(&mut self, cmd: PanelCommand) -> bool {
        let Some(stdin) = self.proc.as_mut().and_then(|p| p.stdin.as_mut()) else {
            return false;
        };
        writeln!(stdin, "{}", cmd.to_line())
            .and_then(|()| stdin.flush())
            .is_ok()
    }

    fn drop_proc(&mut self) {
        if let Some(mut p) = self.proc.take() {
            let _ = p.child.kill();
            let _ = p.child.wait();
        }
    }

    fn spawn(&mut self) -> bool {
        let mut cmd = Process::new(&self.exe);
        if let Some(c) = &self.config {
            cmd.arg("--config").arg(c);
        }
        cmd.arg("pick").stdout(Stdio::piped());
        if self.resident {
            cmd.arg("--resident").stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        platform::prefer_x11_window(&mut cmd);
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                eprintln!("启动选择面板失败: {e}");
                return false;
            }
        };
        self.generation += 1;
        let generation = self.generation;
        if let Some(out) = child.stdout.take() {
            let tx = self.tx.clone();
            let resident = self.resident;
            std::thread::spawn(move || {
                if resident {
                    for line in BufReader::new(out).lines().map_while(|l| l.ok()) {
                        if tx.send(Event::PickerReply { generation, line }).is_err() {
                            return;
                        }
                    }
                    let _ = tx.send(Event::PickerDone {
                        generation,
                        output: String::new(),
                    });
                } else {
                    let mut output = String::new();
                    let _ = { out }.read_to_string(&mut output);
                    let _ = tx.send(Event::PickerDone { generation, output });
                }
            });
        }
        self.proc = Some(PickerProc {
            stdin: child.stdin.take(),
            child,
        });
        true
    }
}

fn open_settings(slot: &mut Option<SettingsProc>, exe: &Path, cfg: Option<&Path>) {
    // 窗口还开着就把它叫到前面。以前这里直接 return，进程没退时再点一次什么都不会出现。
    if let Some(proc) = slot.as_mut()
        && proc.child.try_wait().ok().flatten().is_none()
    {
        let pid = proc.child.id();
        // 设置进程在 SIGUSR1 里把自己显示并聚焦。信号在它装上处理函数之前是挡住的，不会把进程杀掉。
        let _ = unsafe { libc::kill(pid as i32, libc::SIGUSR1) };
        platform::raise_process(pid);
        return;
    }
    *slot = None;
    // 子进程继承这个线程的信号掩码。先挡住 SIGUSR1，等设置进程装好处理函数再放开。
    let _block_raise = BlockRaiseSignal::new();
    let mut cmd = Process::new(exe);
    if let Some(c) = cfg {
        cmd.arg("--config").arg(c);
    }
    cmd.arg("settings")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    match cmd.spawn() {
        Ok(child) => *slot = Some(SettingsProc { child }),
        Err(e) => eprintln!("打开设置窗口失败: {e}"),
    }
}

/// 在当前线程挡住 `SIGUSR1`，离开作用域时恢复。只包住 `spawn`，好让子进程继承挡住的状态。
struct BlockRaiseSignal;

impl BlockRaiseSignal {
    fn new() -> Self {
        unsafe {
            let mut set = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGUSR1);
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        }
        BlockRaiseSignal
    }
}

impl Drop for BlockRaiseSignal {
    fn drop(&mut self) {
        unsafe {
            let mut set = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGUSR1);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        }
    }
}

fn reap_settings(slot: &mut Option<SettingsProc>) {
    if let Some(proc) = slot
        && proc.child.try_wait().ok().flatten().is_some()
    {
        *slot = None;
    }
}

fn close_settings(slot: &mut Option<SettingsProc>) {
    if let Some(mut proc) = slot.take() {
        let _ = proc.child.kill();
        let _ = proc.child.wait();
    }
}

/// `live_hotkey` 为假时（macOS）新热键留在配置文件里，下次启动生效；这次运行仍用旧的。
fn reload(
    core: &mut Core<impl ClipboardBackend>,
    paths: &Paths,
    tray_tx: &Sender<TrayControl>,
    live_hotkey: bool,
) -> String {
    match Config::load(&paths.config_file) {
        Ok(mut new) => {
            // 热键有变就当场换。新热键注册不上时留着旧的，并把原因回复给设置窗口。
            let mut reply = "ok".to_owned();
            if !live_hotkey {
                new.hotkey = core.cfg.hotkey.clone();
            } else if new.hotkey != core.cfg.hotkey {
                let rebound = new
                    .hotkey_spec()
                    .and_then(|spec| platform::rebind_hotkey(&spec));
                match rebound {
                    Ok(()) => eprintln!("快捷键已改为 {}", new.hotkey),
                    Err(e) => {
                        eprintln!(
                            "快捷键 {} 没能生效，仍使用 {}: {e:#}",
                            new.hotkey, core.cfg.hotkey
                        );
                        reply = format!("error: {e:#}");
                        new.hotkey = core.cfg.hotkey.clone();
                    }
                }
            }
            let visible = new.show_status_item;
            let labels = tray_labels(&new);
            core.cfg = new;
            let _ = tray_tx.send(TrayControl::Relabel(labels));
            let _ = tray_tx.send(TrayControl::Visible(visible));
            reply
        }
        Err(e) => format!("error: {e:#}"),
    }
}

fn tray_labels(cfg: &Config) -> TrayLabels {
    let have_cjk = cfg!(target_os = "macos") || crate::picker::find_cjk_font().is_some();
    let lang = Lang::resolve(cfg.language, platform::ui_language().as_deref(), have_cjk);
    TrayLabels {
        about: lang.menu(MenuWord::About).to_owned(),
        setting: lang.menu(MenuWord::Setting).to_owned(),
        clipboard: lang.menu(MenuWord::Clipboard).to_owned(),
        quit: lang.menu(MenuWord::Quit).to_owned(),
    }
}

fn install_signal_handlers() {
    // SAFETY: handler 只写一个原子变量，是 async-signal-safe 的。
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;
    use crate::clipboard::ClipContent;
    use crate::clipboard::testing::MemoryClipboard;
    use crate::model::{Item, Transform};
    use crate::monitor::NoActiveApp;

    fn reply(session: u64, id: Option<i64>) -> PanelReply {
        PanelReply {
            session,
            pick: id.map(|id| Pick {
                id,
                action: Action::Paste,
                plain: false,
                transform: Transform::None,
            }),
        }
    }

    #[test]
    fn sessions_accept_only_the_current_shown_session() {
        let mut s = Sessions::default();
        // 没显示过就来的回复一律丢弃。
        assert!(s.accept(reply(1, Some(7))).is_none());

        let n = s.start();
        assert!(s.shown);
        assert_eq!(s.accept(reply(n, Some(7))).map(|p| p.id), Some(7));
        assert!(!s.shown, "一次显示只认一次回复");
        assert!(
            s.accept(reply(n, Some(7))).is_none(),
            "重复的回复不能再粘贴一次"
        );
    }

    #[test]
    fn sessions_drop_replies_from_a_session_that_was_hidden_by_the_daemon() {
        let mut s = Sessions::default();
        let first = s.start();
        assert!(s.stop(), "stop 返回之前是否在显示");
        assert!(!s.stop());
        // 守护进程隐藏后马上又显示了一次；面板对上一次的回复晚到。
        let second = s.start();
        assert_ne!(first, second);
        assert!(s.accept(reply(first, Some(1))).is_none());
        assert!(s.shown, "过期的回复不能结束新的一次显示");
        // 取消的回复同样结束这一次显示，但没有选择可执行。
        assert!(s.accept(reply(second, None)).is_none());
        assert!(!s.shown);
    }

    fn core(paste_log: Rc<RefCell<Vec<String>>>) -> (tempfile::TempDir, Core<MemoryClipboard>) {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let cfg = Config {
            paste_delay_ms: 0,
            paste_key: "ctrl+v".into(),
            ..Config::default()
        };
        let c = Core::new(
            cfg,
            store,
            MemoryClipboard::default(),
            Box::new(NoActiveApp),
            Box::new(move |k| {
                paste_log.borrow_mut().push(k.to_string());
                Ok(())
            }),
        );
        (d, c)
    }

    #[test]
    fn paste_pick_writes_clipboard_bumps_item_and_sends_paste_key() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let (_d, mut c) = core(log.clone());
        let a = c
            .store
            .insert(&Item::text("a".into(), None, None, 1.0))
            .unwrap()
            .id();
        c.store
            .insert(&Item::text("b".into(), None, None, 2.0))
            .unwrap();

        c.apply_pick(
            &Pick {
                id: a,
                action: Action::Paste,
                plain: false,
                transform: Transform::None,
            },
            10.0,
        )
        .unwrap();

        assert_eq!(
            c.backend.content,
            Some(ClipContent::Text {
                text: "a".into(),
                html: None
            })
        );
        assert_eq!(c.store.latest().unwrap().unwrap().id, a);
        assert_eq!(*log.borrow(), ["ctrl+v"]);
    }

    #[test]
    fn copy_pick_does_not_send_paste_key() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let (_d, mut c) = core(log.clone());
        let a = c
            .store
            .insert(&Item::text("a".into(), None, None, 1.0))
            .unwrap()
            .id();
        c.apply_pick(
            &Pick {
                id: a,
                action: Action::Copy,
                plain: false,
                transform: Transform::None,
            },
            2.0,
        )
        .unwrap();
        assert!(log.borrow().is_empty());
        assert!(c.backend.content.is_some());
    }

    #[test]
    fn picked_content_is_not_recorded_again_by_the_monitor() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let (_d, mut c) = core(log);
        let a = c
            .store
            .insert(&Item::text("a".into(), Some("<b>a</b>".into()), None, 1.0))
            .unwrap()
            .id();
        c.apply_pick(
            &Pick {
                id: a,
                action: Action::Copy,
                plain: true,
                transform: Transform::None,
            },
            2.0,
        )
        .unwrap();
        c.tick(3.0);
        // 纯文本写回后没有新增“a（纯文本）”这一条。
        assert_eq!(c.store.count().unwrap(), 1);
    }

    #[test]
    fn copying_picked_content_again_later_moves_it_to_top() {
        let (_d, mut c) = core(Rc::new(RefCell::new(Vec::new())));
        let a = c
            .store
            .insert(&Item::text("a".into(), None, None, 1.0))
            .unwrap()
            .id();
        let pick = Pick {
            id: a,
            action: Action::Copy,
            plain: false,
            transform: Transform::None,
        };
        c.apply_pick(&pick, 2.0).unwrap();
        c.tick(3.0);
        for (text, now) in [("b", 4.0), ("a", 5.0)] {
            c.backend.content = Some(ClipContent::Text {
                text: text.into(),
                html: None,
            });
            c.tick(now);
        }
        assert_eq!(c.store.latest().unwrap().unwrap().id, a);
    }

    /// 像 macOS 上的 arboard 一样，写入时给 HTML 包一层外壳。
    #[derive(Default)]
    struct WrappingClipboard(MemoryClipboard);

    impl ClipboardBackend for WrappingClipboard {
        fn read(&mut self) -> Result<ClipContent> {
            self.0.read()
        }

        fn write(&mut self, content: &ClipContent) -> Result<()> {
            let mut content = content.clone();
            if let ClipContent::Text {
                html: Some(html), ..
            } = &mut content
            {
                *html = format!("<html><body>{html}</body></html>");
            }
            self.0.write(&content)
        }
    }

    #[test]
    fn content_rewritten_by_the_system_clipboard_is_not_recorded_again() {
        let d = tempfile::tempdir().unwrap();
        let mut c = Core::new(
            Config::default(),
            Store::open(d.path()).unwrap(),
            WrappingClipboard::default(),
            Box::new(NoActiveApp),
            Box::new(|_| Ok(())),
        );
        let id = c
            .store
            .insert(&Item::text("a".into(), Some("<b>a</b>".into()), None, 1.0))
            .unwrap()
            .id();
        let pick = Pick {
            id,
            action: Action::Copy,
            plain: false,
            transform: Transform::None,
        };
        c.apply_pick(&pick, 2.0).unwrap();
        c.tick(3.0);
        assert_eq!(c.store.count().unwrap(), 1);
    }

    #[test]
    fn plain_pick_drops_html() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let (_d, mut c) = core(log);
        let a = c
            .store
            .insert(&Item::text("a".into(), Some("<b>a</b>".into()), None, 1.0))
            .unwrap()
            .id();
        c.apply_pick(
            &Pick {
                id: a,
                action: Action::Copy,
                plain: true,
                transform: Transform::None,
            },
            2.0,
        )
        .unwrap();
        assert_eq!(
            c.backend.content,
            Some(ClipContent::Text {
                text: "a".into(),
                html: None
            })
        );
    }

    #[test]
    fn transform_rewrites_text_and_is_not_recorded_again() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let (_d, mut c) = core(log);
        let a = c
            .store
            .insert(&Item::text(
                "a b\nc".into(),
                Some("<p>a b</p>".into()),
                None,
                1.0,
            ))
            .unwrap()
            .id();
        let pick = Pick {
            id: a,
            action: Action::Copy,
            plain: false,
            transform: Transform::StripWhitespace,
        };
        c.apply_pick(&pick, 2.0).unwrap();
        assert_eq!(
            c.backend.content,
            Some(ClipContent::Text {
                text: "abc".into(),
                html: None
            })
        );
        c.tick(3.0);
        assert_eq!(c.store.count().unwrap(), 1);
    }

    #[test]
    fn missing_item_is_an_error_and_leaves_clipboard_alone() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let (_d, mut c) = core(log.clone());
        let err = c
            .apply_pick(
                &Pick {
                    id: 999,
                    action: Action::Paste,
                    plain: false,
                    transform: Transform::None,
                },
                1.0,
            )
            .unwrap_err();
        assert!(format!("{err:#}").contains("#999"));
        assert!(c.backend.writes.is_empty());
        assert!(log.borrow().is_empty());
    }

    #[test]
    fn paste_failure_is_reported_but_content_stays_on_clipboard() {
        let d = tempfile::tempdir().unwrap();
        let mut store = Store::open(d.path()).unwrap();
        let id = store
            .insert(&Item::text("a".into(), None, None, 1.0))
            .unwrap()
            .id();
        let cfg = Config {
            paste_delay_ms: 0,
            ..Config::default()
        };
        let mut c = Core::new(
            cfg,
            store,
            MemoryClipboard::default(),
            Box::new(NoActiveApp),
            Box::new(|_| anyhow::bail!("no xtest")),
        );
        let err = c
            .apply_pick(
                &Pick {
                    id,
                    action: Action::Paste,
                    plain: false,
                    transform: Transform::None,
                },
                2.0,
            )
            .unwrap_err();
        assert!(format!("{err:#}").contains("no xtest"));
        assert!(c.backend.content.is_some());
    }

    #[test]
    fn hotkey_change_that_needs_a_restart_is_accepted_and_keeps_the_old_one_running() {
        let (d, mut c) = core(Rc::new(RefCell::new(Vec::new())));
        let paths = Paths {
            config_file: d.path().join("config.toml"),
            data_dir: d.path().to_owned(),
            socket: d.path().join("s.sock"),
        };
        let old = c.cfg.hotkey.clone();
        let new = Config {
            hotkey: "ctrl+alt+k".into(),
            history_days: 7,
            ..c.cfg.clone()
        };
        new.save(&paths.config_file).unwrap();
        let (tx, _rx) = channel();

        assert_eq!(reload(&mut c, &paths, &tx, false), "ok");
        assert_eq!(c.cfg.hotkey, old);
        assert_eq!(c.cfg.history_days, 7, "其余配置照常生效");
    }

    #[test]
    fn maintenance_applies_retention() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let (_d, mut c) = core(log);
        c.cfg.history_days = 1;
        c.store
            .insert(&Item::text("old".into(), None, None, 0.0))
            .unwrap();
        c.store
            .insert(&Item::text("new".into(), None, None, 200_000.0))
            .unwrap();
        c.maintenance(200_000.0);
        assert_eq!(c.store.count().unwrap(), 1);
    }
}
