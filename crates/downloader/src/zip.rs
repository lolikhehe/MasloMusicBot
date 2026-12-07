//! Streaming album archiving: a ZIP writer backed by a temp file with a byte
//! budget and a filename sanitizer. Audio is already compressed, so entries are
//! STORED (no deflate).

use async_zip::tokio::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use common::error::{AppError, AppResult};
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::compat::FuturesAsyncWriteCompatExt;

/// Hard caps for the "album as one ZIP" feature. Local Bot API allows up to
/// 2 GB uploads; these limits stay far below that.
pub const MAX_ZIP_TRACKS: usize = 25;
pub const MAX_ZIP_BYTES: u64 = 900_000_000;

/// TempDir wrapper whose `Drop` offloads recursive directory deletion to
/// `spawn_blocking` when inside a Tokio runtime.
pub struct AsyncTempDir(Option<TempDir>);

impl AsyncTempDir {
    pub async fn create_in(prefix: &str, tmp_dir: &Path) -> std::io::Result<Self> {
        let prefix = prefix.to_owned();
        let tmp_dir = tmp_dir.to_path_buf();
        let dir = tokio::task::spawn_blocking(move || {
            tempfile::Builder::new().prefix(&prefix).tempdir_in(tmp_dir)
        })
        .await
        .map_err(std::io::Error::other)??;
        Ok(Self(Some(dir)))
    }

    pub fn path(&self) -> &Path {
        self.0
            .as_ref()
            .expect("AsyncTempDir accessed after drop")
            .path()
    }
}

impl Drop for AsyncTempDir {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn_blocking(move || drop(dir));
        }
    }
}

pub struct ZipOutcome {
    pub path: PathBuf,
    pub tracks: usize,
    pub(crate) _dir: AsyncTempDir,
    pub(crate) _permit: Option<OwnedSemaphorePermit>,
}

/// A ZIP writer over a temporary file, bounded by a byte budget counted as the
/// sum of the raw entry sizes (archive overhead is negligible at our scale).
pub struct ZipWriter {
    writer: ZipFileWriter<BufWriter<tokio::fs::File>>,
    dir: AsyncTempDir,
    path: PathBuf,
    budget: u64,
    used: u64,
    poisoned: bool,
}

impl ZipWriter {
    pub async fn create_in(tmp_dir: &Path, budget: u64) -> AppResult<Self> {
        let dir = AsyncTempDir::create_in("zip-", tmp_dir)
            .await
            .map_err(|error| AppError::Message(format!("cannot create zip temp dir: {error}")))?;
        let path = dir.path().join("album.zip");
        let file = tokio::fs::File::create(&path).await?;
        let writer = ZipFileWriter::with_tokio(BufWriter::with_capacity(64 * 1024, file));
        Ok(Self {
            writer,
            dir,
            path,
            budget,
            used: 0,
            poisoned: false,
        })
    }

    pub async fn add_file_from_path(&mut self, name: &str, path: &Path) -> AppResult<()> {
        if self.poisoned {
            return Err(AppError::Message("zip writer is poisoned".to_owned()));
        }
        let size = tokio::fs::metadata(path).await?.len();
        let remaining = self.budget.saturating_sub(self.used);
        if size > remaining {
            let next = self.used.saturating_add(size);
            return Err(AppError::Message(format!(
                "zip too large: {next} bytes would exceed the {} byte budget",
                self.budget
            )));
        }
        let file = tokio::fs::File::open(path).await?;
        let mut reader =
            BufReader::with_capacity(64 * 1024, file).take(remaining.saturating_add(1));
        let entry = ZipEntryBuilder::new(name.to_owned().into(), Compression::Stored);
        let entry_writer = self
            .writer
            .write_entry_stream(entry)
            .await
            .map_err(|error| {
                self.poisoned = true;
                AppError::Other(Box::new(error))
            })?;
        let mut compat = entry_writer.compat_write();
        let copy_res = tokio::io::copy_buf(&mut reader, &mut compat).await;
        let copied = match copy_res {
            Ok(n) => n,
            Err(error) => {
                self.poisoned = true;
                let _ = compat.into_inner().close().await;
                return Err(error.into());
            }
        };
        if copied > remaining {
            self.poisoned = true;
            let _ = compat.into_inner().close().await;
            let final_used = self.used.saturating_add(copied);
            return Err(AppError::Message(format!(
                "zip too large: {final_used} bytes would exceed the {} byte budget",
                self.budget
            )));
        }
        compat.into_inner().close().await.map_err(|error| {
            self.poisoned = true;
            AppError::Other(Box::new(error))
        })?;
        self.used = self.used.saturating_add(copied);
        Ok(())
    }

    pub async fn finish(self) -> AppResult<(AsyncTempDir, PathBuf)> {
        if self.poisoned {
            return Err(AppError::Message(
                "zip writer failed before finish".to_owned(),
            ));
        }
        let compat = self
            .writer
            .close()
            .await
            .map_err(|error| AppError::Other(Box::new(error)))?;
        let mut buf = compat.into_inner();
        buf.flush().await?;
        Ok((self.dir, self.path))
    }
}

/// True when a track count cannot be zipped. Kept as a helper so the cap rule
/// is testable without building an archive.
pub(crate) fn exceeds_track_cap(count: usize) -> bool {
    count > MAX_ZIP_TRACKS
}

/// Unicode `Cf` (format) characters such as the bidi override U+202E, zero-
/// width joiners and the BOM. They have no visible width but can spoof a
/// filename, so they are stripped just like control characters.
fn is_format_char(ch: char) -> bool {
    matches!(ch,
        '\u{00AD}' | '\u{0600}'..='\u{0605}' | '\u{061C}' | '\u{06DD}' |
        '\u{070F}' | '\u{08E2}' | '\u{180E}' |
        '\u{200B}'..='\u{200F}' |
        '\u{202A}'..='\u{202E}' |
        '\u{2060}'..='\u{2064}' |
        '\u{2066}'..='\u{206F}' |
        '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}'
    )
}

/// Strip path/quote/control/format characters, collapse whitespace and cap the
/// result at `byte_budget` UTF-8 bytes without splitting a code point (a CJK
/// title is ~3 bytes per char, so a char count would overflow the ZIP limit).
fn sanitize_component(input: &str, byte_budget: usize) -> String {
    let cleaned: String = input
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | '"' | '\'' | '<' | '>' | ':' | '*' | '?' | '|' => ' ',
            ch if ch.is_control() || is_format_char(ch) => ' ',
            ch => ch,
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let sliced = if collapsed.len() <= byte_budget {
        collapsed.as_str()
    } else {
        let mut end = byte_budget;
        while !collapsed.is_char_boundary(end) {
            end -= 1;
        }
        &collapsed[..end]
    };
    sliced.trim_matches(['.', ' ']).to_owned()
}

/// `{idx:02} - {sanitized}.{ext}` with unsafe characters removed, whitespace
/// collapsed and the title capped at a ~200-byte UTF-8 budget. The extension is
/// sanitized the same way so a malicious title can't escape through it.
pub fn zip_entry_name(idx: usize, title: &str, ext: &str) -> String {
    let sanitized = sanitize_component(title, 200);
    let sanitized = if sanitized.is_empty() {
        "track".to_owned()
    } else {
        sanitized
    };
    let ext = sanitize_component(ext, 16).replace('.', "");
    let ext = if ext.is_empty() {
        "m4a".to_owned()
    } else {
        ext
    };
    format!("{idx:02} - {sanitized}.{ext}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn writes_two_entries_with_zip_header() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut writer = ZipWriter::create_in(root.path(), MAX_ZIP_BYTES)
            .await
            .expect("create");
        let a = root.path().join("a.m4a");
        let b = root.path().join("b.m4a");
        tokio::fs::write(&a, b"aaa").await.expect("write a");
        tokio::fs::write(&b, b"bbb").await.expect("write b");
        writer
            .add_file_from_path("01 - a.m4a", &a)
            .await
            .expect("first entry");
        writer
            .add_file_from_path("02 - b.m4a", &b)
            .await
            .expect("second entry");
        let (_dir, path) = writer.finish().await.expect("finish");
        let bytes = tokio::fs::read(&path).await.expect("read zip");
        assert!(bytes.starts_with(b"PK\x03\x04"));
        let outcome = ZipOutcome {
            path,
            tracks: 2,
            _dir,
            _permit: None,
        };
        assert_eq!(outcome.tracks, 2);
    }

    #[tokio::test]
    async fn budget_rejects_entry_that_crosses_cap() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut writer = ZipWriter::create_in(root.path(), 4).await.expect("create");
        let a = root.path().join("a");
        let b = root.path().join("b");
        tokio::fs::write(&a, b"123").await.expect("write a");
        tokio::fs::write(&b, b"123").await.expect("write b");
        writer
            .add_file_from_path("a", &a)
            .await
            .expect("first entry fits");
        let error = writer
            .add_file_from_path("b", &b)
            .await
            .expect_err("second exceeds budget");
        assert!(error.to_string().contains("too large"));
    }

    #[test]
    fn sanitizer_strips_unsafe_characters_and_handles_empty_title() {
        let name = zip_entry_name(1, "a/b \\ \" < > c", "m4a");
        assert!(name.starts_with("01 - "));
        assert!(name.ends_with(".m4a"));
        for unsafe_char in ['/', '\\', '"', '\'', '<', '>'] {
            assert!(!name.contains(unsafe_char), "must strip {unsafe_char:?}");
        }
        assert!(!name.contains("  "), "spaces must be collapsed");
        assert_eq!(zip_entry_name(2, "", "mp3"), "02 - track.mp3");
    }

    #[test]
    fn sanitizer_caps_by_utf8_bytes_not_chars() {
        // 100 CJK chars = 300 bytes; must be cut to <= 200 bytes on a char
        // boundary (66 chars = 198 bytes), never mid-codepoint.
        let title = "音".repeat(100);
        let name = zip_entry_name(3, &title, "m4a");
        let stem = name
            .strip_prefix("03 - ")
            .unwrap()
            .strip_suffix(".m4a")
            .unwrap();
        assert!(stem.len() <= 200, "stem was {} bytes", stem.len());
        assert!(stem.chars().all(|c| c == '音'), "no half code points");
        assert_eq!(stem.chars().count(), 66);
    }

    #[test]
    fn sanitizer_strips_format_chars_including_from_extension() {
        // U+202E (bidi override), U+200D (ZWJ) and U+FEFF (BOM) are invisible
        // format chars that must not survive in the name or the extension.
        let name = zip_entry_name(4, "good\u{202E}bad\u{200D}\u{FEFF}title", "m4\u{202E}a");
        assert!(!name.contains('\u{202E}'));
        assert!(!name.contains('\u{200D}'));
        assert!(!name.contains('\u{FEFF}'));
        assert!(
            name.ends_with(".m4 a"),
            "format char in ext becomes a space: {name}"
        );
    }

    #[test]
    fn track_cap_logic() {
        assert!(!exceeds_track_cap(MAX_ZIP_TRACKS));
        assert!(exceeds_track_cap(MAX_ZIP_TRACKS + 1));
    }
}
