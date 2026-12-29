//! macOS 平台能力。
//!
//! - 全局热键：Carbon `RegisterEventHotKey`，不需要「辅助功能」权限。
//! - 模拟粘贴：CGEvent，需要「辅助功能」授权（授权给启动守护进程的程序）。
//! - 前台应用与图标：系统自带的 `lsappinfo` / `PlistBuddy` / `sips`，只在剪切板变化时调用。
//!
//! 键码是 ANSI 美式键盘的物理键位：字母键和键帽上的字母一致，中文输入法不改变这些键位。
//! 其他键位排列（例如 AZERTY）上，字母键可能对不上。

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};

use crate::hotkey::{HotkeySpec, Mods};
use crate::monitor::ActiveApp;

const CMD: u32 = 1 << 8;
const SHIFT: u32 = 1 << 9;
const OPTION: u32 = 1 << 11;
const CONTROL: u32 = 1 << 12;

/// `kEventClassKeyboard`
const EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
/// `kEventHotKeyPressed`
const EVENT_HOTKEY_PRESSED: u32 = 5;
/// `kEventHotKeyExclusive`：同一组合已由其他进程独占时，注册会失败而不是两边一起响应。
const HOTKEY_EXCLUSIVE: u32 = 1;
/// `eventHotKeyExistsErr`
const HOTKEY_EXISTS: i32 = -9878;
const SIGNATURE: u32 = u32::from_be_bytes(*b"cpbd");

pub(crate) fn carbon_modifiers(mods: Mods) -> u32 {
    (if mods.super_key { CMD } else { 0 })
        | (if mods.shift { SHIFT } else { 0 })
        | (if mods.alt { OPTION } else { 0 })
        | (if mods.ctrl { CONTROL } else { 0 })
}

/// 快捷键主键对应的 macOS 虚拟键码。`None` 表示这个名字在 macOS 上没有键位。
pub(crate) fn carbon_keycode(key: &str) -> Option<u32> {
    Some(match key {
        "a" => 0x00,
        "s" => 0x01,
        "d" => 0x02,
        "f" => 0x03,
        "h" => 0x04,
        "g" => 0x05,
        "z" => 0x06,
        "x" => 0x07,
        "c" => 0x08,
        "v" => 0x09,
        "b" => 0x0b,
        "q" => 0x0c,
        "w" => 0x0d,
        "e" => 0x0e,
        "r" => 0x0f,
        "y" => 0x10,
        "t" => 0x11,
        "1" => 0x12,
        "2" => 0x13,
        "3" => 0x14,
        "4" => 0x15,
        "6" => 0x16,
        "5" => 0x17,
        "=" => 0x18,
        "9" => 0x19,
        "7" => 0x1a,
        "-" => 0x1b,
        "8" => 0x1c,
        "0" => 0x1d,
        "]" => 0x1e,
        "o" => 0x1f,
        "u" => 0x20,
        "[" => 0x21,
        "i" => 0x22,
        "p" => 0x23,
        "l" => 0x25,
        "j" => 0x26,
        "'" => 0x27,
        "k" => 0x28,
        ";" => 0x29,
        "\\" => 0x2a,
        "," => 0x2b,
        "/" => 0x2c,
        "n" => 0x2d,
        "m" => 0x2e,
        "." => 0x2f,
        "`" => 0x32,
        "enter" => 0x24,
        "tab" => 0x30,
        "space" => 0x31,
        "backspace" => 0x33,
        "esc" => 0x35,
        "insert" => 0x72,
        "home" => 0x73,
        "pageup" => 0x74,
        "delete" => 0x75,
        "end" => 0x77,
        "pagedown" => 0x79,
        "left" => 0x7b,
        "right" => 0x7c,
        "down" => 0x7d,
        "up" => 0x7e,
        "f1" => 0x7a,
        "f2" => 0x78,
        "f3" => 0x63,
        "f4" => 0x76,
        "f5" => 0x60,
        "f6" => 0x61,
        "f7" => 0x62,
        "f8" => 0x64,
        "f9" => 0x65,
        "f10" => 0x6d,
        "f11" => 0x67,
        "f12" => 0x6f,
        _ => return None,
    })
}

type OSStatus = i32;
type EventRef = *mut c_void;
type EventHandlerCallRef = *mut c_void;
type EventHandlerRef = *mut c_void;
type EventHotKeyRef = *mut c_void;
type EventTargetRef = *mut c_void;
type EventHandlerUPP =
    Option<extern "C" fn(EventHandlerCallRef, EventRef, *mut c_void) -> OSStatus>;

#[repr(C)]
struct EventHotKeyID {
    signature: u32,
    id: u32,
}

#[repr(C)]
struct EventTypeSpec {
    event_class: u32,
    event_kind: u32,
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn RegisterEventHotKey(
        key_code: u32,
        modifiers: u32,
        hotkey_id: EventHotKeyID,
        target: EventTargetRef,
        options: u32,
        out_ref: *mut EventHotKeyRef,
    ) -> OSStatus;
    fn GetEventDispatcherTarget() -> EventTargetRef;
    /// `inNumTypes` 是 `unsigned long`，在 64 位 macOS 上是 8 字节。
    fn ReceiveNextEvent(
        num_types: u64,
        types: *const EventTypeSpec,
        timeout: f64,
        pull: u8,
        out_event: *mut EventRef,
    ) -> OSStatus;
    fn SendEventToEventTarget(event: EventRef, target: EventTargetRef) -> OSStatus;
    fn ReleaseEvent(event: EventRef);
    fn InstallEventHandler(
        target: EventTargetRef,
        handler: EventHandlerUPP,
        num_types: u64,
        types: *const EventTypeSpec,
        user_data: *mut c_void,
        out_ref: *mut EventHandlerRef,
    ) -> OSStatus;
}

/// `user` 是泄漏的 `Box<Sender<()>>`，和热键线程同寿命。
extern "C" fn on_hotkey(
    _call: EventHandlerCallRef,
    _event: EventRef,
    user: *mut c_void,
) -> OSStatus {
    let tx = unsafe { &*(user.cast::<Sender<()>>()) };
    let _ = tx.send(());
    0
}

/// 在调用线程上注册，并由该线程一直取事件。
/// `ReceiveNextEvent` 会跑当前线程的事件循环；只跑 `CFRunLoop` 收不到 Carbon 热键。
///
/// # Safety
/// 必须在即将调用 `ReceiveNextEvent` 的那个线程上调用。同一进程不要注册同一个组合两次。
unsafe fn register(keycode: u32, modifiers: u32, tx: Sender<()>) -> Result<()> {
    let target = unsafe { GetEventDispatcherTarget() };
    if target.is_null() {
        anyhow::bail!("GetEventDispatcherTarget 返回空");
    }
    let types = EventTypeSpec {
        event_class: EVENT_CLASS_KEYBOARD,
        event_kind: EVENT_HOTKEY_PRESSED,
    };
    // 先装回调再注册，避免两者之间的按键被丢掉。回调数据活到进程结束。
    let leaked = Box::into_raw(Box::new(tx));
    let status = unsafe {
        InstallEventHandler(
            target,
            Some(on_hotkey),
            1,
            &types,
            leaked.cast(),
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        unsafe { drop(Box::from_raw(leaked)) };
        anyhow::bail!("InstallEventHandler 返回 {status}");
    }
    let mut hotkey: EventHotKeyRef = std::ptr::null_mut();
    let status = unsafe {
        RegisterEventHotKey(
            keycode,
            modifiers,
            EventHotKeyID {
                signature: SIGNATURE,
                id: 1,
            },
            target,
            HOTKEY_EXCLUSIVE,
            &mut hotkey,
        )
    };
    if status == HOTKEY_EXISTS {
        anyhow::bail!(
            "该组合已被占用（本进程重复注册，或别的程序以独占方式注册了同一个快捷键，例如正在运行的 iCopy）"
        );
    }
    if status != 0 {
        anyhow::bail!("RegisterEventHotKey 返回 {status}");
    }
    if hotkey.is_null() {
        anyhow::bail!("RegisterEventHotKey 没有返回热键引用");
    }
    Ok(())
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopDefaultMode: *const c_void;
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source: u8) -> i32;
}

/// `eventLoopTimedOutErr`
const EVENT_LOOP_TIMED_OUT: i32 = -9875;
/// `eventLoopQuitErr`
const EVENT_LOOP_QUIT: i32 = -9876;

/// 让 AppKit 处理状态栏图标的鼠标事件。Carbon 的 `ReceiveNextEvent` 不会把菜单点开。
fn pump_appkit() {
    unsafe {
        // 跑满这一小段，而不是处理完一个源就返回，否则状态栏图标注册不完。
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.05, 0);
    }
}

/// 在调用线程上注册热键并分发 Carbon 事件，`body` 在工作线程上运行；`body` 返回后结束分发并返回其结果。
///
/// 调用线程必须是主线程。没有菜单栏图标且热键注册失败时，`body` 直接在调用线程上运行。
/// 有菜单栏图标时即使热键注册失败也留在主线程上泵 AppKit，否则状态栏菜单点不开。
pub fn run_session<R: Send + 'static>(
    spec: &HotkeySpec,
    tx: Sender<()>,
    status: Option<super::StatusIcon>,
    body: impl FnOnce(Result<()>) -> R + Send + 'static,
) -> R {
    let registered = carbon_keycode(&spec.key)
        .ok_or_else(|| anyhow!("macOS 热键没有对应的键位: {}", spec.key))
        .and_then(|keycode| unsafe { register(keycode, carbon_modifiers(spec.mods), tx) })
        .with_context(|| format!("注册全局热键 {spec} 失败"));
    let hotkey_ok = registered.is_ok();
    if registered.is_err() && status.is_none() {
        return body(registered);
    }
    let worker = std::thread::Builder::new()
        .name("daemon".into())
        .spawn(move || body(registered))
        .expect("创建工作线程");
    let mut status = status.map(super::status_macos::Session::new);
    let types = EventTypeSpec {
        event_class: EVENT_CLASS_KEYBOARD,
        event_kind: EVENT_HOTKEY_PRESSED,
    };
    let timeout = if status.is_some() { 0.05 } else { 0.25 };
    while !worker.is_finished() {
        if hotkey_ok {
            let mut event: EventRef = std::ptr::null_mut();
            let status_code = unsafe { ReceiveNextEvent(1, &types, timeout, 1, &mut event) };
            if status_code == 0 && !event.is_null() {
                unsafe {
                    let _ = SendEventToEventTarget(event, GetEventDispatcherTarget());
                    ReleaseEvent(event);
                }
            } else if status_code != EVENT_LOOP_TIMED_OUT && status_code != 0 {
                // AppKit 自己的事件循环会发 eventLoopQuitErr（-9876）唤醒这里，它不代表要退出。
                // 以前遇到非零就 break，结果热键和状态栏菜单都没人处理了。只在工作线程结束时才退出。
                if status_code != EVENT_LOOP_QUIT {
                    eprintln!("热键事件循环返回 {status_code}，继续运行");
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        } else {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if let Some(session) = &mut status {
            pump_appkit();
            session.poll();
        }
    }
    worker
        .join()
        .unwrap_or_else(|p| std::panic::resume_unwind(p))
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

const EVENT_FLAG_SHIFT: u64 = 0x0002_0000;
const EVENT_FLAG_CONTROL: u64 = 0x0004_0000;
const EVENT_FLAG_OPTION: u64 = 0x0008_0000;
const EVENT_FLAG_COMMAND: u64 = 0x0010_0000;
/// `kCGSessionEventTap`。没有记下目标进程时才广播到这里。
const SESSION_EVENT_TAP: u32 = 1;
/// `kCGEventSourceStateHIDSystemState`
const HID_SYSTEM_STATE: i32 = 1;
/// `CLOCK_UPTIME_RAW`，和 `CGEventSetTimestamp` 用的时钟一致。
const CLOCK_UPTIME_RAW: i32 = 8;
const VK_COMMAND: u16 = 0x37;
const VK_SHIFT: u16 = 0x38;
const VK_OPTION: u16 = 0x3A;
const VK_CONTROL: u16 = 0x3B;
/// 唤出面板之前的前台进程。0 表示还没记过。
static PASTE_TARGET: AtomicI32 = AtomicI32::new(0);

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGEventSourceCreate(state_id: i32) -> *mut c_void;
    fn CGEventSourceSetLocalEventsSuppressionInterval(source: *mut c_void, seconds: f64);
    fn CGEventCreateKeyboardEvent(
        source: *const c_void,
        keycode: u16,
        key_down: bool,
    ) -> *mut c_void;
    fn CGEventSetFlags(event: *mut c_void, flags: u64);
    fn CGEventSetTimestamp(event: *mut c_void, timestamp: u64);
    fn CGEventPost(tap: u32, event: *mut c_void);
    fn CGEventPostToPid(pid: i32, event: *mut c_void);
}

unsafe extern "C" {
    fn clock_gettime_nsec_np(clock_id: i32) -> u64;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const std::ffi::c_char) -> *mut c_void;
    fn sel_registerName(name: *const std::ffi::c_char) -> *mut c_void;
    fn objc_msgSend();
}

/// 让用户选一个已有文件或目录，并尽量保住这次选择的安全作用域。必须在主线程调用。
pub fn pick_existing(initial: Option<&Path>, message: &str) -> Option<super::PickedPath> {
    pick_panel(initial, message, true)
}

/// 只选文件，不选目录。导入数据文件用。必须在主线程调用。
pub fn pick_file(initial: Option<&Path>, message: &str) -> Option<super::PickedPath> {
    pick_panel(initial, message, false)
}

fn pick_panel(
    initial: Option<&Path>,
    message: &str,
    directories: bool,
) -> Option<super::PickedPath> {
    use std::ffi::{CStr, CString, c_char};
    type ClassMsg = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type WithStr = unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_char) -> *mut c_void;
    type WithObj = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void);
    type WithBool = unsafe extern "C" fn(*mut c_void, *mut c_void, i8);
    type Run = unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize;
    type Count = unsafe extern "C" fn(*mut c_void, *mut c_void) -> usize;
    type At = unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void;
    type Start = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i8;
    type Utf8 = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *const c_char;
    unsafe {
        let nsstring = objc_getClass(c"NSString".as_ptr());
        let nsurl = objc_getClass(c"NSURL".as_ptr());
        let panel_cls = objc_getClass(c"NSOpenPanel".as_ptr());
        if nsstring.is_null() || nsurl.is_null() || panel_cls.is_null() {
            return None;
        }
        let class_msg: ClassMsg = std::mem::transmute(objc_msgSend as *const ());
        let with_str: WithStr = std::mem::transmute(objc_msgSend as *const ());
        let with_obj: WithObj = std::mem::transmute(objc_msgSend as *const ());
        let with_bool: WithBool = std::mem::transmute(objc_msgSend as *const ());
        let run: Run = std::mem::transmute(objc_msgSend as *const ());
        let count: Count = std::mem::transmute(objc_msgSend as *const ());
        let at: At = std::mem::transmute(objc_msgSend as *const ());
        let start: Start = std::mem::transmute(objc_msgSend as *const ());
        let utf8: Utf8 = std::mem::transmute(objc_msgSend as *const ());

        let panel = class_msg(panel_cls, sel_registerName(c"openPanel".as_ptr()));
        if panel.is_null() {
            return None;
        }
        with_bool(panel, sel_registerName(c"setCanChooseFiles:".as_ptr()), 1);
        with_bool(
            panel,
            sel_registerName(c"setCanChooseDirectories:".as_ptr()),
            directories as i8,
        );
        with_bool(
            panel,
            sel_registerName(c"setAllowsMultipleSelection:".as_ptr()),
            0,
        );
        let message = CString::new(message).unwrap_or_else(|_| CString::new("").unwrap());
        let message_ns = with_str(
            nsstring,
            sel_registerName(c"stringWithUTF8String:".as_ptr()),
            message.as_ptr(),
        );
        if !message_ns.is_null() {
            with_obj(panel, sel_registerName(c"setMessage:".as_ptr()), message_ns);
        }
        if let Some(initial) = initial {
            let dir = if initial.is_dir() {
                initial.to_owned()
            } else {
                initial.parent().unwrap_or(initial).to_owned()
            };
            if let Some(text) = dir.to_str()
                && let Ok(c_dir) = CString::new(text)
            {
                let dir_ns = with_str(
                    nsstring,
                    sel_registerName(c"stringWithUTF8String:".as_ptr()),
                    c_dir.as_ptr(),
                );
                if !dir_ns.is_null() {
                    type MakeUrl =
                        unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void;
                    let make_url: MakeUrl = std::mem::transmute(objc_msgSend as *const ());
                    let url = make_url(
                        nsurl,
                        sel_registerName(c"fileURLWithPath:".as_ptr()),
                        dir_ns,
                    );
                    if !url.is_null() {
                        with_obj(panel, sel_registerName(c"setDirectoryURL:".as_ptr()), url);
                    }
                }
            }
        }
        // Accessory 进程不激活的话，打开面板会落到别的窗口后面。
        let app_cls = objc_getClass(c"NSApplication".as_ptr());
        if !app_cls.is_null() {
            let app = class_msg(app_cls, sel_registerName(c"sharedApplication".as_ptr()));
            if !app.is_null() {
                type Activate = unsafe extern "C" fn(*mut c_void, *mut c_void, i8);
                let activate: Activate = std::mem::transmute(objc_msgSend as *const ());
                activate(
                    app,
                    sel_registerName(c"activateIgnoringOtherApps:".as_ptr()),
                    1,
                );
            }
        }
        // NSModalResponseOK == 1
        if run(panel, sel_registerName(c"runModal".as_ptr())) != 1 {
            return None;
        }
        let urls = class_msg(panel, sel_registerName(c"URLs".as_ptr()));
        if urls.is_null() || count(urls, sel_registerName(c"count".as_ptr())) == 0 {
            return None;
        }
        let url = at(urls, sel_registerName(c"objectAtIndex:".as_ptr()), 0);
        if url.is_null() {
            return None;
        }
        let path_ns = class_msg(url, sel_registerName(c"path".as_ptr()));
        if path_ns.is_null() {
            return None;
        }
        let bytes = utf8(path_ns, sel_registerName(c"UTF8String".as_ptr()));
        if bytes.is_null() {
            return None;
        }
        let path = PathBuf::from(CStr::from_ptr(bytes).to_string_lossy().as_ref());
        let access = if start(
            url,
            sel_registerName(c"startAccessingSecurityScopedResource".as_ptr()),
        ) != 0
        {
            let retained = class_msg(url, sel_registerName(c"retain".as_ptr()));
            if retained.is_null() { url } else { retained }
        } else {
            std::ptr::null_mut()
        };
        Some(super::PickedPath { path, access })
    }
}

/// 让用户选一个保存位置。`suggested` 的文件名会填进保存面板。必须在主线程调用。
pub fn pick_save(suggested: &Path, message: &str) -> Option<super::PickedPath> {
    use std::ffi::{CStr, CString, c_char};
    type ClassMsg = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type WithStr = unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_char) -> *mut c_void;
    type WithObj = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void);
    type WithBool = unsafe extern "C" fn(*mut c_void, *mut c_void, i8);
    type Run = unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize;
    type Start = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i8;
    type Utf8 = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *const c_char;
    unsafe {
        let nsstring = objc_getClass(c"NSString".as_ptr());
        let nsurl = objc_getClass(c"NSURL".as_ptr());
        let panel_cls = objc_getClass(c"NSSavePanel".as_ptr());
        if nsstring.is_null() || nsurl.is_null() || panel_cls.is_null() {
            return None;
        }
        let class_msg: ClassMsg = std::mem::transmute(objc_msgSend as *const ());
        let with_str: WithStr = std::mem::transmute(objc_msgSend as *const ());
        let with_obj: WithObj = std::mem::transmute(objc_msgSend as *const ());
        let with_bool: WithBool = std::mem::transmute(objc_msgSend as *const ());
        let run: Run = std::mem::transmute(objc_msgSend as *const ());
        let start: Start = std::mem::transmute(objc_msgSend as *const ());
        let utf8: Utf8 = std::mem::transmute(objc_msgSend as *const ());
        let panel = class_msg(panel_cls, sel_registerName(c"savePanel".as_ptr()));
        if panel.is_null() {
            return None;
        }
        with_bool(
            panel,
            sel_registerName(c"setCanCreateDirectories:".as_ptr()),
            1,
        );
        let message = CString::new(message).unwrap_or_else(|_| CString::new("").unwrap());
        let message_ns = with_str(
            nsstring,
            sel_registerName(c"stringWithUTF8String:".as_ptr()),
            message.as_ptr(),
        );
        if !message_ns.is_null() {
            with_obj(panel, sel_registerName(c"setMessage:".as_ptr()), message_ns);
        }
        if let Some(parent) = suggested.parent().filter(|p| !p.as_os_str().is_empty())
            && let Some(text) = parent.to_str()
            && let Ok(c_dir) = CString::new(text)
        {
            let dir_ns = with_str(
                nsstring,
                sel_registerName(c"stringWithUTF8String:".as_ptr()),
                c_dir.as_ptr(),
            );
            if !dir_ns.is_null() {
                type MakeUrl =
                    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void;
                let make_url: MakeUrl = std::mem::transmute(objc_msgSend as *const ());
                let url = make_url(
                    nsurl,
                    sel_registerName(c"fileURLWithPath:".as_ptr()),
                    dir_ns,
                );
                if !url.is_null() {
                    with_obj(panel, sel_registerName(c"setDirectoryURL:".as_ptr()), url);
                }
            }
        }
        let name = suggested
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("cliptray.zip");
        if let Ok(c_name) = CString::new(name) {
            let name_ns = with_str(
                nsstring,
                sel_registerName(c"stringWithUTF8String:".as_ptr()),
                c_name.as_ptr(),
            );
            if !name_ns.is_null() {
                with_obj(
                    panel,
                    sel_registerName(c"setNameFieldStringValue:".as_ptr()),
                    name_ns,
                );
            }
        }
        let app_cls = objc_getClass(c"NSApplication".as_ptr());
        if !app_cls.is_null() {
            let app = class_msg(app_cls, sel_registerName(c"sharedApplication".as_ptr()));
            if !app.is_null() {
                type Activate = unsafe extern "C" fn(*mut c_void, *mut c_void, i8);
                let activate: Activate = std::mem::transmute(objc_msgSend as *const ());
                activate(
                    app,
                    sel_registerName(c"activateIgnoringOtherApps:".as_ptr()),
                    1,
                );
            }
        }
        if run(panel, sel_registerName(c"runModal".as_ptr())) != 1 {
            return None;
        }
        let url = class_msg(panel, sel_registerName(c"URL".as_ptr()));
        if url.is_null() {
            return None;
        }
        let path_ns = class_msg(url, sel_registerName(c"path".as_ptr()));
        if path_ns.is_null() {
            return None;
        }
        let bytes = utf8(path_ns, sel_registerName(c"UTF8String".as_ptr()));
        if bytes.is_null() {
            return None;
        }
        let path = PathBuf::from(CStr::from_ptr(bytes).to_string_lossy().as_ref());
        let access = if start(
            url,
            sel_registerName(c"startAccessingSecurityScopedResource".as_ptr()),
        ) != 0
        {
            let retained = class_msg(url, sel_registerName(c"retain".as_ptr()));
            if retained.is_null() { url } else { retained }
        } else {
            std::ptr::null_mut()
        };
        Some(super::PickedPath { path, access })
    }
}

/// 弹出系统“关于”面板。必须在主线程调用。
///
/// 名字和版本写死成 Cliptray 与包版本，避免面板用上进程名 `cliptray`。
/// Accessory 进程不先激活的话，面板会落到别的窗口后面。
pub fn order_front_about() {
    let (width, height, rgba) = crate::statusicon::app_icon_rgba();
    set_application_icon(width, height, &rgba);
    unsafe { show_about_panel() };
}

unsafe fn show_about_panel() {
    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {
        static NSAboutPanelOptionApplicationName: *const c_void;
        static NSAboutPanelOptionVersion: *const c_void;
    }
    type ClassMsg = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type WithStr =
        unsafe extern "C" fn(*mut c_void, *mut c_void, *const std::ffi::c_char) -> *mut c_void;
    type Dict = unsafe extern "C" fn(
        *mut c_void,
        *mut c_void,
        *const *const c_void,
        *const *const c_void,
        u64,
    ) -> *mut c_void;
    type Show = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void);
    type Activate = unsafe extern "C" fn(*mut c_void, *mut c_void, i8);
    unsafe {
        let nsstring = objc_getClass(c"NSString".as_ptr());
        let dict_cls = objc_getClass(c"NSDictionary".as_ptr());
        let app_cls = objc_getClass(c"NSApplication".as_ptr());
        if nsstring.is_null() || dict_cls.is_null() || app_cls.is_null() {
            return;
        }
        let class_msg: ClassMsg = std::mem::transmute(objc_msgSend as *const ());
        let with_str: WithStr = std::mem::transmute(objc_msgSend as *const ());
        let make_dict: Dict = std::mem::transmute(objc_msgSend as *const ());
        let show: Show = std::mem::transmute(objc_msgSend as *const ());
        let activate: Activate = std::mem::transmute(objc_msgSend as *const ());
        let mk = |text: &str| {
            let c = std::ffi::CString::new(text).unwrap_or_default();
            with_str(
                nsstring,
                sel_registerName(c"stringWithUTF8String:".as_ptr()),
                c.as_ptr(),
            )
        };
        let name = mk("Cliptray");
        let version = mk(env!("CARGO_PKG_VERSION"));
        if name.is_null() || version.is_null() {
            return;
        }
        let keys = [NSAboutPanelOptionApplicationName, NSAboutPanelOptionVersion];
        let objects = [name as *const c_void, version as *const c_void];
        let options = make_dict(
            dict_cls,
            sel_registerName(c"dictionaryWithObjects:forKeys:count:".as_ptr()),
            objects.as_ptr(),
            keys.as_ptr(),
            2,
        );
        let app = class_msg(app_cls, sel_registerName(c"sharedApplication".as_ptr()));
        if app.is_null() || options.is_null() {
            return;
        }
        activate(
            app,
            sel_registerName(c"activateIgnoringOtherApps:".as_ptr()),
            1,
        );
        show(
            app,
            sel_registerName(c"orderFrontStandardAboutPanelWithOptions:".as_ptr()),
            options,
        );
    }
}

/// 把剪贴板图标设成这个进程的 Dock 图标。必须在主线程、`NSApp` 已经创建之后调用。
pub fn set_application_icon(width: u32, height: u32, rgba: &[u8]) {
    use image::ImageEncoder;
    let mut png = Vec::new();
    let encoded = image::codecs::png::PngEncoder::new(&mut png).write_image(
        rgba,
        width,
        height,
        image::ExtendedColorType::Rgba8,
    );
    if encoded.is_ok() {
        unsafe { apply_application_icon(&png) };
    }
}

unsafe fn apply_application_icon(png: &[u8]) {
    type ClassMsg = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type WithBytes =
        unsafe extern "C" fn(*mut c_void, *mut c_void, *const u8, usize) -> *mut c_void;
    type Init = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void;
    type Set = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void);
    unsafe {
        let nsdata = objc_getClass(c"NSData".as_ptr());
        let nsimage = objc_getClass(c"NSImage".as_ptr());
        let nsapp = objc_getClass(c"NSApplication".as_ptr());
        if nsdata.is_null() || nsimage.is_null() || nsapp.is_null() {
            return;
        }
        let class_msg: ClassMsg = std::mem::transmute(objc_msgSend as *const ());
        let with_bytes: WithBytes = std::mem::transmute(objc_msgSend as *const ());
        let init: Init = std::mem::transmute(objc_msgSend as *const ());
        let set: Set = std::mem::transmute(objc_msgSend as *const ());
        let data = with_bytes(
            nsdata,
            sel_registerName(c"dataWithBytes:length:".as_ptr()),
            png.as_ptr(),
            png.len(),
        );
        if data.is_null() {
            return;
        }
        let image = class_msg(nsimage, sel_registerName(c"alloc".as_ptr()));
        let image = init(image, sel_registerName(c"initWithData:".as_ptr()), data);
        if image.is_null() {
            return;
        }
        let app = class_msg(nsapp, sel_registerName(c"sharedApplication".as_ptr()));
        if !app.is_null() {
            set(
                app,
                sel_registerName(c"setApplicationIconImage:".as_ptr()),
                image,
            );
        }
        // NSApp 已经 retain 了图标，这里放掉 alloc 得到的那一份。
        set(
            image,
            sel_registerName(c"release".as_ptr()),
            std::ptr::null_mut(),
        );
    }
}

/// 结束 [`pick_existing`] 保住的安全作用域并释放 NSURL。
pub fn end_security_scope(url: *mut c_void) {
    if url.is_null() {
        return;
    }
    type NoArg = unsafe extern "C" fn(*mut c_void, *mut c_void);
    unsafe {
        let no_arg: NoArg = std::mem::transmute(objc_msgSend as *const ());
        no_arg(
            url,
            sel_registerName(c"stopAccessingSecurityScopedResource".as_ptr()),
        );
        no_arg(url, sel_registerName(c"release".as_ptr()));
    }
}

/// 把另一个进程的窗口带到前面。`NSRunningApplication` 可以从任意线程调用。
///
/// macOS 14 起由当前应用把激活权交出去再 `activateFromApplication:`。
/// 旧的 `activateWithOptions:` 在菜单栏应用里经常被系统拒绝，作为退路保留。
pub fn raise_process(pid: u32) {
    activate_pid(pid as i32);
}

fn running_application(pid: i32) -> *mut c_void {
    type WithPid = unsafe extern "C" fn(*mut c_void, *mut c_void, i32) -> *mut c_void;
    unsafe {
        let class = objc_getClass(c"NSRunningApplication".as_ptr());
        if class.is_null() || pid <= 0 {
            return std::ptr::null_mut();
        }
        let with_pid: WithPid = std::mem::transmute(objc_msgSend as *const ());
        with_pid(
            class,
            sel_registerName(c"runningApplicationWithProcessIdentifier:".as_ptr()),
            pid,
        )
    }
}

fn activate_pid(pid: i32) {
    type Msg = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type NoArg = unsafe extern "C" fn(*mut c_void, *mut c_void);
    type FromApp = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, usize) -> u8;
    type WithOpts = unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> u8;
    unsafe {
        let class = objc_getClass(c"NSRunningApplication".as_ptr());
        let app = running_application(pid);
        if class.is_null() || app.is_null() {
            return;
        }
        let no_arg: NoArg = std::mem::transmute(objc_msgSend as *const ());
        no_arg(app, sel_registerName(c"unhide".as_ptr()));
        let msg: Msg = std::mem::transmute(objc_msgSend as *const ());
        let current = msg(class, sel_registerName(c"currentApplication".as_ptr()));
        // NSApplicationActivateAllWindows (1) | NSApplicationActivateIgnoringOtherApps (2)
        let options = 1 | 2;
        if !current.is_null() {
            let from: FromApp = std::mem::transmute(objc_msgSend as *const ());
            if from(
                app,
                sel_registerName(c"activateFromApplication:options:".as_ptr()),
                current,
                options,
            ) != 0
            {
                return;
            }
        }
        let activate: WithOpts = std::mem::transmute(objc_msgSend as *const ());
        let _ = activate(
            app,
            sel_registerName(c"activateWithOptions:".as_ptr()),
            options,
        );
    }
}

/// 让出前台：先把当前窗口移出屏幕，再 `[NSApp hide:]`，系统会把前台还给之前的应用。
///
/// 常驻面板只是把窗口藏起来，应用本身仍是前台，之后模拟的 ⌘V 会发给自己；
/// 面板进程退出时系统会自动归还焦点，常驻之后要主动做这件事。
/// 视口命令要等这一帧结束才生效，所以这里立刻 `orderOut:`，不等 eframe。
/// 单独 `deactivate` 实测不会归还前台。必须在主线程调用。
pub fn yield_focus() {
    type Shared = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type Hide = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void);
    unsafe {
        let class = objc_getClass(c"NSApplication".as_ptr());
        if class.is_null() {
            return;
        }
        let shared: Shared = std::mem::transmute(objc_msgSend as *const ());
        let app = shared(class, sel_registerName(c"sharedApplication".as_ptr()));
        if app.is_null() {
            return;
        }
        let order_out: Hide = std::mem::transmute(objc_msgSend as *const ());
        let target_pid = PASTE_TARGET.load(Ordering::Relaxed);
        let target = running_application(target_pid);
        if !target.is_null() {
            // 先把激活权交给打开面板之前的应用，系统才会让它接收随后的 ⌘V。
            order_out(
                app,
                sel_registerName(c"yieldActivationToApplication:".as_ptr()),
                target,
            );
            activate_pid(target_pid);
        }
        for sel in [c"keyWindow".as_ptr(), c"mainWindow".as_ptr()] {
            let window = shared(app, sel_registerName(sel));
            if !window.is_null() {
                order_out(
                    window,
                    sel_registerName(c"orderOut:".as_ptr()),
                    std::ptr::null_mut(),
                );
            }
        }
        order_out(
            app,
            sel_registerName(c"hide:".as_ptr()),
            std::ptr::null_mut(),
        );
    }
}

/// 守护进程把打开面板前记下的进程号交给面板，面板让出前台时激活的就是它。
pub fn set_paste_target(pid: i32) {
    if pid > 0 {
        PASTE_TARGET.store(pid, Ordering::Relaxed);
    }
}

pub fn paste_target() -> i32 {
    PASTE_TARGET.load(Ordering::Relaxed)
}

/// 唤出面板之前调用：记下当时的前台应用，粘贴时如果焦点还没回来就把它重新激活。
/// 前台已经是 Cliptray 时保留上一次的记录。
pub fn note_paste_target() {
    let Some(front) = front_process() else {
        return;
    };
    if !front.ours && front.pid > 0 {
        PASTE_TARGET.store(front.pid, Ordering::Relaxed);
    }
}

struct FrontProcess {
    pid: i32,
    ours: bool,
}

/// 安装包的 bundle id，以及直接跑二进制时的可执行文件名。
pub(crate) fn is_our_process(bundle_id: Option<&str>, exe_name: Option<&str>) -> bool {
    bundle_id == Some("com.cliptray.app")
        || matches!(exe_name, Some("cliptray" | "cliptray-launcher"))
}

/// `NSPasteboard.changeCount`：任何应用写剪切板都会让它变大。
pub fn pasteboard_change_count() -> Option<u64> {
    type Msg = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type Count = unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize;
    unsafe {
        let class = objc_getClass(c"NSPasteboard".as_ptr());
        if class.is_null() {
            return None;
        }
        let msg: Msg = std::mem::transmute(objc_msgSend as *const ());
        let pasteboard = msg(class, sel_registerName(c"generalPasteboard".as_ptr()));
        if pasteboard.is_null() {
            return None;
        }
        let count: Count = std::mem::transmute(objc_msgSend as *const ());
        Some(count(pasteboard, sel_registerName(c"changeCount".as_ptr())) as u64)
    }
}

fn front_process() -> Option<FrontProcess> {
    use std::ffi::c_char;
    type Msg = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type PidOf = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
    type Utf8 = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *const c_char;
    unsafe {
        let class = objc_getClass(c"NSWorkspace".as_ptr());
        if class.is_null() {
            return None;
        }
        let msg: Msg = std::mem::transmute(objc_msgSend as *const ());
        let workspace = msg(class, sel_registerName(c"sharedWorkspace".as_ptr()));
        if workspace.is_null() {
            return None;
        }
        let app = msg(
            workspace,
            sel_registerName(c"frontmostApplication".as_ptr()),
        );
        if app.is_null() {
            return None;
        }
        let pid_of: PidOf = std::mem::transmute(objc_msgSend as *const ());
        let pid = pid_of(app, sel_registerName(c"processIdentifier".as_ptr()));
        if pid <= 0 {
            return None;
        }
        let utf8: Utf8 = std::mem::transmute(objc_msgSend as *const ());
        let bundle = objc_string(
            msg(app, sel_registerName(c"bundleIdentifier".as_ptr())),
            utf8,
        );
        let url = msg(app, sel_registerName(c"executableURL".as_ptr()));
        let path = if url.is_null() {
            None
        } else {
            objc_string(msg(url, sel_registerName(c"path".as_ptr())), utf8)
        };
        let exe_name = path.as_deref().and_then(|p| {
            Path::new(p)
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_owned)
        });
        Some(FrontProcess {
            pid,
            ours: is_our_process(bundle.as_deref(), exe_name.as_deref()),
        })
    }
}

fn objc_string(
    object: *mut c_void,
    utf8: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *const std::ffi::c_char,
) -> Option<String> {
    if object.is_null() {
        return None;
    }
    let bytes = unsafe { utf8(object, sel_registerName(c"UTF8String".as_ptr())) };
    if bytes.is_null() {
        return None;
    }
    Some(
        unsafe { std::ffi::CStr::from_ptr(bytes) }
            .to_string_lossy()
            .into_owned(),
    )
}

/// 把目标应用带到前台。等不到也不再改投“当前前台”：按键仍然发给这个进程。
fn settle_on_target(pid: i32) {
    raise_process(pid as u32);
    let start = Instant::now();
    let budget = Duration::from_millis(250);
    loop {
        if front_process().is_some_and(|front| front.pid == pid) {
            std::thread::sleep(Duration::from_millis(20));
            return;
        }
        if start.elapsed() >= budget {
            return;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// `NSStatusWindowLevel`。iCopy 面板实测在这一层，高于 Dock（20），所以 Dock 不会盖住卡片。
const STATUS_WINDOW_LEVEL: isize = 25;

/// 把 `ns_view` 所在窗口提到状态栏层级。
///
/// # Safety
/// `ns_view` 必须是主线程上仍然有效的 `NSView`。
pub unsafe fn raise_above_dock(ns_view: *mut c_void) {
    type GetWindow = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type SetLevel = unsafe extern "C" fn(*mut c_void, *mut c_void, isize);
    unsafe {
        let get: GetWindow = std::mem::transmute(objc_msgSend as *const ());
        let set: SetLevel = std::mem::transmute(objc_msgSend as *const ());
        let window = get(ns_view, sel_registerName(c"window".as_ptr()));
        if !window.is_null() {
            set(
                window,
                sel_registerName(c"setLevel:".as_ptr()),
                STATUS_WINDOW_LEVEL,
            );
        }
    }
}

type CFTypeRef = *const c_void;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFLocaleCopyPreferredLanguages() -> CFTypeRef;
    fn CFArrayGetCount(array: CFTypeRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFTypeRef, idx: isize) -> CFTypeRef;
    fn CFStringGetCString(
        s: CFTypeRef,
        buf: *mut std::ffi::c_char,
        size: isize,
        encoding: u32,
    ) -> bool;
}

const UTF8: u32 = 0x0800_0100;

/// 系统偏好语言列表的第一项，例如 `en-CN`、`zh-Hans-CN`（与 `defaults read -g AppleLanguages` 一致）。
pub fn preferred_language() -> Option<String> {
    unsafe {
        let langs = CFLocaleCopyPreferredLanguages();
        if langs.is_null() {
            return None;
        }
        let mut buf = [0 as std::ffi::c_char; 64];
        let first = (CFArrayGetCount(langs) > 0).then(|| CFArrayGetValueAtIndex(langs, 0));
        let ok = first
            .is_some_and(|s| CFStringGetCString(s, buf.as_mut_ptr(), buf.len() as isize, UTF8));
        CFRelease(langs);
        ok.then(|| {
            std::ffi::CStr::from_ptr(buf.as_ptr())
                .to_string_lossy()
                .into_owned()
        })
    }
}

/// 主显示器尺寸（逻辑点）。
pub fn main_screen_size() -> (f32, f32) {
    let r = unsafe { CGDisplayBounds(CGMainDisplayID()) };
    (r.size.width as f32, r.size.height as f32)
}

pub fn accessibility_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

const BUNDLE_ID: &str = "com.cliptray.app";

/// 可执行文件在 `Something.app/Contents/MacOS/` 里。
fn running_from_app_bundle() -> bool {
    std::env::current_exe().is_ok_and(|exe| {
        let mut parts = exe.ancestors().skip(1);
        parts.next().is_some_and(|p| p.ends_with("Contents/MacOS"))
            && parts
                .nth(1)
                .is_some_and(|p| p.extension().is_some_and(|e| e == "app"))
    })
}

/// 升级后「辅助功能」里留着旧版本的条目：开关是开的，系统却不认新的二进制。
/// 只拨开关没用，得删掉重加。这里替用户删掉，之后由授权框重新建一条。
///
/// 只在从 `.app` 启动时做，终端里跑的二进制不是这个 bundle id，不会碰别人的授权。
/// 返回是否真的清掉了条目。
pub fn clear_stale_accessibility_entry() -> bool {
    if !running_from_app_bundle() {
        return false;
    }
    Command::new("tccutil")
        .args(["reset", "Accessibility", BUNDLE_ID])
        .output()
        .is_ok_and(|out| out.status.success())
}

/// 没有授权时弹出系统的「辅助功能」授权框（带「打开系统设置」按钮）。返回当前是否已授权。
pub fn request_accessibility() -> bool {
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        static kAXTrustedCheckOptionPrompt: *const c_void;
        static kCFBooleanTrue: *const c_void;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            count: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *const c_void;
        fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
    }
    unsafe {
        let keys = [kAXTrustedCheckOptionPrompt];
        let values = [kCFBooleanTrue];
        let options = CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        );
        let trusted = AXIsProcessTrustedWithOptions(options);
        if !options.is_null() {
            CFRelease(options);
        }
        trusted
    }
}

pub(crate) fn event_flags(mods: Mods) -> u64 {
    (if mods.super_key {
        EVENT_FLAG_COMMAND
    } else {
        0
    }) | (if mods.shift { EVENT_FLAG_SHIFT } else { 0 })
        | (if mods.alt { EVENT_FLAG_OPTION } else { 0 })
        | (if mods.ctrl { EVENT_FLAG_CONTROL } else { 0 })
}

/// 修饰键按下的顺序。松开时反过来。
pub(crate) fn modifier_keycodes(mods: Mods) -> Vec<u16> {
    let mut keys = Vec::new();
    if mods.ctrl {
        keys.push(VK_CONTROL);
    }
    if mods.alt {
        keys.push(VK_OPTION);
    }
    if mods.shift {
        keys.push(VK_SHIFT);
    }
    if mods.super_key {
        keys.push(VK_COMMAND);
    }
    keys
}

/// `(键码, 是否按下, 事件标志)`。修饰键单独按下再松开，避免只改 V 的标志被对方忽略。
pub(crate) fn key_steps(keycode: u16, mods: Mods) -> Vec<(u16, bool, u64)> {
    let flags = event_flags(mods);
    let modifiers = modifier_keycodes(mods);
    let mut steps = Vec::with_capacity(modifiers.len() * 2 + 2);
    for &key in &modifiers {
        steps.push((key, true, flags));
    }
    steps.push((keycode, true, flags));
    steps.push((keycode, false, flags));
    for &key in modifiers.iter().rev() {
        steps.push((key, false, 0));
    }
    steps
}

/// 把一次按键组合发给打开面板之前的那个进程，而不是发给“此刻在前台的应用”。
pub fn send_key(spec: &HotkeySpec) -> Result<()> {
    // 未授权时 CGEventPost 不报错，只是静默丢弃事件，所以要先检查，并把授权框弹出来。
    if !accessibility_trusted() {
        request_accessibility();
        anyhow::bail!(
            "没有「辅助功能」授权，无法自动粘贴；内容已在剪切板中，可手动 ⌘V。请在「系统设置 → 隐私与安全性 → 辅助功能」里允许 Cliptray"
        );
    }
    let keycode = carbon_keycode(&spec.key)
        .ok_or_else(|| anyhow!("macOS 没有对应的键位: {}", spec.key))? as u16;
    let saved = PASTE_TARGET.load(Ordering::Relaxed);
    let target = if saved > 0 {
        Some(saved)
    } else {
        front_process()
            .filter(|front| !front.ours)
            .map(|front| front.pid)
    };
    let Some(pid) = target else {
        anyhow::bail!("没有记下要粘贴进去的应用，内容已在剪切板中，可手动粘贴");
    };
    // 点击会让菜单栏面板变成前台。按键若广播给“当前前台”，就会打在 Cliptray 自己身上。
    settle_on_target(pid);
    post_steps(pid, &key_steps(keycode, spec.mods))
}

fn post_steps(pid: i32, steps: &[(u16, bool, u64)]) -> Result<()> {
    let source = unsafe { CGEventSourceCreate(HID_SYSTEM_STATE) };
    if !source.is_null() {
        // 和这次点击共用事件源时，系统会在点击后约 0.25 秒内丢掉注入的按键。
        unsafe { CGEventSourceSetLocalEventsSuppressionInterval(source, 0.0) };
    }
    let posted = post_steps_with(source, pid, steps);
    if !source.is_null() {
        unsafe { CFRelease(source) };
    }
    posted
}

fn post_steps_with(source: *mut c_void, pid: i32, steps: &[(u16, bool, u64)]) -> Result<()> {
    let base = unsafe { clock_gettime_nsec_np(CLOCK_UPTIME_RAW) };
    for (i, (keycode, down, flags)) in steps.iter().copied().enumerate() {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(8));
        }
        let event = unsafe { CGEventCreateKeyboardEvent(source, keycode, down) };
        anyhow::ensure!(!event.is_null(), "CGEventCreateKeyboardEvent 失败");
        unsafe {
            CGEventSetFlags(event, flags);
            // 时间戳为 0 的事件在较新的 macOS 上会被丢掉。
            CGEventSetTimestamp(event, base.saturating_add((i as u64) * 8_000_000));
            if pid > 0 {
                CGEventPostToPid(pid, event);
            } else {
                CGEventPost(SESSION_EVENT_TAP, event);
            }
            CFRelease(event);
        }
    }
    Ok(())
}

/// 前台应用的显示名，例如 “Google Chrome”。
pub struct FrontApp;

impl ActiveApp for FrontApp {
    fn current(&mut self) -> Option<String> {
        let asn = run("lsappinfo", &["front"])?;
        let info = run("lsappinfo", &["info", "-only", "name", asn.trim()])?;
        parse_lsappinfo_name(&info)
    }
}

fn run(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `lsappinfo info` 的第一行形如 `"Finder" ASN:0x0-0x23023: (in front)`。
pub(crate) fn parse_lsappinfo_name(info: &str) -> Option<String> {
    let rest = info.trim_start().strip_prefix('"')?;
    let name = &rest[..rest.find('"')?];
    (!name.is_empty()).then(|| name.to_owned())
}

/// 从 `lsappinfo info -only bundlepath` 的输出里取 `bundle path="..."`。
pub(crate) fn parse_bundle_path(info: &str) -> Option<PathBuf> {
    let rest = &info[info.find("bundle path=\"")? + "bundle path=\"".len()..];
    Some(PathBuf::from(&rest[..rest.find('"')?]))
}

/// 从 `.app` 包里导出 64 点的 PNG 图标。`lsappinfo` 按名字查只对正在运行的应用有效，
/// 守护进程在刚记录到该应用的复制时调用，此时它就在前台。
pub fn export_app_icon(app: &str, out: &Path) -> Result<bool> {
    let Some(bundle) =
        run("lsappinfo", &["info", "-only", "bundlepath", app]).and_then(|s| parse_bundle_path(&s))
    else {
        return Ok(false);
    };
    let plist = bundle.join("Contents/Info.plist");
    let Some(name) = run(
        "/usr/libexec/PlistBuddy",
        &["-c", "Print :CFBundleIconFile", &plist.to_string_lossy()],
    ) else {
        // 只用 Assets.car 提供图标的应用没有 CFBundleIconFile，这里不解析资源目录。
        return Ok(false);
    };
    let name = name.trim();
    let file = if Path::new(name).extension().is_some() {
        name.to_owned()
    } else {
        format!("{name}.icns")
    };
    let icns = bundle.join("Contents/Resources").join(file);
    if !icns.is_file() {
        return Ok(false);
    }
    let status = Command::new("sips")
        .args(["-s", "format", "png", "-Z", "64"])
        .arg(&icns)
        .arg("--out")
        .arg(out)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .context("运行 sips 失败")?;
    anyhow::ensure!(status.success(), "sips 转换图标失败: {}", icns.display());
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsappinfo_output_parsing() {
        let info = "\"Google Chrome\" ASN:0x0-0x1d01d: (in front) \n    bundleID=[ NULL ] \n";
        assert_eq!(parse_lsappinfo_name(info).as_deref(), Some("Google Chrome"));
        assert_eq!(parse_lsappinfo_name("[ NULL ]  ASN:0x0-0x1: "), None);
        let info = "[ NULL ]  ASN:0x0-0x23023: (in front) \n    bundle path=\"/System/Library/CoreServices/Finder.app\"\n";
        assert_eq!(
            parse_bundle_path(info),
            Some(PathBuf::from("/System/Library/CoreServices/Finder.app"))
        );
        assert_eq!(parse_bundle_path("bundle path=[ NULL ]"), None);
    }

    #[test]
    fn front_app_and_icon_export_work_on_this_machine() {
        let name = FrontApp.current().expect("lsappinfo 应能返回前台应用");
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("finder.png");
        // Finder 总在运行，而且用 icns 提供图标。
        assert!(
            export_app_icon("Finder", &out).unwrap(),
            "前台应用是 {name}"
        );
        let img = image::open(&out).unwrap();
        assert!(img.width() <= 64 && img.width() >= 32);
    }

    #[test]
    fn preferred_language_matches_defaults() {
        let out = Command::new("defaults")
            .args(["read", "-g", "AppleLanguages"])
            .output()
            .unwrap();
        let listed = String::from_utf8_lossy(&out.stdout);
        let first = listed.split('"').nth(1).expect("AppleLanguages 至少有一项");
        assert_eq!(preferred_language().as_deref(), Some(first));
    }

    #[test]
    fn cliptray_itself_is_not_a_paste_target() {
        assert!(is_our_process(Some("com.cliptray.app"), None));
        assert!(is_our_process(None, Some("cliptray")));
        assert!(is_our_process(None, Some("cliptray-launcher")));
        assert!(!is_our_process(
            Some("com.google.Chrome"),
            Some("Google Chrome")
        ));
        assert!(!is_our_process(None, Some("Terminal")));
        assert!(!is_our_process(None, None));
    }

    #[test]
    fn front_process_has_a_pid() {
        let front = front_process().expect("NSWorkspace 应能返回前台应用");
        assert!(front.pid > 0);
    }

    #[test]
    fn test_binary_is_not_treated_as_an_app_bundle() {
        // 测试二进制在 target/ 下；这里若判成 .app，测试就会去动真实的授权。
        assert!(!running_from_app_bundle());
    }

    #[test]
    fn command_v_presses_command_around_v() {
        let spec: HotkeySpec = "super+v".parse().unwrap();
        let steps = key_steps(carbon_keycode("v").unwrap() as u16, spec.mods);
        assert_eq!(
            steps,
            vec![
                (0x37, true, EVENT_FLAG_COMMAND),
                (0x09, true, EVENT_FLAG_COMMAND),
                (0x09, false, EVENT_FLAG_COMMAND),
                (0x37, false, 0),
            ]
        );
    }

    #[test]
    fn paste_flags_match_modifiers() {
        assert_eq!(
            event_flags("super+v".parse::<HotkeySpec>().unwrap().mods),
            EVENT_FLAG_COMMAND
        );
        assert_eq!(
            event_flags("ctrl+shift+v".parse::<HotkeySpec>().unwrap().mods),
            EVENT_FLAG_CONTROL | EVENT_FLAG_SHIFT
        );
    }

    #[test]
    fn shift_cmd_c_is_the_c_key_with_shift_and_command() {
        let spec: HotkeySpec = "shift+cmd+c".parse().unwrap();
        assert_eq!(carbon_keycode(&spec.key), Some(0x08));
        assert_eq!(carbon_modifiers(spec.mods), SHIFT | CMD);
    }

    #[test]
    fn every_parsable_key_has_a_keycode() {
        let keys = [
            "a",
            "b",
            "c",
            "d",
            "e",
            "f",
            "g",
            "h",
            "i",
            "j",
            "k",
            "l",
            "m",
            "n",
            "o",
            "p",
            "q",
            "r",
            "s",
            "t",
            "u",
            "v",
            "w",
            "x",
            "y",
            "z",
            "0",
            "1",
            "2",
            "3",
            "4",
            "5",
            "6",
            "7",
            "8",
            "9",
            "space",
            "enter",
            "esc",
            "tab",
            "insert",
            "delete",
            "backspace",
            "up",
            "down",
            "left",
            "right",
            "home",
            "end",
            "pageup",
            "pagedown",
            "f1",
            "f2",
            "f3",
            "f4",
            "f5",
            "f6",
            "f7",
            "f8",
            "f9",
            "f10",
            "f11",
            "f12",
            "`",
            "-",
            "=",
            "[",
            "]",
            "\\",
            ";",
            "'",
            ",",
            ".",
            "/",
        ];
        for key in keys {
            let spec: HotkeySpec = format!("super+{key}")
                .parse()
                .unwrap_or_else(|e| panic!("{key}: {e}"));
            assert_eq!(spec.key, key);
            assert!(carbon_keycode(key).is_some(), "{key}");
        }
    }
}
