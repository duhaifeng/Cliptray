//! 把 Cliptray 自己的历史导出成一个压缩包，或从这种压缩包导回来。
//!
//! 压缩包里是 `cliptray.json`（每条记录带数据库 `id` 和内容摘要），有图片时再带上 `tempFiles/`。
//! 导入时先按内容摘要认同一条，再按 `id`：对得上就跳过，所以同一份文件导入多次不会重复出现。
//! `id` 在目标库里已经被别的内容占用时，这条会用新的 `id` 入库，之后仍靠摘要去重。

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::model::Item;
use crate::store::{IMAGE_DIR, Store};

const FORMAT: u32 = 1;
const MANIFEST: &str = "cliptray.json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub inserted: usize,
    pub skipped: usize,
    pub failed: usize,
    pub failures: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct ArchiveFile {
    format: u32,
    items: Vec<Item>,
}

/// 写成 `dest`。已存在则覆盖。返回导出的条数。
pub fn export(store: &Store, dest: &Path) -> Result<usize> {
    let items = store.all_items()?;
    let doc = ArchiveFile {
        format: FORMAT,
        items: items.clone(),
    };
    let json = serde_json::to_vec_pretty(&doc)?;
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("无法创建 {}", parent.display()))?;
    }
    let tmp = partial_path(dest);
    let file = File::create(&tmp).with_context(|| format!("无法写入 {}", tmp.display()))?;
    let result = (|| {
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.start_file(MANIFEST, opts)?;
        zip.write_all(&json)?;
        let mut written = std::collections::HashSet::new();
        for item in &items {
            let Some(name) = item.image_file.as_deref() else {
                continue;
            };
            let Some(safe) = image_file_name(name) else {
                continue;
            };
            if !written.insert(safe.to_owned()) {
                continue;
            }
            let src = store.image_path(safe);
            if !src.is_file() {
                continue;
            }
            zip.start_file(format!("{IMAGE_DIR}/{safe}"), opts)?;
            let mut image = File::open(&src)?;
            std::io::copy(&mut image, &mut zip)?;
        }
        zip.finish()?;
        Ok(items.len())
    })();
    match result {
        Ok(n) => {
            replace_file(&tmp, dest)?;
            Ok(n)
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// 从导出的压缩包导入。同一条（相同摘要，或相同且仍空着的 `id`）不会再次插入。
pub fn import(store: &mut Store, src: &Path) -> Result<Report> {
    let file = File::open(src).with_context(|| format!("无法读取 {}", src.display()))?;
    let mut archive = ZipArchive::new(file)
        .with_context(|| format!("这不是 Cliptray 的数据压缩包: {}", src.display()))?;
    let doc = {
        let mut entry = archive
            .by_name(MANIFEST)
            .context("压缩包里没有 cliptray.json")?;
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        serde_json::from_slice::<ArchiveFile>(&buf).context("cliptray.json 无法解析")?
    };
    if doc.format != FORMAT {
        bail!("不认识的数据格式 {}", doc.format);
    }
    let mut report = Report {
        inserted: 0,
        skipped: 0,
        failed: 0,
        failures: Vec::new(),
    };
    for item in doc.items {
        match import_one(store, &mut archive, &item) {
            Ok(true) => report.inserted += 1,
            Ok(false) => report.skipped += 1,
            Err(e) => {
                report.failed += 1;
                if report.failures.len() < 8 {
                    report.failures.push(format!("#{} {e}", item.id));
                }
            }
        }
    }
    Ok(report)
}

fn import_one(store: &mut Store, archive: &mut ZipArchive<File>, item: &Item) -> Result<bool> {
    if item.digest.is_empty() {
        bail!("缺少标识");
    }
    if let Some(name) = item.image_file.as_deref() {
        place_image(store, archive, name)?;
    }
    store.import_preserved(item)
}

fn place_image(store: &Store, archive: &mut ZipArchive<File>, name: &str) -> Result<()> {
    let safe = image_file_name(name).context("图片文件名无效")?;
    let dest = store.image_path(safe);
    if dest.is_file() {
        return Ok(());
    }
    let entry_name = format!("{IMAGE_DIR}/{safe}");
    let mut entry = archive
        .by_name(&entry_name)
        .with_context(|| format!("压缩包里没有图片 {safe}"))?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_extension("png.part");
    let copied = (|| {
        let mut out = File::create(&tmp)?;
        std::io::copy(&mut entry, &mut out)?;
        Ok(())
    })();
    if let Err(e) = copied {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    replace_file(&tmp, &dest)
}

/// 只接受单独的文件名，拒绝目录和 `..`。
fn image_file_name(name: &str) -> Option<&str> {
    if name.is_empty() || name.contains(['/', '\\']) || name.contains("..") {
        return None;
    }
    let base = Path::new(name).file_name()?.to_str()?;
    if base == "." || base == ".." { None } else { Some(base) }
}

fn partial_path(dest: &Path) -> PathBuf {
    let mut tmp = dest.as_os_str().to_owned();
    tmp.push(".partial");
    PathBuf::from(tmp)
}

fn replace_file(tmp: &Path, dest: &Path) -> Result<()> {
    if fs::rename(tmp, dest).is_err() {
        fs::copy(tmp, dest).with_context(|| format!("无法保存 {}", dest.display()))?;
        let _ = fs::remove_file(tmp);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Item;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        (dir, store)
    }

    #[test]
    fn image_names_reject_paths() {
        assert_eq!(image_file_name("img_ab.png"), Some("img_ab.png"));
        assert_eq!(image_file_name("../img.png"), None);
        assert_eq!(image_file_name("a/b.png"), None);
        assert_eq!(image_file_name(r"a\b.png"), None);
        assert_eq!(image_file_name(""), None);
    }

    #[test]
    fn roundtrip_keeps_id_text_and_image_and_skips_a_second_import() {
        let (_dir, mut src) = store();
        let id = src
            .insert(&Item::text("hello".into(), None, Some("app".into()), 3.0))
            .unwrap()
            .id();
        src.set_favorite(id, true).unwrap();
        let (name, digest) = src.save_png(&[9, 8, 7, 255], 1, 1).unwrap();
        src.insert(&Item::image(name, (1, 1), digest, None, 4.0))
            .unwrap();

        let zip_dir = tempfile::tempdir().unwrap();
        let zip = zip_dir.path().join("cliptray.zip");
        assert_eq!(export(&src, &zip).unwrap(), 2);

        let (_dst_dir, mut dst) = store();
        let first = import(&mut dst, &zip).unwrap();
        assert_eq!(first.failed, 0, "{:?}", first.failures);
        assert_eq!(first.inserted, 2);
        assert_eq!(first.skipped, 0);
        let text = dst.get(id).unwrap().unwrap();
        assert_eq!(text.text.as_deref(), Some("hello"));
        assert!(text.favorite);
        let image = dst
            .all_items()
            .unwrap()
            .into_iter()
            .find(|item| item.image_file.is_some())
            .unwrap();
        let (pixels, w, h) = dst.read_image(image.image_file.as_deref().unwrap()).unwrap();
        assert_eq!((w, h), (1, 1));
        assert_eq!(&pixels[..4], &[9, 8, 7, 255]);

        let second = import(&mut dst, &zip).unwrap();
        assert_eq!(second.inserted, 0);
        assert_eq!(second.skipped, 2);
        assert_eq!(dst.count().unwrap(), 2);
    }

    #[test]
    fn occupied_id_is_inserted_once_then_skipped() {
        let (_dir, mut src) = store();
        let id = src
            .insert(&Item::text("from-export".into(), None, None, 2.0))
            .unwrap()
            .id();
        let zip_dir = tempfile::tempdir().unwrap();
        let zip = zip_dir.path().join("cliptray.zip");
        export(&src, &zip).unwrap();

        let (_dst_dir, mut dst) = store();
        dst.insert(&Item::text("already-here".into(), None, None, 1.0))
            .unwrap();
        let first = import(&mut dst, &zip).unwrap();
        assert_eq!((first.inserted, first.skipped, first.failed), (1, 0, 0));
        assert_eq!(
            dst.get(id).unwrap().unwrap().text.as_deref(),
            Some("already-here")
        );
        assert!(
            dst.all_items()
                .unwrap()
                .iter()
                .any(|item| item.text.as_deref() == Some("from-export"))
        );
        assert_eq!(dst.count().unwrap(), 2);
        let second = import(&mut dst, &zip).unwrap();
        assert_eq!(second.inserted, 0);
        assert_eq!(second.skipped, 1);
        assert_eq!(dst.count().unwrap(), 2);
    }
}
