//! 系统剪切板读写。后端用 trait 隔离，监控逻辑因此可以不碰真实剪切板做测试。

use std::path::PathBuf;

use anyhow::Result;

use crate::model::{ItemKind, digest_parts};
use crate::store::image_digest;

#[derive(Clone, Debug, PartialEq)]
pub enum ClipContent {
    Empty,
    Text {
        text: String,
        html: Option<String>,
    },
    Image {
        rgba: Vec<u8>,
        width: u32,
        height: u32,
    },
    Files(Vec<PathBuf>),
}

impl ClipContent {
    /// 内容摘要。必须与 `Item` 里存的摘要同源，监控才能识别“自己刚写入的内容”。
    pub fn digest(&self) -> Option<String> {
        match self {
            ClipContent::Empty => None,
            ClipContent::Text { text, html } => {
                let kind = if html.is_some() {
                    ItemKind::RichText
                } else {
                    ItemKind::Text
                };
                Some(digest_parts(
                    kind,
                    &[text.as_bytes(), html.as_deref().unwrap_or("").as_bytes()],
                ))
            }
            ClipContent::Image {
                rgba,
                width,
                height,
            } => Some(image_digest(rgba, *width, *height)),
            ClipContent::Files(paths) => {
                let strs: Vec<String> = paths
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                let joined = strs.join("\n");
                let kind = match (paths.len(), paths.first().is_some_and(|p| p.is_dir())) {
                    (1, false) => ItemKind::File,
                    (1, true) => ItemKind::Folder,
                    _ => ItemKind::Files,
                };
                Some(digest_parts(kind, &[joined.as_bytes()]))
            }
        }
    }
}

pub trait ClipboardBackend {
    /// 剪切板变化计数，数值不变说明内容没有换过。`None` 表示这个后端数不出来，只能读内容比对。
    fn change_count(&mut self) -> Option<u64> {
        None
    }
    fn read(&mut self) -> Result<ClipContent>;
    fn write(&mut self, content: &ClipContent) -> Result<()>;
}

pub struct SystemClipboard {
    inner: arboard::Clipboard,
    counter: Option<crate::platform::ChangeCounter>,
}

impl SystemClipboard {
    pub fn new() -> Result<Self> {
        Ok(SystemClipboard {
            inner: arboard::Clipboard::new()?,
            // 见 src/platform/mod.rs
            counter: crate::platform::clipboard_counter(),
        })
    }
}

/// arboard 在 X11 上发现返回的数据类型与请求不符时给出的说明，它没有单独的错误类型。
const WRONG_TYPE: &str = "incorrect type received from clipboard";

fn available<T>(r: Result<T, arboard::Error>) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        // 该格式当前没有内容是常态，不是错误。
        Err(arboard::Error::ContentNotAvailable) => Ok(None),
        // xclip 这类程序不管请求什么格式都返回同一份数据，等于没有这种格式，接着试下一种。
        Err(arboard::Error::ConversionFailure) => Ok(None),
        Err(arboard::Error::Unknown { description }) if description == WRONG_TYPE => Ok(None),
        Err(e) => Err(e.into()),
    }
}

impl ClipboardBackend for SystemClipboard {
    fn change_count(&mut self) -> Option<u64> {
        self.counter.as_mut().and_then(|count| count())
    }

    fn read(&mut self) -> Result<ClipContent> {
        // 文件 > 图片 > 文本：文件管理器复制文件时常同时带路径文本，应按文件记录。
        if let Some(files) = available(self.inner.get().file_list())?
            && !files.is_empty()
        {
            return Ok(ClipContent::Files(files));
        }
        if let Some(img) = available(self.inner.get().image())? {
            return Ok(ClipContent::Image {
                width: img.width as u32,
                height: img.height as u32,
                rgba: img.bytes.into_owned(),
            });
        }
        let html = available(self.inner.get().html())?.filter(|h| !h.trim().is_empty());
        match available(self.inner.get().text())? {
            Some(text) => Ok(ClipContent::Text { text, html }),
            None => Ok(ClipContent::Empty),
        }
    }

    fn write(&mut self, content: &ClipContent) -> Result<()> {
        match content {
            ClipContent::Empty => self.inner.clear()?,
            ClipContent::Text { text, html: None } => self.inner.set().text(text.as_str())?,
            ClipContent::Text {
                text,
                html: Some(html),
            } => self.inner.set().html(html.as_str(), Some(text.as_str()))?,
            ClipContent::Image {
                rgba,
                width,
                height,
            } => self.inner.set().image(arboard::ImageData {
                width: *width as usize,
                height: *height as usize,
                bytes: rgba.as_slice().into(),
            })?,
            ClipContent::Files(paths) => self.inner.set().file_list(paths)?,
        }
        Ok(())
    }
}

#[cfg(test)]
pub mod testing {
    use super::*;

    /// 内存剪切板：`read` 返回最近一次设置的内容。
    #[derive(Default)]
    pub struct MemoryClipboard {
        pub content: Option<ClipContent>,
        pub fail_reads: bool,
        pub reads: usize,
        pub changes: Option<u64>,
        pub writes: Vec<ClipContent>,
    }

    impl ClipboardBackend for MemoryClipboard {
        fn change_count(&mut self) -> Option<u64> {
            self.changes
        }

        fn read(&mut self) -> Result<ClipContent> {
            self.reads += 1;
            if self.fail_reads {
                anyhow::bail!("occupied");
            }
            Ok(self.content.clone().unwrap_or(ClipContent::Empty))
        }

        fn write(&mut self, content: &ClipContent) -> Result<()> {
            self.writes.push(content.clone());
            self.content = Some(content.clone());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_answering_with_another_format_counts_as_unavailable() {
        let wrong_type = arboard::Error::Unknown {
            description: WRONG_TYPE.into(),
        };
        assert_eq!(available::<()>(Err(wrong_type)).unwrap(), None);
        assert_eq!(
            available::<()>(Err(arboard::Error::ConversionFailure)).unwrap(),
            None
        );
    }

    #[test]
    fn transient_read_errors_still_propagate() {
        assert!(available::<()>(Err(arboard::Error::ClipboardOccupied)).is_err());
        let other = arboard::Error::Unknown {
            description: "connection lost".into(),
        };
        assert!(available::<()>(Err(other)).is_err());
    }
}
