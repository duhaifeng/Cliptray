//! SQLite 历史库。
//!
//! 表名与列名沿用 iCopy `data.sqlite` 的 `t_data`，并增量添加 `digest` 列用于去重。
//! `pastetype` 的数值与 `data` 列的序列化格式（这里是 JSON）是本项目自定的，**不能与 iCopy 的库直接互读**。
//! iCopy 的 `data` 是 NSKeyedArchiver，文件类型号也不同；导入走 `icopy::import`。
//! 图片以 PNG 文件保存在 `tempFiles/`，库里只记录文件名，目录布局仿照 iCopy。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params_from_iter, types::Value};

use crate::model::{Item, ItemKind, Tag, digest_parts};

pub const IMAGE_DIR: &str = "tempFiles";
pub const DB_FILE: &str = "data.sqlite";
/// 迁移旧表结构前留下的整库备份。
const BACKUP_FILE: &str = "data.sqlite.bak";

/// 文本列必须声明为 `text`：`string` 是数值亲和，`007123` 会被存成 `7123`，搜索就找不到。
const COLUMNS: &str = "(
    id integer primary key autoincrement,
    pastetype integer,
    sourcetype text,
    text text,
    filepath text,
    createtime double,
    data blob,
    favorite integer,
    digest text
)";

fn has_numeric_text_column(conn: &Connection) -> Result<bool> {
    let decl: String = conn.query_row(
        "select type from pragma_table_info('t_data') where name = 'text'",
        [],
        |r| r.get(0),
    )?;
    Ok(!decl.eq_ignore_ascii_case("text"))
}

/// 把旧库的文本列改成 `text`，并从 `data` 里的原文恢复。先整库备份，迁移本身在一个事务里。
fn migrate_text_columns(conn: &mut Connection, backup: &Path) -> Result<()> {
    if !backup.exists() {
        let tmp = backup.with_extension(format!("bak-{}", std::process::id()));
        let _ = fs::remove_file(&tmp);
        conn.execute("vacuum into ?", [tmp.to_string_lossy()])
            .context("备份 data.sqlite 失败")?;
        // 另一个进程先备份好了就留它那份，不能用迁移后的库盖掉。
        if fs::hard_link(&tmp, backup).is_err() && !backup.exists() {
            fs::rename(&tmp, backup)?;
        }
        let _ = fs::remove_file(&tmp);
    }
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    // 守护进程和面板可能同时打开，拿到写锁后再确认一次。
    if !has_numeric_text_column(&tx)? {
        return Ok(());
    }
    tx.execute_batch(&format!(
        "create table t_data_new {COLUMNS};
         insert into t_data_new
           select id, pastetype, sourcetype, text, filepath, createtime, data, favorite, digest
           from t_data;
         delete from sqlite_sequence where name = 't_data_new';
         insert into sqlite_sequence (name, seq)
           select 't_data_new', seq from sqlite_sequence where name = 't_data';
         drop table t_data;
         alter table t_data_new rename to t_data;"
    ))?;
    {
        let mut rows = tx.prepare("select id, createtime, favorite, data from t_data")?;
        let mut fix =
            tx.prepare("update t_data set sourcetype = ?, text = ?, filepath = ? where id = ?")?;
        for row in rows.query_map([], row_to_item)? {
            // 损坏的行保留原来的列值。
            if let Ok(Ok(item)) = row {
                fix.execute(rusqlite::params![
                    item.source_app.as_deref().unwrap_or_default(),
                    item.text.as_deref().unwrap_or_default(),
                    item.filepath_column(),
                    item.id,
                ])?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

pub fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Clone, Debug)]
pub struct Query {
    pub tag: Tag,
    pub text: Option<String>,
    pub offset: usize,
    pub limit: usize,
    /// 只返回晚于该时间的条目（收藏条目不受影响）。
    pub cutoff: Option<f64>,
}

impl Default for Query {
    fn default() -> Self {
        Query {
            tag: Tag::All,
            text: None,
            offset: 0,
            limit: 50,
            cutoff: None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum InsertOutcome {
    Inserted(i64),
    /// 内容已存在，仅把它提到最前。
    Bumped(i64),
}

impl InsertOutcome {
    pub fn id(&self) -> i64 {
        match self {
            Self::Inserted(id) | Self::Bumped(id) => *id,
        }
    }
}

pub struct Store {
    conn: Connection,
    root: PathBuf,
}

impl Store {
    pub fn open(root: &Path) -> Result<Self> {
        fs::create_dir_all(root.join(IMAGE_DIR))
            .with_context(|| format!("创建数据目录失败: {}", root.display()))?;
        let mut conn = Connection::open(root.join(DB_FILE)).context("打开 data.sqlite 失败")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // 守护进程与选择面板进程会同时访问，WAL 让读写互不阻塞。
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(&format!("create table if not exists t_data {COLUMNS}"))?;
        let has_digest = conn
            .prepare("pragma table_info(t_data)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|c| c == "digest");
        if !has_digest {
            conn.execute("alter table t_data add column digest text", [])?;
        }
        if has_numeric_text_column(&conn)? {
            migrate_text_columns(&mut conn, &root.join(BACKUP_FILE))
                .context("迁移 data.sqlite 失败")?;
        }
        conn.execute_batch(
            "create index if not exists idx_t_data_createtime on t_data (createtime);
             create index if not exists idx_t_data_digest on t_data (digest);",
        )?;
        Ok(Store {
            conn,
            root: root.to_owned(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn insert(&mut self, item: &Item) -> Result<InsertOutcome> {
        let existing: Option<i64> = self
            .conn
            .query_row(
                "select id from t_data where digest = ? limit 1",
                [&item.digest],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            self.touch(id, item.created_at)?;
            return Ok(InsertOutcome::Bumped(id));
        }
        self.write_new(item)?;
        Ok(InsertOutcome::Inserted(self.conn.last_insert_rowid()))
    }

    /// 导入用：内容已存在时不改时间，避免把已有记录挪到更早的位置。
    /// 若导入项是收藏而库里这条不是，则补上收藏。返回是否新插入。
    pub fn insert_if_absent(&mut self, item: &Item) -> Result<bool> {
        let existing: Option<(i64, i64)> = self
            .conn
            .query_row(
                "select id, favorite from t_data where digest = ? limit 1",
                [&item.digest],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((id, favorite)) = existing {
            if item.favorite && favorite == 0 {
                self.set_favorite(id, true)?;
            }
            return Ok(false);
        }
        self.write_new(item)?;
        Ok(true)
    }

    /// 导入 Cliptray 自己导出的记录。
    ///
    /// 同一条数据再次导入时不新增：先看内容摘要，再看导出文件里的 `id`。
    /// 目标库里这个 `id` 已经被别的内容占用时，改用新的 `id` 插入，避免覆盖。
    /// 返回是否新插入。已存在且这次是收藏时，会补上收藏。
    pub fn import_preserved(&mut self, item: &Item) -> Result<bool> {
        if item.digest.is_empty() {
            anyhow::bail!("条目 {} 没有标识", item.id);
        }
        let existing: Option<(i64, i64)> = self
            .conn
            .query_row(
                "select id, favorite from t_data where digest = ? limit 1",
                [&item.digest],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((id, favorite)) = existing {
            if item.favorite && favorite == 0 {
                self.set_favorite(id, true)?;
            }
            return Ok(false);
        }
        if item.id > 0 && self.get(item.id)?.is_some() {
            let mut fresh = item.clone();
            fresh.id = 0;
            self.write_new(&fresh)?;
            return Ok(true);
        }
        self.write_new(item)?;
        Ok(true)
    }

    /// 全部历史，按 `id` 从小到大。导出用。
    pub fn all_items(&self) -> Result<Vec<Item>> {
        let mut stmt = self
            .conn
            .prepare("select id, createtime, favorite, data from t_data order by id asc")?;
        let rows = stmt.query_map([], row_to_item)?;
        let mut out = Vec::new();
        for r in rows {
            match r? {
                Ok(item) => out.push(item),
                Err(e) => eprintln!("跳过损坏的历史条目: {e:#}"),
            }
        }
        Ok(out)
    }

    fn write_new(&self, item: &Item) -> Result<()> {
        let data = serde_json::to_vec(item)?;
        if item.id > 0 {
            self.conn.execute(
                "insert into t_data (id, pastetype, sourcetype, text, filepath, createtime, data, favorite, digest)
                 values (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                rusqlite::params![
                    item.id,
                    item.kind.as_i64(),
                    item.source_app.clone().unwrap_or_default(),
                    item.text.clone().unwrap_or_default(),
                    item.filepath_column(),
                    item.created_at,
                    data,
                    item.favorite as i64,
                    item.digest,
                ],
            )?;
        } else {
            self.conn.execute(
                "insert into t_data (pastetype, sourcetype, text, filepath, createtime, data, favorite, digest)
                 values (?, ?, ?, ?, ?, ?, ?, ?)",
                rusqlite::params![
                    item.kind.as_i64(),
                    item.source_app.clone().unwrap_or_default(),
                    item.text.clone().unwrap_or_default(),
                    item.filepath_column(),
                    item.created_at,
                    data,
                    item.favorite as i64,
                    item.digest,
                ],
            )?;
        }
        Ok(())
    }

    pub fn touch(&self, id: i64, now: f64) -> Result<()> {
        self.conn.execute(
            "update t_data set createtime = ? where id = ?",
            rusqlite::params![now, id],
        )?;
        Ok(())
    }

    pub fn set_favorite(&self, id: i64, favorite: bool) -> Result<()> {
        self.conn.execute(
            "update t_data set favorite = ? where id = ?",
            rusqlite::params![favorite as i64, id],
        )?;
        Ok(())
    }

    pub fn get(&self, id: i64) -> Result<Option<Item>> {
        self.conn
            .query_row(
                "select id, createtime, favorite, data from t_data where id = ?",
                [id],
                row_to_item,
            )
            .optional()?
            .transpose()
    }

    pub fn latest(&self) -> Result<Option<Item>> {
        self.conn
            .query_row(
                "select id, createtime, favorite, data from t_data order by createtime desc, id desc limit 1",
                [],
                row_to_item,
            )
            .optional()?
            .transpose()
    }

    pub fn count(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("select count(*) from t_data", [], |r| r.get(0))?)
    }

    pub fn query(&self, q: &Query) -> Result<Vec<Item>> {
        let (where_sql, mut params) = build_filter(q);
        let sql = format!(
            "select id, createtime, favorite, data from t_data {where_sql}
             order by createtime desc, id desc limit ? offset ?"
        );
        params.push(Value::Integer(q.limit as i64));
        params.push(Value::Integer(q.offset as i64));
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params), row_to_item)?;
        let mut out = Vec::new();
        for r in rows {
            match r? {
                Ok(item) => out.push(item),
                // 单条数据损坏不应让整个历史不可用。
                Err(e) => eprintln!("跳过损坏的历史条目: {e:#}"),
            }
        }
        Ok(out)
    }

    pub fn delete(&mut self, id: i64) -> Result<bool> {
        Ok(self.delete_all(&[id])? > 0)
    }

    /// 在一个事务里删除多条，返回实际删除的条数。
    /// 图片文件等提交成功后再删，中途失败时记录和图片都还在。
    fn delete_all(&mut self, ids: &[i64]) -> Result<usize> {
        // 定期清理多半没有要删的，不必为此去抢写锁。
        if ids.is_empty() {
            return Ok(0);
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut images: Vec<String> = Vec::new();
        let mut removed = 0;
        {
            let mut find = tx.prepare("select filepath from t_data where id = ? and pastetype = ?")?;
            let mut delete = tx.prepare("delete from t_data where id = ?")?;
            for id in ids {
                let file: Option<Option<String>> = find
                    .query_row(rusqlite::params![id, ItemKind::Image.as_i64()], |r| r.get(0))
                    .optional()?;
                images.extend(file.flatten());
                removed += delete.execute([id])?;
            }
        }
        tx.commit()?;
        for name in &images {
            self.remove_image_file(name);
        }
        Ok(removed)
    }

    /// 按标签清空；`keep_favorites` 为真时保留收藏。返回删除条数。
    pub fn clear(&mut self, tag: Tag, keep_favorites: bool) -> Result<usize> {
        let q = Query {
            tag,
            limit: usize::MAX >> 1,
            ..Query::default()
        };
        let (where_sql, params) = build_filter(&q);
        let mut sql = format!("select id from t_data {where_sql}");
        if keep_favorites && tag != Tag::Favorite {
            sql.push_str(if where_sql.is_empty() {
                " where favorite = 0"
            } else {
                " and favorite = 0"
            });
        }
        let ids: Vec<i64> = {
            let mut stmt = self.conn.prepare(&sql)?;
            stmt.query_map(params_from_iter(params), |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        self.delete_all(&ids)
    }

    /// 删除早于 `cutoff` 的非收藏条目（对应 iCopy 的“存储时间限制”）。
    pub fn purge_before(&mut self, cutoff: f64) -> Result<usize> {
        let ids: Vec<i64> = {
            let mut stmt = self
                .conn
                .prepare("select id from t_data where createtime <= ? and favorite = 0")?;
            stmt.query_map([cutoff], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        self.delete_all(&ids)
    }

    /// 图片总占用超过 `max_bytes` 时，从最旧的非收藏图片开始删除（对应“占用磁盘空间大小限制”）。
    pub fn enforce_disk_limit(&mut self, max_bytes: u64) -> Result<usize> {
        let mut total = dir_size(&self.root.join(IMAGE_DIR));
        if total <= max_bytes {
            return Ok(0);
        }
        let candidates: Vec<(i64, String)> = {
            let mut stmt = self.conn.prepare(
                "select id, filepath from t_data where pastetype = ? and favorite = 0
                 order by createtime asc, id asc",
            )?;
            stmt.query_map([ItemKind::Image.as_i64()], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut ids = Vec::new();
        for (id, name) in candidates {
            if total <= max_bytes {
                break;
            }
            let size = fs::metadata(self.image_path(&name))
                .map(|m| m.len())
                .unwrap_or(0);
            ids.push(id);
            total = total.saturating_sub(size);
        }
        self.delete_all(&ids)
    }

    // ---- 图片文件 ----

    /// 把 RGBA 像素编码为 PNG 写入 `tempFiles/`。文件名由像素摘要决定，相同图片不会重复写盘。
    /// 返回 (文件名, 内容摘要)。
    pub fn save_png(&self, rgba: &[u8], width: u32, height: u32) -> Result<(String, String)> {
        let digest = image_digest(rgba, width, height);
        let name = format!("img_{}.png", &digest[..24]);
        let path = self.root.join(IMAGE_DIR).join(&name);
        if !path.exists() {
            let img = image::RgbaImage::from_raw(width, height, rgba.to_vec())
                .context("图片像素长度与尺寸不符")?;
            let tmp = path.with_extension("png.part");
            img.save_with_format(&tmp, image::ImageFormat::Png)?;
            fs::rename(&tmp, &path)?;
        }
        Ok((name, digest))
    }

    /// 解析库里记录的图片文件名。只取文件名部分，避免被损坏数据带出数据目录。
    pub fn image_path(&self, name: &str) -> PathBuf {
        let base = Path::new(name)
            .file_name()
            .map(|s| s.to_owned())
            .unwrap_or_default();
        self.root.join(IMAGE_DIR).join(base)
    }

    pub fn read_image(&self, name: &str) -> Result<(Vec<u8>, u32, u32)> {
        let img = image::open(self.image_path(name))?.into_rgba8();
        let (w, h) = img.dimensions();
        Ok((img.into_raw(), w, h))
    }

    fn remove_image_file(&self, name: &str) {
        if name.is_empty() {
            return;
        }
        let _ = fs::remove_file(self.image_path(name));
    }
}

/// 图片内容摘要：尺寸 + 像素。监控在落盘前就用它判断重复 / 自写入。
pub fn image_digest(rgba: &[u8], width: u32, height: u32) -> String {
    let dims = [width.to_le_bytes(), height.to_le_bytes()].concat();
    digest_parts(ItemKind::Image, &[&dims, rgba])
}

fn row_to_item(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<Item>> {
    let id: i64 = r.get(0)?;
    let created: f64 = r.get(1)?;
    let favorite: i64 = r.get(2)?;
    let data: Vec<u8> = r.get(3)?;
    Ok(serde_json::from_slice::<Item>(&data)
        .map(|mut it| {
            // 这三列是可变状态的唯一来源，data 里的副本可能已过期。
            it.id = id;
            it.created_at = created;
            it.favorite = favorite != 0;
            it
        })
        .with_context(|| format!("条目 {id} 的 data 无法解析")))
}

fn build_filter(q: &Query) -> (String, Vec<Value>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut params: Vec<Value> = Vec::new();

    if let Some(kinds) = q.tag.kinds() {
        let ph = vec!["?"; kinds.len()].join(", ");
        clauses.push(format!("pastetype in ({ph})"));
        params.extend(kinds.iter().map(|k| Value::Integer(k.as_i64())));
    }
    if q.tag == Tag::Favorite {
        clauses.push("favorite = 1".to_owned());
    }
    if let Some(text) = q.text.as_deref().filter(|t| !t.is_empty()) {
        let pat = format!("%{}%", escape_like(text));
        clauses.push("(text like ? escape '\\' or filepath like ? escape '\\')".to_owned());
        params.push(Value::Text(pat.clone()));
        params.push(Value::Text(pat));
    }
    if let (Some(cutoff), true) = (q.cutoff, q.tag != Tag::Favorite) {
        clauses.push("(createtime > ? or favorite = 1)".to_owned());
        params.push(Value::Real(cutoff));
    }

    let sql = if clauses.is_empty() {
        String::new()
    } else {
        format!("where {}", clauses.join(" and "))
    };
    (sql, params)
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn dir_size(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| e.metadata().ok())
                .filter(|m| m.is_file())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        (dir, s)
    }

    fn text(s: &str, t: f64) -> Item {
        Item::text(s.into(), None, Some("app".into()), t)
    }

    #[test]
    fn insert_then_query_newest_first() {
        let (_d, mut s) = store();
        s.insert(&text("one", 1.0)).unwrap();
        s.insert(&text("two", 2.0)).unwrap();
        let got = s.query(&Query::default()).unwrap();
        assert_eq!(
            got.iter()
                .map(|i| i.text.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["two", "one"]
        );
    }

    #[test]
    fn duplicate_content_bumps_instead_of_inserting() {
        let (_d, mut s) = store();
        let a = s.insert(&text("same", 1.0)).unwrap();
        s.insert(&text("other", 2.0)).unwrap();
        let b = s.insert(&text("same", 3.0)).unwrap();
        assert_eq!(a.id(), b.id());
        assert!(matches!(b, InsertOutcome::Bumped(_)));
        assert_eq!(s.count().unwrap(), 2);
        assert_eq!(
            s.query(&Query::default()).unwrap()[0].text.as_deref(),
            Some("same")
        );
    }

    #[test]
    fn insert_if_absent_keeps_time_and_promotes_favorite() {
        let (_d, mut s) = store();
        let mut item = text("same", 5.0);
        let id = s.insert(&item).unwrap().id();
        item.created_at = 1.0;
        item.favorite = true;
        assert!(!s.insert_if_absent(&item).unwrap());
        let got = s.get(id).unwrap().unwrap();
        assert!((got.created_at - 5.0).abs() < 0.001);
        assert!(got.favorite);
        assert_eq!(s.count().unwrap(), 1);
        item.favorite = false;
        assert!(!s.insert_if_absent(&item).unwrap());
        assert!(s.get(id).unwrap().unwrap().favorite);
    }

    #[test]
    fn import_preserved_keeps_id_and_skips_the_same_record() {
        let (_d, mut src) = store();
        let id = src.insert(&text("hello", 4.0)).unwrap().id();
        let item = src.get(id).unwrap().unwrap();

        let (_d2, mut dst) = store();
        assert!(dst.import_preserved(&item).unwrap());
        assert_eq!(dst.get(id).unwrap().unwrap().text.as_deref(), Some("hello"));
        assert!(!dst.import_preserved(&item).unwrap());
        assert_eq!(dst.count().unwrap(), 1);

        let (_d3, mut busy) = store();
        busy.insert(&text("other", 1.0)).unwrap();
        assert!(busy.import_preserved(&item).unwrap());
        assert_eq!(busy.count().unwrap(), 2);
        assert!(!busy.import_preserved(&item).unwrap());
        assert_eq!(busy.count().unwrap(), 2);
    }

    #[test]
    fn bump_keeps_favorite() {
        let (_d, mut s) = store();
        let id = s.insert(&text("keep", 1.0)).unwrap().id();
        s.set_favorite(id, true).unwrap();
        s.insert(&text("keep", 2.0)).unwrap();
        assert!(s.get(id).unwrap().unwrap().favorite);
    }

    #[test]
    fn search_matches_text_and_escapes_like_wildcards() {
        let (_d, mut s) = store();
        s.insert(&text("100% sure", 1.0)).unwrap();
        s.insert(&text("1000 sure", 2.0)).unwrap();
        let q = Query {
            text: Some("100%".into()),
            ..Query::default()
        };
        let got = s.query(&q).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].text.as_deref(), Some("100% sure"));
    }

    fn hits(s: &Store, word: &str) -> usize {
        s.query(&Query {
            text: Some(word.into()),
            ..Query::default()
        })
        .unwrap()
        .len()
    }

    #[test]
    fn search_finds_numeric_looking_text() {
        let (_d, mut s) = store();
        for word in ["007123", "1.50", "+8613800138000", "12345678901234567890"] {
            s.insert(&text(word, 1.0)).unwrap();
            assert_eq!(hits(&s, word), 1, "{word}");
        }
    }

    #[test]
    fn opening_an_old_database_backs_it_up_and_restores_numeric_text() {
        let dir = tempfile::tempdir().unwrap();
        let item = text("007123", 5.0);
        {
            let conn = Connection::open(dir.path().join(DB_FILE)).unwrap();
            conn.execute_batch(
                "create table t_data (
                    id integer primary key autoincrement,
                    pastetype integer, sourcetype string, text string, filepath string,
                    createtime double, data blob, favorite integer, digest text
                );
                create index idx_t_data_createtime on t_data (createtime);
                create index idx_t_data_digest on t_data (digest);",
            )
            .unwrap();
            conn.execute(
                "insert into t_data values (3, 0, 'app', '007123', '', 9.0, ?, 1, ?)",
                rusqlite::params![serde_json::to_vec(&item).unwrap(), item.digest],
            )
            .unwrap();
            // 删掉的最大 id 不能在迁移后被重新分配。
            conn.execute(
                "insert into t_data (id, pastetype, createtime, data, favorite) values (8, 0, 1.0, x'00', 0)",
                [],
            )
            .unwrap();
            conn.execute("delete from t_data where id = 8", []).unwrap();
        }

        let mut s = Store::open(dir.path()).unwrap();
        assert_eq!(hits(&s, "007123"), 1);
        let got = s.get(3).unwrap().unwrap();
        assert!(got.favorite);
        assert_eq!(got.created_at, 9.0);
        assert_eq!(s.insert(&text("next", 10.0)).unwrap().id(), 9);
        let indexes: i64 = s
            .conn
            .query_row(
                "select count(*) from sqlite_master where type = 'index' and tbl_name = 't_data'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(indexes, 2);

        let backup = dir.path().join(BACKUP_FILE);
        let old = Connection::open(&backup).unwrap();
        let n: i64 = old
            .query_row("select count(*) from t_data", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        drop((old, s));
        fs::remove_file(&backup).unwrap();
        Store::open(dir.path()).unwrap();
        assert!(!backup.exists(), "迁移只做一次");
    }

    #[test]
    fn search_matches_file_paths() {
        let (_d, mut s) = store();
        s.insert(&Item::files(
            vec!["/home/u/report.pdf".into()],
            false,
            None,
            1.0,
        ))
        .unwrap();
        let q = Query {
            text: Some("report".into()),
            ..Query::default()
        };
        assert_eq!(s.query(&q).unwrap().len(), 1);
    }

    #[test]
    fn tags_filter_by_kind_and_favorite() {
        let (_d, mut s) = store();
        s.insert(&text("t", 1.0)).unwrap();
        s.insert(&Item::text("r".into(), Some("<b>r</b>".into()), None, 2.0))
            .unwrap();
        let f = s
            .insert(&Item::files(
                vec!["/a".into(), "/b".into()],
                false,
                None,
                3.0,
            ))
            .unwrap()
            .id();
        s.set_favorite(f, true).unwrap();

        let by = |tag| {
            s.query(&Query {
                tag,
                ..Query::default()
            })
            .unwrap()
            .len()
        };
        assert_eq!(by(Tag::All), 3);
        assert_eq!(by(Tag::Text), 2);
        assert_eq!(by(Tag::File), 1);
        assert_eq!(by(Tag::Image), 0);
        assert_eq!(by(Tag::Favorite), 1);
    }

    #[test]
    fn cutoff_hides_old_but_never_favorites() {
        let (_d, mut s) = store();
        s.insert(&text("old", 10.0)).unwrap();
        let fav = s.insert(&text("old-fav", 11.0)).unwrap().id();
        s.set_favorite(fav, true).unwrap();
        s.insert(&text("new", 100.0)).unwrap();
        let q = Query {
            cutoff: Some(50.0),
            ..Query::default()
        };
        let got: Vec<_> = s
            .query(&q)
            .unwrap()
            .into_iter()
            .map(|i| i.text.unwrap())
            .collect();
        assert_eq!(got, ["new", "old-fav"]);
    }

    #[test]
    fn paging_offsets() {
        let (_d, mut s) = store();
        for i in 0..5 {
            s.insert(&text(&format!("n{i}"), i as f64)).unwrap();
        }
        let q = Query {
            offset: 2,
            limit: 2,
            ..Query::default()
        };
        let got: Vec<_> = s
            .query(&q)
            .unwrap()
            .into_iter()
            .map(|i| i.text.unwrap())
            .collect();
        assert_eq!(got, ["n2", "n1"]);
    }

    #[test]
    fn failed_clear_keeps_every_row_and_image() {
        let (_d, mut s) = store();
        let (file, digest) = s.save_png(&[1; 16], 2, 2).unwrap();
        s.insert(&Item::image(file.clone(), (2, 2), digest, None, 1.0))
            .unwrap();
        s.insert(&text("locked", 2.0)).unwrap();
        s.conn
            .execute_batch(
                "create trigger t before delete on t_data when old.text = 'locked'
                 begin select raise(abort, 'locked'); end",
            )
            .unwrap();
        assert!(s.clear(Tag::All, false).is_err());
        assert_eq!(s.count().unwrap(), 2);
        assert!(s.image_path(&file).exists());

        s.conn.execute_batch("drop trigger t").unwrap();
        assert_eq!(s.clear(Tag::All, false).unwrap(), 2);
        assert!(!s.image_path(&file).exists());
    }

    #[test]
    fn purge_before_spares_favorites() {
        let (_d, mut s) = store();
        s.insert(&text("old", 1.0)).unwrap();
        let fav = s.insert(&text("old-fav", 2.0)).unwrap().id();
        s.set_favorite(fav, true).unwrap();
        s.insert(&text("new", 100.0)).unwrap();
        assert_eq!(s.purge_before(50.0).unwrap(), 1);
        assert_eq!(s.count().unwrap(), 2);
    }

    #[test]
    fn clear_can_keep_favorites() {
        let (_d, mut s) = store();
        s.insert(&text("a", 1.0)).unwrap();
        let f = s.insert(&text("b", 2.0)).unwrap().id();
        s.set_favorite(f, true).unwrap();
        assert_eq!(s.clear(Tag::All, true).unwrap(), 1);
        assert_eq!(s.count().unwrap(), 1);
        assert_eq!(s.clear(Tag::All, false).unwrap(), 1);
        assert_eq!(s.count().unwrap(), 0);
    }

    #[test]
    fn image_roundtrip_dedupes_file_and_delete_removes_it() {
        let (_d, mut s) = store();
        let px = vec![255u8; 4 * 4 * 4];
        let (name, digest) = s.save_png(&px, 4, 4).unwrap();
        let (name2, digest2) = s.save_png(&px, 4, 4).unwrap();
        assert_eq!((&name, &digest), (&name2, &digest2));
        let id = s
            .insert(&Item::image(name.clone(), (4, 4), digest, None, 1.0))
            .unwrap()
            .id();
        let (back, w, h) = s.read_image(&name).unwrap();
        assert_eq!((w, h, back), (4, 4, px));
        assert!(s.image_path(&name).exists());
        s.delete(id).unwrap();
        assert!(!s.image_path(&name).exists());
    }

    #[test]
    fn disk_limit_removes_oldest_non_favorite_images_first() {
        let (_d, mut s) = store();
        let mut ids = Vec::new();
        for i in 0u8..3 {
            let px = vec![i; 64 * 64 * 4];
            let (name, digest) = s.save_png(&px, 64, 64).unwrap();
            ids.push(
                s.insert(&Item::image(name, (64, 64), digest, None, i as f64))
                    .unwrap()
                    .id(),
            );
        }
        s.set_favorite(ids[0], true).unwrap();
        let removed = s.enforce_disk_limit(0).unwrap();
        assert_eq!(removed, 2);
        assert!(s.get(ids[0]).unwrap().is_some());
        assert!(s.get(ids[1]).unwrap().is_none());
        assert!(s.get(ids[2]).unwrap().is_none());
    }

    #[test]
    fn image_path_cannot_escape_data_dir() {
        let (_d, s) = store();
        let p = s.image_path("../../etc/passwd");
        assert_eq!(p, s.root().join(IMAGE_DIR).join("passwd"));
    }

    #[test]
    fn corrupt_row_is_skipped_not_fatal() {
        let (_d, mut s) = store();
        s.insert(&text("ok", 1.0)).unwrap();
        s.conn
            .execute(
                "insert into t_data (pastetype, createtime, data, favorite, digest) values (0, 2.0, x'00', 0, 'bad')",
                [],
            )
            .unwrap();
        let got = s.query(&Query::default()).unwrap();
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn reopening_existing_db_keeps_data_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut s = Store::open(dir.path()).unwrap();
            s.insert(&text("persist", 1.0)).unwrap();
        }
        let s = Store::open(dir.path()).unwrap();
        assert_eq!(s.count().unwrap(), 1);
    }
}
