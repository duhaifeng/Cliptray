use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use cliptray::config::{Config, Paths};
use cliptray::ipc::{self, Command};
use cliptray::model::Tag;
use cliptray::store::{Query, Store};
use cliptray::{daemon, i18n, picker, platform};

#[derive(Parser)]
#[command(
    name = "cliptray",
    version,
    about = "把 macOS 上 iCopy 的剪切板历史功能复刻到 Linux"
)]
struct Cli {
    /// 配置文件路径，默认 ~/.config/cliptray/config.toml
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 启动常驻守护进程：监控剪切板、注册全局热键
    Daemon,
    /// 直接打开历史面板，把选择以 JSON 打印到标准输出（守护进程内部使用）
    Pick {
        /// 常驻模式：窗口先隐藏，按标准输入里的命令显示（守护进程内部使用）
        #[arg(long)]
        resident: bool,
    },
    /// 唤出 / 关闭面板（Wayland 下请把桌面环境的快捷键绑定到它）
    Toggle,
    /// 唤出面板
    Show,
    /// 关闭面板
    Hide,
    /// 查看守护进程状态
    Status,
    /// 让守护进程退出
    Quit,
    /// 打开设置窗口（守护进程负责只开一个）
    Settings,
    /// 在终端列出历史
    List {
        /// all / text / image / file / favorite
        #[arg(long, default_value = "all")]
        tag: String,
        #[arg(long)]
        search: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// 清空历史
    Clear {
        #[arg(long, default_value = "all")]
        tag: String,
        /// 保留收藏
        #[arg(long)]
        keep_favorites: bool,
        /// 确认执行；不加则只提示将删除多少条
        #[arg(long)]
        yes: bool,
    },
    /// 配置文件操作
    Config {
        #[command(subcommand)]
        action: ConfigCmd,
    },
    /// 检查运行环境（会话类型、热键、剪切板、字体……）
    Doctor,
    /// 从 iCopy 的 data.sqlite 导入剪切板历史。iCopy 只有 macOS 版。
    #[cfg(target_os = "macos")]
    ImportIcopy {
        /// data.sqlite，或包含它的目录。省略时使用本机 iCopy 的 Documents
        source: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// 打印配置文件路径
    Path,
    /// 打印当前生效的配置
    Show,
    /// 写出默认配置；文件已存在则不动，加 --force 会先备份再覆盖
    Init {
        #[arg(long)]
        force: bool,
    },
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("错误: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    dispatch(Cli::parse_from(launch_args()))
}

fn dispatch(cli: Cli) -> Result<()> {
    let probe = Config::default();
    let config_path = Paths::resolve(&probe, cli.config.as_deref())?.config_file;
    // 配置写坏时也要能找到并重置它。
    if let Cmd::Config {
        action: action @ (ConfigCmd::Path | ConfigCmd::Init { .. }),
    } = cli.command
    {
        return config_cmd(action, &config_path, &probe);
    }
    let cfg = Config::load(&config_path)?;
    let paths = Paths::resolve(&cfg, cli.config.as_deref())?;

    match cli.command {
        Cmd::Daemon => daemon::run(cfg, paths, cli.config),
        Cmd::Pick { resident } => {
            let store = Store::open(&paths.data_dir)?;
            if resident {
                return picker::run_resident(cfg, store, &paths.data_dir, &config_path);
            }
            if let Some(pick) = picker::run(cfg, store, &paths.data_dir, &config_path)? {
                println!("{}", serde_json::to_string(&pick)?);
            }
            Ok(())
        }
        Cmd::Toggle => send(&paths, Command::Toggle),
        Cmd::Show => send(&paths, Command::Show),
        Cmd::Hide => send(&paths, Command::Hide),
        Cmd::Status => send(&paths, Command::Status),
        Cmd::Quit => send(&paths, Command::Quit),
        Cmd::Settings => cliptray::settings::run(cfg, paths),
        Cmd::List { tag, search, limit } => list(&paths, &cfg, &tag, search, limit),
        Cmd::Clear {
            tag,
            keep_favorites,
            yes,
        } => clear(&paths, &tag, keep_favorites, yes),
        Cmd::Config { action } => config_cmd(action, &config_path, &cfg),
        Cmd::Doctor => doctor(&cfg, &paths, &config_path),
        #[cfg(target_os = "macos")]
        Cmd::ImportIcopy { source } => import_icopy(&paths, source.as_deref()),
    }
}

/// 双击 `.app` 时没有子命令。macOS 26 起菜单栏图标是系统场景，启动进程必须就是包内的
/// Mach-O；不能再用 shell 脚本 `exec` 进来，否则菜单栏进程认不出这个进程，图标不会出现。
fn launch_args() -> Vec<OsString> {
    let mut args: Vec<OsString> = std::env::args_os().collect();
    if args.len() >= 2 && args[1].to_string_lossy().starts_with("-psn_") {
        args.remove(1);
    }
    if args.len() == 1
        && std::env::current_exe()
            .ok()
            .is_some_and(|exe| exe_is_bundled_app(&exe))
    {
        args.push("daemon".into());
    }
    args
}

/// 可执行文件在 `Something.app/Contents/MacOS/` 里。
fn exe_is_bundled_app(exe: &Path) -> bool {
    let Some(macos) = exe.parent() else {
        return false;
    };
    let Some(contents) = macos.parent() else {
        return false;
    };
    let Some(bundle) = contents.parent() else {
        return false;
    };
    macos.file_name().is_some_and(|name| name == "MacOS")
        && contents.file_name().is_some_and(|name| name == "Contents")
        && bundle.extension().is_some_and(|name| name == "app")
}

fn send(paths: &Paths, cmd: Command) -> Result<()> {
    let reply = ipc::send(&paths.socket, cmd)?;
    if let Some(msg) = reply.strip_prefix("error: ") {
        bail!("{msg}");
    }
    println!("{reply}");
    Ok(())
}

fn parse_tag(s: &str) -> Result<Tag> {
    Tag::parse(s)
        .with_context(|| format!("未知分类 {s:?}，可选: all / text / image / file / favorite"))
}

fn list(
    paths: &Paths,
    cfg: &Config,
    tag: &str,
    search: Option<String>,
    limit: usize,
) -> Result<()> {
    let store = Store::open(&paths.data_dir)?;
    let q = Query {
        tag: parse_tag(tag)?,
        text: search,
        limit,
        offset: 0,
        cutoff: cfg.cutoff(cliptray::store::now_secs()),
    };
    let items = store.query(&q)?;
    let now = chrono::Local::now();
    for it in items {
        println!(
            "{:>5}  {}{}  {:<10}  {}",
            it.id,
            if it.favorite { "★" } else { " " },
            i18n::relative_time(i18n::Lang::En, now, i18n::from_unix(it.created_at)),
            format!("{:?}", it.kind),
            it.preview_line(80)
        );
    }
    Ok(())
}

fn clear(paths: &Paths, tag: &str, keep_favorites: bool, yes: bool) -> Result<()> {
    let tag = parse_tag(tag)?;
    let mut store = Store::open(&paths.data_dir)?;
    if !yes {
        let n = store
            .query(&Query {
                tag,
                limit: usize::MAX >> 1,
                ..Query::default()
            })?
            .iter()
            .filter(|i| !(keep_favorites && i.favorite))
            .count();
        println!("将删除 {n} 条历史。确认请加 --yes。");
        return Ok(());
    }
    let n = store.clear(tag, keep_favorites)?;
    println!("已删除 {n} 条");
    Ok(())
}

fn config_cmd(action: ConfigCmd, path: &std::path::Path, cfg: &Config) -> Result<()> {
    match action {
        ConfigCmd::Path => println!("{}", path.display()),
        ConfigCmd::Show => print!("{}", cfg.to_toml()?),
        ConfigCmd::Init { force } => {
            if path.exists() {
                if !force {
                    println!(
                        "配置已存在，未改动: {}（要覆盖请加 --force，会先备份）",
                        path.display()
                    );
                    return Ok(());
                }
                let backup = path.with_extension(format!(
                    "toml.bak-{}",
                    chrono::Local::now().format("%Y%m%d%H%M%S")
                ));
                std::fs::copy(path, &backup)
                    .with_context(|| format!("备份失败: {}", backup.display()))?;
                println!("已备份到 {}", backup.display());
            }
            Config::write_default(path)?;
            println!("已写入默认配置: {}", path.display());
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn import_icopy(paths: &Paths, source: Option<&std::path::Path>) -> Result<()> {
    let source = match source {
        Some(p) => p.to_owned(),
        None => cliptray::icopy::default_documents_dir()
            .context("没有找到本机 iCopy 数据。请传入 data.sqlite 或其目录的路径")?,
    };
    let mut store = Store::open(&paths.data_dir)?;
    let report = cliptray::icopy::import(&mut store, &source)?;
    println!(
        "{}",
        i18n::Lang::Zh.import_summary(report.inserted, report.skipped, report.failed)
    );
    for failure in &report.failures {
        println!("  {failure}");
    }
    Ok(())
}

fn doctor(cfg: &Config, paths: &Paths, config_path: &std::path::Path) -> Result<()> {
    let ok = |b: bool| if b { "ok  " } else { "FAIL" };
    println!(
        "配置文件   {} ({})",
        config_path.display(),
        if config_path.exists() {
            "存在"
        } else {
            "不存在，使用默认值"
        }
    );
    println!("数据目录   {}", paths.data_dir.display());
    let session = platform::session();
    println!("会话类型   {session:?}");
    let gnome = platform::is_gnome_wayland();
    let (hotkey_ok, hotkey_hint) = hotkey_check(session, gnome);
    println!(
        "[{}] 热键 {} 的内置抓取：{hotkey_hint}",
        ok(hotkey_ok),
        cfg.hotkey
    );
    let clip = cliptray::clipboard::SystemClipboard::new();
    println!(
        "[{}] 剪切板访问{}",
        ok(clip.is_ok()),
        clip.err().map(|e| format!("：{e}")).unwrap_or_default()
    );
    let has_wtype = session == platform::Session::Wayland
        && !gnome
        && std::process::Command::new("wtype")
            .arg("--help")
            .output()
            .is_ok();
    let paste_hint = paste_check(session, gnome, has_wtype);
    println!("[{}] 自动粘贴：{}", ok(paste_hint.0), paste_hint.1);
    let font = picker_font();
    println!(
        "[{}] CJK 字体：{}",
        ok(font.is_some()),
        font.unwrap_or_else(|| "未找到，面板将使用英文界面且中文内容无法显示".into())
    );
    let daemon = ipc::send(&paths.socket, Command::Status);
    println!(
        "[{}] 守护进程：{}",
        ok(daemon.is_ok()),
        daemon.unwrap_or_else(|_| "未运行".into())
    );
    println!(
        "菜单栏图标  {}",
        match session {
            platform::Session::Macos => "macOS 状态栏（NSStatusItem）；可在设置里关闭",
            platform::Session::X11 | platform::Session::Wayland =>
                "Linux 使用 StatusNotifierItem（GNOME 需要 AppIndicator 扩展）",
            platform::Session::Unknown => "没有图形会话，不显示",
        }
    );
    Ok(())
}

fn hotkey_check(session: platform::Session, gnome: bool) -> (bool, &'static str) {
    match session {
        platform::Session::Wayland if gnome => (
            true,
            "GNOME 使用 Cliptray 自带的 Shell 扩展（首次安装后需重新登录）",
        ),
        platform::Session::X11 => (true, "X11 下由 Cliptray 直接抓取"),
        platform::Session::Macos => (true, "macOS 使用 Carbon 全局热键"),
        platform::Session::Wayland => (
            false,
            "Wayland 不允许；请在桌面环境里把快捷键绑定到 `cliptray toggle`",
        ),
        platform::Session::Unknown => (
            false,
            "未检测到图形会话（DISPLAY / WAYLAND_DISPLAY 均未设置）",
        ),
    }
}

fn paste_check(session: platform::Session, gnome: bool, has_wtype: bool) -> (bool, &'static str) {
    match session {
        platform::Session::Wayland if gnome => (true, "GNOME 使用 Mutter RemoteDesktop 模拟按键"),
        platform::Session::Wayland if has_wtype => (true, "wtype 可用"),
        platform::Session::Wayland => (false, "未安装 wtype，Wayland 下无法自动粘贴（仍可只拷贝）"),
        platform::Session::X11 => (true, "X11 使用 XTest 模拟按键"),
        platform::Session::Macos if platform::accessibility_trusted() => {
            (true, "macOS 使用 CGEvent 发送粘贴键")
        }
        platform::Session::Macos => (
            false,
            "需要在「系统设置 → 隐私与安全性 → 辅助功能」里允许启动守护进程的程序（终端 / Cursor / Cliptray.app）",
        ),
        platform::Session::Unknown => (false, "未检测到图形会话，无法自动粘贴"),
    }
}

fn picker_font() -> Option<String> {
    picker::find_cjk_font().map(|f| f.path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_path_and_init_work_when_the_config_is_broken() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("config.toml");
        std::fs::write(&path, "poll_interval_ms = 5").unwrap();
        let cli = |args: &[&str]| {
            let mut all = vec!["cliptray", "--config", path.to_str().unwrap(), "config"];
            all.extend(args);
            dispatch(Cli::parse_from(all))
        };
        cli(&["path"]).unwrap();
        cli(&["init", "--force"]).unwrap();
        assert_eq!(Config::load(&path).unwrap(), Config::default());
    }

    #[test]
    fn doctor_knows_the_gnome_wayland_backends() {
        let wayland = platform::Session::Wayland;
        assert!(hotkey_check(wayland, true).0);
        assert!(paste_check(wayland, true, false).0);
        assert!(!hotkey_check(wayland, false).0);
        assert!(!paste_check(wayland, false, false).0);
        assert!(paste_check(wayland, false, true).0);
    }

    #[test]
    fn app_bundle_executable_lives_under_contents_macos() {
        assert!(exe_is_bundled_app(Path::new(
            "/Applications/Cliptray.app/Contents/MacOS/cliptray"
        )));
        assert!(!exe_is_bundled_app(Path::new("/usr/local/bin/cliptray")));
        assert!(!exe_is_bundled_app(Path::new(
            "/Applications/Cliptray.app/Contents/cliptray"
        )));
    }
}
