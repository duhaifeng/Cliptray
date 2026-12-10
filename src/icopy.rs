//! 从 iCopy 的 `data.sqlite` 导入剪切板历史。
//!
//! iCopy 1.3.4 的 `t_data.data` 是 `PasteModel` 的 NSKeyedArchiver（二进制 plist）。
//! 本机库里读到的 `pastetype`：0 纯文本、1 富文本（`public.html`）、2 图片、4 文件、6 文件夹。
//! 3 和 5 在这份库里没有出现。二进制里有 “PDF”“Mutil file (folder)” 文案，
//! 文件类查询会绑定三种 `pastetype`，因此 3 按单个文件、5 按多个文件处理。
//! 富文本的 HTML 在归档的 `data` 字段里，是 Apple Compression 的 LZFSE 流（`bvx-` / `bvxn` / `bvx2`）。
//! 文件路径经常是 `file:///.file/id=` 文件引用，只在 macOS 上能还原成真实路径。

use std::io::Cursor;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use plist::{Dictionary, Value};
use rusqlite::{Connection, OptionalExtension};

use crate::model::{Item, strip_style_marks};
use crate::store::{IMAGE_DIR, Store};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportReport {
    pub inserted: usize,
    pub skipped: usize,
    pub failed: usize,
    pub failures: Vec<String>,
}

/// 本机 Mac App Store 版 iCopy 的数据目录。没有 `data.sqlite` 时返回 `None`。
pub fn default_documents_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let dir = PathBuf::from(home).join("Library/Containers/cn.better365.iCopy/Data/Documents");
    if dir.join("data.sqlite").is_file() {
        Some(dir)
    } else {
        None
    }
}

/// 把 `source`（`data.sqlite` 或它所在的目录）里的历史写入 `store`。
/// 已有的相同内容不改时间；收藏会补上，不会被取消。
pub fn import(store: &mut Store, source: &Path) -> Result<ImportReport> {
    let (sqlite, documents) = locate(source)?;
    // 不在 iCopy 的目录里打开。WAL 库会在旁边建 `-shm`，容器目录经常不允许写入，
    // SQLite 就报 error 14。拷到临时目录再读，也不锁住 iCopy 正在用的库。
    let snapshot = DbSnapshot::create()?;
    snapshot.populate(&sqlite)?;
    let conn = Connection::open(snapshot.copied(&sqlite))
        .with_context(|| format!("打开 iCopy 数据库失败: {}", sqlite.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let has_table = conn
        .query_row(
            "select 1 from sqlite_master where type = 'table' and name = 't_data'",
            [],
            |_| Ok(1),
        )
        .optional()?;
    if has_table.is_none() {
        bail!("这不是 iCopy 的 data.sqlite（没有 t_data）");
    }

    let mut stmt = conn.prepare(
        "select id, pastetype, sourcetype, text, filepath, createtime, data, favorite
         from t_data order by createtime asc, id asc",
    )?;
    let rows = stmt.query_map([], RawRow::from_sql)?;
    let mut report = ImportReport {
        inserted: 0,
        skipped: 0,
        failed: 0,
        failures: Vec::new(),
    };
    for row in rows {
        // 某一行类型异常不应让已经读到的历史全部作废。
        let row = match row {
            Ok(row) => row,
            Err(e) => {
                report.failed += 1;
                if report.failures.len() < 8 {
                    report.failures.push(format!("读取失败: {e}"));
                }
                continue;
            }
        };
        match convert(store, &documents, &row) {
            Ok(item) => {
                if store.insert_if_absent(&item)? {
                    report.inserted += 1;
                } else {
                    report.skipped += 1;
                }
            }
            Err(e) => {
                report.failed += 1;
                if report.failures.len() < 8 {
                    report.failures.push(format!("#{} {e}", row.id));
                }
            }
        }
    }
    Ok(report)
}

/// iCopy 数据库的一份临时拷贝。连接关掉之后再删，避免还拿着文件就把目录清掉。
struct DbSnapshot {
    dir: PathBuf,
}

impl DbSnapshot {
    fn create() -> Result<Self> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("cliptray-icopy-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&dir).with_context(|| format!("无法创建临时目录 {}", dir.display()))?;
        Ok(DbSnapshot { dir })
    }

    fn populate(&self, sqlite: &Path) -> Result<()> {
        let name = sqlite.file_name().context("iCopy 数据库路径没有文件名")?;
        copy_db_file(sqlite, &self.dir.join(name))?;
        // `-shm` 是锁和索引，不能跟着拷；WAL 和回滚日志要一起拷，否则会丢还没写回的记录。
        for suffix in ["-wal", "-journal"] {
            let src = sidecar(sqlite, suffix);
            if src.is_file() {
                let mut dest_name = name.to_os_string();
                dest_name.push(suffix);
                copy_db_file(&src, &self.dir.join(dest_name))?;
            }
        }
        Ok(())
    }

    fn copied(&self, sqlite: &Path) -> PathBuf {
        self.dir.join(sqlite.file_name().unwrap_or_default())
    }
}

impl Drop for DbSnapshot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn sidecar(sqlite: &Path, suffix: &str) -> PathBuf {
    let mut name = sqlite.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    sqlite.with_file_name(name)
}

fn copy_db_file(from: &Path, to: &Path) -> Result<()> {
    match std::fs::copy(from, to) {
        Ok(_) => Ok(()),
        Err(err) => Err(open_error(from, &err)),
    }
}

fn open_error(path: &Path, err: &std::io::Error) -> anyhow::Error {
    let mut msg = format!("打开 iCopy 数据库失败: {}: {err}", path.display());
    if cfg!(target_os = "macos") && err.kind() == std::io::ErrorKind::PermissionDenied {
        msg.push_str(
            "\nmacOS 不允许 Cliptray 读取这个目录。请打开「系统设置 → 隐私与安全性 → 完全磁盘访问权限」，加入 Cliptray 并打开开关，然后重新导入。\n\
             macOS blocked access to this folder. In System Settings → Privacy & Security → Full Disk Access, enable Cliptray, then import again.",
        );
    }
    anyhow::anyhow!(msg)
}

fn locate(source: &Path) -> Result<(PathBuf, PathBuf)> {
    let sqlite = if source.is_dir() {
        source.join("data.sqlite")
    } else {
        source.to_owned()
    };
    if !sqlite.is_file() {
        bail!("没有找到 iCopy 的 data.sqlite: {}", sqlite.display());
    }
    let documents = sqlite
        .parent()
        .map(Path::to_owned)
        .context("无法确定 data.sqlite 所在目录")?;
    Ok((sqlite, documents))
}

struct RawRow {
    id: i64,
    pastetype: i64,
    sourcetype: String,
    text: String,
    filepath: String,
    created: f64,
    data: Vec<u8>,
    favorite: bool,
}

impl RawRow {
    fn from_sql(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        // iCopy 把 `text` 列声明成 `string`，SQLite 因此用 NUMERIC 亲和。
        // 纯数字的剪切板内容会存成整数，不能按文本去读。
        Ok(RawRow {
            id: r.get(0)?,
            pastetype: sql_i64(r, 1)?.unwrap_or(-1),
            sourcetype: sql_string(r, 2)?,
            text: sql_string(r, 3)?,
            filepath: sql_string(r, 4)?,
            created: sql_f64(r, 5)?,
            data: sql_blob(r, 6)?,
            favorite: sql_i64(r, 7)?.unwrap_or(0) != 0,
        })
    }
}

fn sql_string(r: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<String> {
    use rusqlite::types::ValueRef;
    Ok(match r.get_ref(idx)? {
        ValueRef::Null => String::new(),
        ValueRef::Integer(v) => v.to_string(),
        ValueRef::Real(v) => v.to_string(),
        ValueRef::Text(v) => String::from_utf8_lossy(v).into_owned(),
        ValueRef::Blob(v) => String::from_utf8_lossy(v).into_owned(),
    })
}

fn sql_i64(r: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Option<i64>> {
    use rusqlite::types::ValueRef;
    Ok(match r.get_ref(idx)? {
        ValueRef::Null => None,
        ValueRef::Integer(v) => Some(v),
        ValueRef::Real(v) => Some(v as i64),
        ValueRef::Text(v) => std::str::from_utf8(v).ok().and_then(|s| s.parse().ok()),
        ValueRef::Blob(_) => None,
    })
}

fn sql_f64(r: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<f64> {
    use rusqlite::types::ValueRef;
    Ok(match r.get_ref(idx)? {
        ValueRef::Null => 0.0,
        ValueRef::Integer(v) => v as f64,
        ValueRef::Real(v) => v,
        ValueRef::Text(v) => std::str::from_utf8(v)
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0),
        ValueRef::Blob(_) => 0.0,
    })
}

fn sql_blob(r: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Vec<u8>> {
    use rusqlite::types::ValueRef;
    Ok(match r.get_ref(idx)? {
        ValueRef::Null => Vec::new(),
        ValueRef::Blob(v) | ValueRef::Text(v) => v.to_vec(),
        ValueRef::Integer(_) | ValueRef::Real(_) => Vec::new(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KindHint {
    Text,
    Rich,
    Image,
    File,
    Folder,
    Files,
    Unknown,
}

fn classify(type_id: i64) -> KindHint {
    match type_id {
        0 => KindHint::Text,
        1 => KindHint::Rich,
        2 => KindHint::Image,
        // 3 在采样库里没有。iCopy 二进制里文件类旁边有 “PDF”，按单个文件导入。
        3 | 4 => KindHint::File,
        // 5 是文件类三种类型里没被采样到的那一种，对应“多个文件(夹)”。
        5 => KindHint::Files,
        6 => KindHint::Folder,
        _ => KindHint::Unknown,
    }
}

fn uti_hint(uti: &str) -> KindHint {
    match uti {
        "public.html" | "public.rtf" => KindHint::Rich,
        "public.utf8-plain-text" | "public.plain-text" | "public.utf16-plain-text" => {
            KindHint::Text
        }
        "public.png" | "public.tiff" | "public.jpeg" | "public.jpg" | "public.bmp"
        | "com.microsoft.bmp" => KindHint::Image,
        "public.file-url" => KindHint::File,
        _ => KindHint::Unknown,
    }
}

struct Parsed {
    objects: Vec<Value>,
    root: Dictionary,
}

fn decode_archive(bytes: &[u8]) -> Option<Parsed> {
    if !bytes.starts_with(b"bplist") {
        return None;
    }
    let value = Value::from_reader(Cursor::new(bytes)).ok()?;
    let doc = value.into_dictionary()?;
    let objects = doc.get("$objects")?.as_array()?.clone();
    let root_index = doc
        .get("$top")?
        .as_dictionary()?
        .get("root")?
        .as_uid()?
        .get() as usize;
    let root = objects.get(root_index)?.as_dictionary()?.clone();
    Some(Parsed { objects, root })
}

fn resolve<'a>(objects: &'a [Value], value: &'a Value) -> &'a Value {
    if let Some(uid) = value.as_uid() {
        let index = uid.get() as usize;
        if let Some(found) = objects.get(index) {
            return found;
        }
    }
    value
}

fn string_at(objects: &[Value], dict: &Dictionary, key: &str) -> Option<String> {
    let value = resolve(objects, dict.get(key)?);
    let text = value.as_string()?;
    if text.is_empty() || text == "$null" {
        None
    } else {
        Some(text.to_owned())
    }
}

fn data_bytes(objects: &[Value], value: &Value) -> Option<Vec<u8>> {
    let value = resolve(objects, value);
    if let Some(bytes) = value.as_data() {
        return Some(bytes.to_vec());
    }
    let dict = value.as_dictionary()?;
    let inner = resolve(objects, dict.get("NS.data")?);
    inner.as_data().map(|bytes| bytes.to_vec())
}

fn collect_paths(objects: &[Value], value: &Value, out: &mut Vec<String>, depth: u32) {
    if depth > 6 {
        return;
    }
    let value = resolve(objects, value);
    if let Some(text) = value.as_string() {
        if !text.is_empty() && text != "$null" {
            out.push(text.to_owned());
        }
        return;
    }
    if let Some(items) = value.as_array() {
        for item in items {
            collect_paths(objects, item, out, depth + 1);
        }
        return;
    }
    let Some(dict) = value.as_dictionary() else {
        return;
    };
    if let Some(items) = dict.get("NS.objects") {
        collect_paths(objects, items, out, depth + 1);
        return;
    }
    if let Some(path) = dict.get("filePath") {
        collect_paths(objects, path, out, depth + 1);
    }
}

fn clean_app(name: &str, uti: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() || name == "$null" || name == uti || name.starts_with("public.") {
        None
    } else {
        Some(name.to_owned())
    }
}

fn inflate_html(bytes: &[u8]) -> Option<String> {
    let plain = if bytes.starts_with(b"bvx") {
        let mut out = Vec::new();
        lzfse_rust::decode_bytes(bytes, &mut out).ok()?;
        String::from_utf8(out).ok()?
    } else {
        String::from_utf8(bytes.to_vec()).ok()?
    };
    if plain.trim().is_empty() {
        None
    } else {
        Some(plain)
    }
}

fn convert(store: &Store, documents: &Path, row: &RawRow) -> Result<Item> {
    let parsed = decode_archive(&row.data);
    let source = parsed
        .as_ref()
        .and_then(|parsed| string_at(&parsed.objects, &parsed.root, "sourceAppName"))
        .and_then(|name| clean_app(&name, &row.sourcetype));
    let archive_text = parsed
        .as_ref()
        .and_then(|parsed| string_at(&parsed.objects, &parsed.root, "text"))
        .unwrap_or_default();
    let text = if archive_text.is_empty() {
        row.text.clone()
    } else {
        archive_text
    };
    let mut paths = Vec::new();
    if let Some(parsed) = &parsed {
        if let Some(children) = parsed.root.get("children") {
            collect_paths(&parsed.objects, children, &mut paths, 0);
        }
        if paths.is_empty()
            && let Some(path) = string_at(&parsed.objects, &parsed.root, "filePath")
        {
            paths.push(path);
        }
    }
    if paths.is_empty() && !row.filepath.is_empty() {
        paths.push(row.filepath.clone());
    }

    let hint = match classify(row.pastetype) {
        KindHint::Unknown => uti_hint(&row.sourcetype),
        hint => hint,
    };
    let html = if hint == KindHint::Rich {
        parsed.as_ref().and_then(|parsed| {
            parsed
                .root
                .get("data")
                .and_then(|value| data_bytes(&parsed.objects, value))
                .and_then(|bytes| inflate_html(&bytes))
        })
    } else {
        None
    };
    let created = if row.created.is_finite() {
        row.created
    } else {
        0.0
    };

    match hint {
        KindHint::Image => image_item(store, documents, &paths, source, created, row.favorite),
        KindHint::Text => text_item(&text, None, source, created, row.favorite),
        KindHint::Rich => text_item(&text, html.as_deref(), source, created, row.favorite),
        KindHint::File | KindHint::Folder | KindHint::Files => {
            file_item(&paths, hint, source, created, row.favorite)
        }
        KindHint::Unknown if paths.len() > 1 => {
            file_item(&paths, KindHint::Files, source, created, row.favorite)
        }
        KindHint::Unknown if !paths.is_empty() => {
            file_item(&paths, KindHint::File, source, created, row.favorite)
        }
        KindHint::Unknown => text_item(&text, None, source, created, row.favorite),
    }
}

fn text_item(
    text: &str,
    html: Option<&str>,
    source: Option<String>,
    created: f64,
    favorite: bool,
) -> Result<Item> {
    let html = html
        .map(str::trim)
        .filter(|html| !html.is_empty())
        .map(str::to_owned);
    let mut plain = text.to_owned();
    if plain.is_empty()
        && let Some(html) = &html
    {
        plain = strip_style_marks(html);
    }
    if plain.is_empty() && html.is_none() {
        bail!("没有文本");
    }
    if plain.is_empty() {
        plain = html.clone().unwrap_or_default();
    }
    let mut item = Item::text(plain, html, source, created);
    item.favorite = favorite;
    Ok(item)
}

fn image_item(
    store: &Store,
    documents: &Path,
    paths: &[String],
    source: Option<String>,
    created: f64,
    favorite: bool,
) -> Result<Item> {
    let raw = paths.first().context("没有图片路径")?;
    let path = locate_image(raw, documents)?;
    // iCopy 把 TIFF、BMP 也存成 `.png` 文件名，所以按文件头判断格式，不看扩展名。
    let image = image::ImageReader::open(&path)
        .with_context(|| format!("无法读取图片 {}", path.display()))?
        .with_guessed_format()
        .with_context(|| format!("无法识别图片 {}", path.display()))?
        .decode()
        .with_context(|| format!("无法解码图片 {}", path.display()))?
        .into_rgba8();
    let (width, height) = image.dimensions();
    let (name, digest) = store.save_png(image.as_raw(), width, height)?;
    let mut item = Item::image(name, (width, height), digest, source, created);
    item.favorite = favorite;
    Ok(item)
}

fn locate_image(raw: &str, documents: &Path) -> Result<PathBuf> {
    let stored = materialize_path(raw);
    if stored.is_empty() {
        bail!("没有图片路径");
    }
    let path = PathBuf::from(&stored);
    if path.is_file() {
        return Ok(path);
    }
    if let Some(name) = path.file_name() {
        let alt = documents.join(IMAGE_DIR).join(name);
        if alt.is_file() {
            return Ok(alt);
        }
    }
    bail!("找不到图片 {}", path.display())
}

fn file_item(
    raw_paths: &[String],
    hint: KindHint,
    source: Option<String>,
    created: f64,
    favorite: bool,
) -> Result<Item> {
    let paths: Vec<String> = raw_paths
        .iter()
        .map(|path| materialize_path(path))
        .filter(|path| !path.is_empty())
        .collect();
    if paths.is_empty() {
        bail!("没有文件路径");
    }
    let is_dir = paths.len() == 1 && (hint == KindHint::Folder || Path::new(&paths[0]).is_dir());
    let mut item = Item::files(paths, is_dir, source, created);
    item.favorite = favorite;
    Ok(item)
}

/// 把 iCopy 记下的路径变成 Cliptray 能存的路径。
/// `file://` 会还原成 POSIX 路径；`/.file/id=` 在 macOS 上尽量解析成真实路径。
fn materialize_path(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    if let Some(posix) = file_url_to_posix(raw) {
        if posix.contains("/.file/id=")
            && let Some(resolved) = resolve_file_id(&posix)
        {
            return resolved;
        }
        return posix;
    }
    raw.to_owned()
}

fn file_url_to_posix(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    Some(percent_decode(rest))
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(value) = u8::from_str_radix(hex, 16) {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(target_os = "macos")]
fn resolve_file_id(posix: &str) -> Option<String> {
    let url = format!("file://{posix}");
    cf_file_path(&url).filter(|path| !path.is_empty() && !path.contains("/.file/id="))
}

#[cfg(not(target_os = "macos"))]
fn resolve_file_id(_posix: &str) -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
fn cf_file_path(url: &str) -> Option<String> {
    use std::ffi::{CStr, c_char, c_void};

    const UTF8: u32 = 0x0800_0100;

    unsafe extern "C" {
        fn CFURLCreateWithBytes(
            allocator: *const c_void,
            bytes: *const u8,
            length: isize,
            encoding: u32,
            base: *const c_void,
        ) -> *const c_void;
        fn CFURLCreateFilePathURL(
            allocator: *const c_void,
            url: *const c_void,
            error: *mut *const c_void,
        ) -> *const c_void;
        fn CFURLCopyFileSystemPath(url: *const c_void, style: isize) -> *const c_void;
        fn CFStringGetLength(string: *const c_void) -> isize;
        fn CFStringGetCString(
            string: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> bool;
        fn CFRelease(value: *const c_void);
    }

    unsafe {
        let created = CFURLCreateWithBytes(
            std::ptr::null(),
            url.as_ptr(),
            url.len() as isize,
            UTF8,
            std::ptr::null(),
        );
        if created.is_null() {
            return None;
        }
        let path_url = CFURLCreateFilePathURL(std::ptr::null(), created, std::ptr::null_mut());
        CFRelease(created);
        if path_url.is_null() {
            return None;
        }
        let string = CFURLCopyFileSystemPath(path_url, 0);
        CFRelease(path_url);
        if string.is_null() {
            return None;
        }
        let length = CFStringGetLength(string);
        let cap = (length.max(0) as usize) * 4 + 1;
        let mut buf = vec![0u8; cap];
        let ok = CFStringGetCString(string, buf.as_mut_ptr() as *mut c_char, cap as isize, UTF8);
        CFRelease(string);
        if !ok {
            return None;
        }
        CStr::from_ptr(buf.as_ptr() as *const c_char)
            .to_str()
            .ok()
            .map(str::to_owned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plist::Uid;
    use rusqlite::params;

    fn html_lzfse() -> Vec<u8> {
        const HEX: &str =
            "6276782d180000003c6d65746120636861727365743d277574662d38273e686962767824";
        (0..HEX.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&HEX[i..i + 2], 16).unwrap())
            .collect()
    }

    struct Arch {
        objects: Vec<Value>,
    }

    impl Arch {
        fn new() -> Self {
            Arch {
                objects: vec![Value::String("$null".into()), Value::String(String::new())],
            }
        }

        fn obj(&mut self, value: Value) -> Value {
            let index = self.objects.len() as u64;
            self.objects.push(value);
            Value::Uid(Uid::new(index))
        }

        fn finish(mut self, root: Dictionary) -> Vec<u8> {
            self.objects[1] = Value::Dictionary(root);
            let mut top = Dictionary::new();
            top.insert("root".into(), Value::Uid(Uid::new(1)));
            let mut doc = Dictionary::new();
            doc.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
            doc.insert("$version".into(), Value::from(100_000_i64));
            doc.insert("$top".into(), Value::Dictionary(top));
            doc.insert("$objects".into(), Value::Array(self.objects));
            let mut buf = Vec::new();
            Value::Dictionary(doc).to_writer_binary(&mut buf).unwrap();
            buf
        }
    }

    fn icopy_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(dir.path().join("data.sqlite")).unwrap();
        conn.execute_batch(
            "create table t_data (
                id integer primary key autoincrement,
                pastetype integer,
                sourcetype string,
                text string,
                filepath string,
                createtime double,
                data blob,
                favorite integer
            );",
        )
        .unwrap();
        (dir, conn)
    }

    fn insert_row(
        conn: &Connection,
        pastetype: i64,
        uti: &str,
        text: &str,
        filepath: &str,
        created: f64,
        data: &[u8],
        favorite: i64,
    ) {
        conn.execute(
            "insert into t_data (pastetype, sourcetype, text, filepath, createtime, data, favorite)
             values (?, ?, ?, ?, ?, ?, ?)",
            params![pastetype, uti, text, filepath, created, data, favorite],
        )
        .unwrap();
    }

    #[test]
    fn apple_lzfse_blocks_decode() {
        let mut out = Vec::new();
        lzfse_rust::decode_bytes(
            include_bytes!("../tests/fixtures/icopy-bvxn.lzfse"),
            &mut out,
        )
        .unwrap();
        assert_eq!(out, "<p>hello world</p>".repeat(200).into_bytes());

        out.clear();
        lzfse_rust::decode_bytes(
            include_bytes!("../tests/fixtures/icopy-bvx2.lzfse"),
            &mut out,
        )
        .unwrap();
        let expect: String = (0..500)
            .map(|i| format!("<div class=\"c{i}\">row {i} of clipboard html</div>"))
            .collect();
        assert_eq!(out, expect.into_bytes());
    }

    #[test]
    fn imports_text_rich_text_files_and_skips_duplicates() {
        let (dir, conn) = icopy_db();
        let mut arch = Arch::new();
        let source = arch.obj(Value::String("Notes".into()));
        let text = arch.obj(Value::String("hello icopy".into()));
        let mut root = Dictionary::new();
        root.insert("sourceAppName".into(), source);
        root.insert("text".into(), text);
        root.insert("filePath".into(), Value::Uid(Uid::new(0)));
        insert_row(
            &conn,
            0,
            "public.utf8-plain-text",
            "hello icopy",
            "",
            10.0,
            &arch.finish(root),
            0,
        );

        let mut arch = Arch::new();
        let source = arch.obj(Value::String("Safari".into()));
        let text = arch.obj(Value::String("hi".into()));
        let data = arch.obj(Value::Data(html_lzfse()));
        let mut root = Dictionary::new();
        root.insert("sourceAppName".into(), source);
        root.insert("text".into(), text);
        root.insert("data".into(), data);
        insert_row(
            &conn,
            1,
            "public.html",
            "hi",
            "",
            20.0,
            &arch.finish(root),
            1,
        );

        let mut arch = Arch::new();
        let source = arch.obj(Value::String("Finder".into()));
        let first = arch.obj(Value::String("/tmp/a%20file.txt".into()));
        let second = arch.obj(Value::String("file:///tmp/b%20c.txt".into()));
        let children = arch.obj(Value::Array(vec![first, second]));
        let mut root = Dictionary::new();
        root.insert("sourceAppName".into(), source);
        root.insert("children".into(), children);
        insert_row(
            &conn,
            5,
            "public.file-url",
            "",
            "",
            30.0,
            &arch.finish(root),
            0,
        );

        insert_row(
            &conn,
            4,
            "public.file-url",
            "",
            "file:///.file/id=1.2",
            40.0,
            &[],
            0,
        );
        insert_row(
            &conn,
            6,
            "public.file-url",
            "",
            "/tmp/missing-folder",
            50.0,
            &[],
            0,
        );
        drop(conn);

        let (_store_dir, mut store) = {
            let d = tempfile::tempdir().unwrap();
            let s = Store::open(d.path()).unwrap();
            (d, s)
        };
        let report = import(&mut store, dir.path()).unwrap();
        assert_eq!(report.inserted, 5, "{:?}", report.failures);
        assert_eq!(report.failed, 0);

        let items = store
            .query(&crate::store::Query {
                limit: 10,
                ..crate::store::Query::default()
            })
            .unwrap();
        assert_eq!(items.len(), 5);
        let text = items
            .iter()
            .find(|i| i.text.as_deref() == Some("hello icopy"))
            .unwrap();
        assert_eq!(text.kind, crate::model::ItemKind::Text);
        assert_eq!(text.source_app.as_deref(), Some("Notes"));
        assert!((text.created_at - 10.0).abs() < 0.001);

        let rich = items
            .iter()
            .find(|i| i.source_app.as_deref() == Some("Safari"))
            .unwrap();
        assert_eq!(rich.kind, crate::model::ItemKind::RichText);
        assert_eq!(rich.html.as_deref(), Some("<meta charset='utf-8'>hi"));
        assert!(rich.favorite);

        let files = items
            .iter()
            .find(|i| i.kind == crate::model::ItemKind::Files)
            .unwrap();
        assert_eq!(
            files.files,
            vec!["/tmp/a%20file.txt".to_owned(), "/tmp/b c.txt".to_owned()]
        );

        let unresolved = items
            .iter()
            .find(|i| i.files.iter().any(|p| p.contains("/.file/id=")))
            .unwrap();
        assert_eq!(unresolved.files, vec!["/.file/id=1.2".to_owned()]);
        assert_eq!(unresolved.kind, crate::model::ItemKind::File);

        let folder = items
            .iter()
            .find(|i| i.kind == crate::model::ItemKind::Folder)
            .unwrap();
        assert_eq!(folder.files, vec!["/tmp/missing-folder".to_owned()]);

        let again = import(&mut store, dir.path()).unwrap();
        assert_eq!(again.inserted, 0);
        assert_eq!(again.skipped, 5);
        assert!(store.get(rich.id).unwrap().unwrap().favorite);
    }

    #[test]
    fn imports_images_from_temp_files_including_tiff_named_png() {
        let (dir, conn) = icopy_db();
        let images = dir.path().join(IMAGE_DIR);
        std::fs::create_dir_all(&images).unwrap();
        let png = images.join("iCopy_plain.png");
        image::RgbaImage::from_pixel(2, 1, image::Rgba([9, 8, 7, 255]))
            .save_with_format(&png, image::ImageFormat::Png)
            .unwrap();
        let tiff = images.join("iCopy_odd.png");
        image::RgbaImage::from_pixel(1, 1, image::Rgba([1, 2, 3, 255]))
            .save_with_format(&tiff, image::ImageFormat::Tiff)
            .unwrap();

        let mut arch = Arch::new();
        let source = arch.obj(Value::String("Preview".into()));
        let path = arch.obj(Value::String("/gone/iCopy_plain.png".into()));
        let mut root = Dictionary::new();
        root.insert("sourceAppName".into(), source);
        root.insert("filePath".into(), path);
        insert_row(
            &conn,
            2,
            "public.png",
            "",
            "/gone/iCopy_plain.png",
            1.0,
            &arch.finish(root),
            0,
        );
        insert_row(
            &conn,
            2,
            "public.tiff",
            "",
            tiff.to_str().unwrap(),
            2.0,
            &[],
            0,
        );
        drop(conn);

        let store_dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(store_dir.path()).unwrap();
        let report = import(&mut store, dir.path()).unwrap();
        assert_eq!(report.inserted, 2, "{:?}", report.failures);
        let items = store
            .query(&crate::store::Query {
                limit: 10,
                ..crate::store::Query::default()
            })
            .unwrap();
        assert!(
            items
                .iter()
                .all(|i| i.kind == crate::model::ItemKind::Image)
        );
        let named = items
            .iter()
            .find(|i| i.source_app.as_deref() == Some("Preview"))
            .unwrap();
        let (pixels, w, h) = store
            .read_image(named.image_file.as_deref().unwrap())
            .unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(&pixels[..4], &[9, 8, 7, 255]);
    }

    #[test]
    fn imports_bmp_saved_with_a_png_name() {
        let (dir, conn) = icopy_db();
        let images = dir.path().join(IMAGE_DIR);
        std::fs::create_dir_all(&images).unwrap();
        let bmp = images.join("iCopy_bitmap.png");
        image::RgbaImage::from_pixel(1, 1, image::Rgba([4, 5, 6, 255]))
            .save_with_format(&bmp, image::ImageFormat::Bmp)
            .unwrap();
        insert_row(
            &conn,
            2,
            "public.png",
            "",
            bmp.to_str().unwrap(),
            1.0,
            &[],
            0,
        );
        drop(conn);

        let store_dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(store_dir.path()).unwrap();
        let report = import(&mut store, dir.path()).unwrap();
        assert_eq!(report.failed, 0, "{:?}", report.failures);
        assert_eq!(report.inserted, 1);
        let item = store.latest().unwrap().unwrap();
        let (pixels, w, h) = store.read_image(item.image_file.as_deref().unwrap()).unwrap();
        assert_eq!((w, h), (1, 1));
        assert_eq!(&pixels[..4], &[4, 5, 6, 255]);
    }

    #[test]
    fn favorite_on_a_later_duplicate_is_kept() {
        let (dir, conn) = icopy_db();
        insert_row(&conn, 0, "public.utf8-plain-text", "same", "", 1.0, &[], 0);
        insert_row(&conn, 0, "public.utf8-plain-text", "same", "", 2.0, &[], 1);
        drop(conn);
        let store_dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(store_dir.path()).unwrap();
        let report = import(&mut store, dir.path()).unwrap();
        assert_eq!((report.inserted, report.skipped), (1, 1));
        let item = store.latest().unwrap().unwrap();
        assert!(item.favorite);
        assert!((item.created_at - 1.0).abs() < 0.001);
    }

    #[test]
    fn numeric_text_column_is_imported_as_digits() {
        let (dir, conn) = icopy_db();
        conn.execute(
            "insert into t_data (pastetype, sourcetype, text, filepath, createtime, data, favorite)
             values (0, 'public.utf8-plain-text', 42, '', 3.0, x'', 0)",
            [],
        )
        .unwrap();
        drop(conn);
        let store_dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(store_dir.path()).unwrap();
        let report = import(&mut store, dir.path()).unwrap();
        assert_eq!(report.inserted, 1, "{:?}", report.failures);
        assert_eq!(store.latest().unwrap().unwrap().text.as_deref(), Some("42"));
    }

    #[test]
    fn wal_database_in_a_read_only_folder_still_imports() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("data.sqlite");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                true,
            )
            .unwrap();
            conn.execute_batch(
                "pragma journal_mode=wal;
                 pragma wal_autocheckpoint=0;
                 create table t_data (
                    id integer primary key autoincrement,
                    pastetype integer,
                    sourcetype string,
                    text string,
                    filepath string,
                    createtime double,
                    data blob,
                    favorite integer
                 );",
            )
            .unwrap();
            insert_row(
                &conn,
                0,
                "public.utf8-plain-text",
                "from-wal",
                "",
                1.0,
                &[],
                0,
            );
        }
        // 关掉连接后 WAL 还在，但 -shm 是临时锁文件。目录改成不可写，只读打开就建不出 -shm。
        let _ = std::fs::remove_file(dir.path().join("data.sqlite-shm"));
        let mut perms = std::fs::metadata(dir.path()).unwrap().permissions();
        perms.set_mode(0o555);
        std::fs::set_permissions(dir.path(), perms).unwrap();
        let _restore = RestoreMode(dir.path().to_owned());

        let store_dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(store_dir.path()).unwrap();
        let report = import(&mut store, dir.path()).unwrap();
        assert_eq!(report.inserted, 1, "{:?}", report.failures);
        assert_eq!(
            store.latest().unwrap().unwrap().text.as_deref(),
            Some("from-wal")
        );
    }

    struct RestoreMode(std::path::PathBuf);

    impl Drop for RestoreMode {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(&self.0) {
                let mut perms = meta.permissions();
                perms.set_mode(0o755);
                let _ = std::fs::set_permissions(&self.0, perms);
            }
        }
    }

    #[test]
    fn unreadable_database_mentions_full_disk_access() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("data.sqlite");
        std::fs::write(&db_path, b"not a database").unwrap();
        let mut perms = std::fs::metadata(&db_path).unwrap().permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&db_path, perms).unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(store_dir.path()).unwrap();
        let err = import(&mut store, dir.path()).unwrap_err();
        let mut restore = std::fs::metadata(&db_path).unwrap().permissions();
        restore.set_mode(0o644);
        std::fs::set_permissions(&db_path, restore).unwrap();
        let text = format!("{err:#}");
        assert!(
            text.contains("Permission denied") || text.contains("Operation not permitted"),
            "{text}"
        );
        #[cfg(target_os = "macos")]
        assert!(text.contains("Full Disk Access"), "{text}");
    }

    #[test]
    fn missing_database_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(store_dir.path()).unwrap();
        let err = import(&mut store, dir.path()).unwrap_err();
        assert!(err.to_string().contains("data.sqlite"));
    }
}
