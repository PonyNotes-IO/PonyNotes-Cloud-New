//! Classification is independent of the editor block: the same object can be pasted or attached.
use std::ops::RangeInclusive;

pub(super) const MAX_FILES: usize = 50;
pub(super) const MAX_IMAGES: usize = 100;
const MB: u64 = 1_000_000;

#[derive(Default)]
pub(super) struct Budget {
  files: usize,
  images: usize,
  total: u64,
}

impl Budget {
  pub(super) fn add(&mut self, kind: &str, bytes: u64) -> Result<(), &'static str> {
    if kind == "image" {
      self.images += 1;
      if self.images > MAX_IMAGES {
        return Err("每篇最多 100 张图片");
      }
    } else {
      self.files += 1;
      if self.files > MAX_FILES {
        return Err("每篇最多 50 个非图片附件");
      }
    }
    match kind {
      "image" if bytes > 20 * MB => return Err("单张图片不能超过 20 MB"),
      "file" | "text_file" if bytes > 200 * MB => return Err("单个文档不能超过 200 MB"),
      _ if bytes > 500 * MB => return Err("单个音视频或其他附件不能超过 500 MB"),
      _ => (),
    }
    self.total += bytes;
    if self.total > 2_000 * MB {
      return Err("每篇图片与附件合计不能超过 2 GB");
    }
    Ok(())
  }
}

pub(super) fn kind(ext: &str) -> &'static str {
  match ext {
    "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "tif" | "tiff" | "ico" | "svg" | "heic"
    | "avif" => "image",
    "mp3" | "wav" | "aac" | "flac" | "ogg" | "m4a" | "wma" | "opus" | "amr" => "audio",
    "mp4" | "avi" | "mov" | "wmv" | "flv" | "mkv" | "webm" | "m4v" | "3gp" | "mpg" | "mpeg"
    | "asf" | "rmvb" | "rm" | "ts" => "video",
    "pdf" | "doc" | "docx" | "ppt" | "pptx" | "pps" | "ppsx" | "xls" | "xlsx" | "xlsb" | "xlsm"
    | "xltx" | "xltm" | "html" | "txt" | "csv" => "file",
    "md" | "markdown" | "tsv" | "json" | "xml" | "log" | "rtf" => "text_file",
    _ => "other",
  }
}

pub(super) fn mime(ext: &str) -> &'static str {
  match ext {
    "jpeg" | "jpg" => "image/jpeg",
    "png" => "image/png",
    "gif" => "image/gif",
    "webp" => "image/webp",
    "bmp" => "image/bmp",
    "avif" => "image/avif",
    "mp4" | "m4v" => "video/mp4",
    "webm" => "video/webm",
    "mov" => "video/quicktime",
    "mp3" => "audio/mpeg",
    "wav" => "audio/wav",
    "m4a" => "audio/mp4",
    "ogg" | "opus" => "audio/ogg",
    "flac" => "audio/flac",
    "aac" => "audio/aac",
    _ => "application/octet-stream",
  }
}

fn extension(name: &str) -> String {
  let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
  if ext.len() > 12 || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
    return String::new();
  }
  ext.to_ascii_lowercase()
}

fn mime_format(mime: &str) -> &str {
  let mime = mime.split(';').next().unwrap_or_default().trim();
  match mime {
    "video/quicktime" => "mov",
    "video/x-msvideo" => "avi",
    "video/x-ms-wmv" => "wmv",
    "video/x-matroska" => "mkv",
    "video/x-flv" => "flv",
    "audio/mpeg" => "mp3",
    "audio/mp4" | "audio/x-m4a" => "m4a",
    "audio/x-wav" => "wav",
    "audio/x-ms-wma" => "wma",
    "application/msword" => "doc",
    "application/vnd.ms-excel" => "xls",
    "application/vnd.ms-powerpoint" => "ppt",
    "text/plain" => "txt",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
    "image/svg+xml" => "svg",
    _ => mime.split_once('/').map_or("", |(_, subtype)| subtype),
  }
}

pub(super) fn classify(name: &str, key: &str, mime: &str, head: &[u8]) -> String {
  let name_ext = extension(name);
  let key_ext = extension(key);
  let candidates = [key_ext.as_str(), name_ext.as_str(), mime_format(mime)];
  let hint = candidates
    .into_iter()
    .find(|e| kind(e) != "other")
    .unwrap_or(&name_ext);
  let found = match head {
    [0xff, 0xd8, 0xff, ..] => "jpg",
    [0x89, b'P', b'N', b'G', 13, 10, 26, 10, ..] => "png",
    [0xff, b, ..] if b & 0xe6 == 0xe2 => "mp3",
    [0xff, b, ..] if b & 0xf6 == 0xf0 => "aac",
    [0x1a, 0x45, 0xdf, 0xa3, ..] => {
      if hint == "webm" {
        "webm"
      } else {
        "mkv"
      }
    },
    [0x30, 0x26, 0xb2, 0x75, 0x8e, 0x66, 0xcf, 0x11, ..] => {
      if hint == "wma" {
        "wma"
      } else {
        "wmv"
      }
    },
    _ if head.starts_with(b"%PDF-") => "pdf",
    _ if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") => "gif",
    _ if head.starts_with(b"BM") => "bmp",
    _ if head.starts_with(b"II*\0") || head.starts_with(b"MM\0*") => "tiff",
    _ if head.starts_with(b"RIFF") => match head.get(8..12) {
      Some(b"WEBP") => "webp",
      Some(b"WAVE") => "wav",
      Some(b"AVI ") => "avi",
      _ => hint,
    },
    _ if head.starts_with(b"ID3") => "mp3",
    _ if head.starts_with(b"fLaC") => "flac",
    _ if head.starts_with(b"OggS") => {
      if hint == "opus" {
        "opus"
      } else {
        "ogg"
      }
    },
    _ if head.starts_with(b"#!AMR") => "amr",
    _ if head.starts_with(b"FLV") => "flv",
    _ if head.starts_with(b".RMF") => "rmvb",
    _ if head.get(4..8) == Some(b"ftyp") => match head.get(8..12) {
      Some(b"M4A " | b"M4B ") => "m4a",
      Some(b"avif" | b"avis") => "avif",
      Some(b"heic" | b"heix" | b"mif1") => "heic",
      Some(b"qt  ") => "mov",
      _ if matches!(hint, "m4v" | "mov" | "3gp") => hint,
      _ => "mp4",
    },
    _ if head.starts_with(b"PK\x03\x04") => {
      if head.windows(5).any(|w| w == b"word/") {
        "docx"
      } else if head.windows(4).any(|w| w == b"ppt/") {
        "pptx"
      } else if head.windows(3).any(|w| w == b"xl/") && !hint.starts_with("xl") {
        "xlsx"
      } else {
        hint
      }
    },
    _ => hint,
  };
  if found.is_empty() {
    "bin".into()
  } else {
    found.to_owned()
  }
}

pub(super) fn byte_range(value: &str, size: u64) -> Option<RangeInclusive<u64>> {
  let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
  let last = size.checked_sub(1)?;
  let (start, end) = if start.is_empty() {
    (size.saturating_sub(end.parse().ok()?), last)
  } else {
    (
      start.parse().ok()?,
      if end.is_empty() {
        last
      } else {
        last.min(end.parse().ok()?)
      },
    )
  };
  (start <= end).then_some(start..=end)
}

#[cfg(test)]
mod tests {
  use super::*;
  #[test]
  fn ordinary_file_blocks_use_content_before_name() {
    for (name, key, mime, bytes, expected) in [
      (
        "roxy-wheat-field.MP4",
        "k",
        "",
        b"\0\0\0\x18ftypisom".as_slice(),
        "video",
      ),
      ("uu.zip", "k", "application/zip", b"PK\x03\x04", "other"),
      ("app.exe", "k", "application/octet-stream", b"MZ", "other"),
      ("x.unknown", "k", "", b"?", "other"),
      ("x.zip", "k", "", b"\0\0\0\x18ftypisom", "video"),
      ("x.zip", "k", "", b"\0\0\0\x18ftypM4A ", "audio"),
      ("x", "k", "audio/mpeg", b"", "audio"),
      ("x", "k", "", b"RIFFxxxxWAVE", "audio"),
      ("x", "k", "", b"GIF89a", "image"),
      ("x", "k.pdf", "", b"", "file"),
      ("x.exe", "k", "", b"%PDF-1.7", "file"),
      ("x.md", "k", "text/plain", b"# heading", "text_file"),
    ] {
      assert_eq!(kind(&classify(name, key, mime, bytes)), expected, "{name}");
    }
  }
  #[test]
  fn independent_counts_and_total() {
    let mut b = Budget::default();
    for _ in 0..50 {
      b.add("other", 1).unwrap();
    }
    assert!(b.add("audio", 1).is_err());
    for _ in 0..100 {
      b.add("image", 1).unwrap();
    }
    assert!(b.add("image", 1).is_err());
    for (category, limit) in [
      ("file", 200),
      ("text_file", 200),
      ("image", 20),
      ("audio", 500),
      ("video", 500),
      ("other", 500),
    ] {
      Budget::default().add(category, limit * MB).unwrap();
      assert!(Budget::default().add(category, limit * MB + 1).is_err());
    }
    let mut b = Budget::default();
    for _ in 0..4 {
      b.add("video", 500 * MB).unwrap();
    }
    assert!(b.add("image", 1).is_err());
  }
  #[test]
  fn playback_ranges() {
    assert_eq!(byte_range("bytes=-2", 10), Some(8..=9));
    assert_eq!(byte_range("bytes=2-", 10), Some(2..=9));
    assert_eq!(byte_range("bytes=2-30", 10), Some(2..=9));
    for value in ["bytes=1-0", "bytes=10-", "bytes=0-1,3-4", "bytes=-0"] {
      assert!(byte_range(value, 10).is_none());
    }
  }
}
