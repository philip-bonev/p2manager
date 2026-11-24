// Copyright 2026 Philip Bonev
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://apache.org
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use syntect::easy::HighlightLines;
use syntect::highlighting::ThemeSet;
use syntect::html::{IncludeBackground, styled_line_to_highlighted_html};
use syntect::parsing::SyntaxSet;
use tauri::Manager;

static SYNTAXES: OnceLock<SyntaxSet> = OnceLock::new();
static SYNTAX_THEMES: OnceLock<ThemeSet> = OnceLock::new();

#[tauri::command]
pub(crate) async fn read_text_file(path: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        use std::io::Read;
        let file = fs::File::open(Path::new(&path))
            .map_err(|e| format!("Cannot read file {}: {}", path, e))?;
        let mut buf = Vec::new();
        // Only read up to the cap so a huge file cannot exhaust memory.
        file.take(1_000_000)
            .read_to_end(&mut buf)
            .map_err(|e| format!("Cannot read file {}: {}", path, e))?;
        if buf.len() == 1_000_000 {
            buf.truncate(trim_incomplete_utf8(&buf));
        }
        Ok(String::from_utf8_lossy(&buf).to_string())
    })
    .await
    .map_err(|e| format!("Error reading file: {}", e))?
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileChunk {
    text: String,
    bytes_read: u64,
}

/// Returns the length of buf without a trailing partial UTF-8 sequence, so a
/// chunk cut in the middle of a character defers those bytes to the next read
/// instead of rendering them as replacement characters.
fn trim_incomplete_utf8(buf: &[u8]) -> usize {
    let len = buf.len();
    for i in 1..=usize::min(4, len) {
        let b = buf[len - i];
        if b < 0x80 {
            // ASCII byte: everything up to the end is complete.
            return len;
        }
        if b >= 0xC0 {
            // Start of a multi-byte sequence; drop it when its bytes span
            // past the end of the chunk so the next chunk reads it whole.
            let expected = if (0xF0..=0xF7).contains(&b) {
                4
            } else if (0xE0..=0xEF).contains(&b) {
                3
            } else if (0xC0..=0xDF).contains(&b) {
                2
            } else {
                1 // 0xF8..0xFF: never valid, keep for lossy conversion
            };
            return if expected > i { len - i } else { len };
        }
        // Continuation byte (0x80..0xBF): keep scanning backwards.
    }
    len
}

const MAX_CHUNK: u64 = 8 * 1024 * 1024;

#[tauri::command]
pub(crate) async fn read_file_chunk(
    path: String,
    offset: u64,
    limit: u64,
) -> Result<FileChunk, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let meta = fs::metadata(Path::new(&path))
            .map_err(|e| format!("Cannot read file {}: {}", path, e))?;
        let file_size = meta.len();
        if offset >= file_size {
            return Ok(FileChunk {
                text: String::new(),
                bytes_read: 0,
            });
        }
        let end = offset.saturating_add(limit.min(MAX_CHUNK)).min(file_size);
        let at_end = end >= file_size;
        let len = (end - offset) as usize;
        let mut buf = vec![0u8; len];
        let mut f = fs::File::open(Path::new(&path))
            .map_err(|e| format!("Cannot open file {}: {}", path, e))?;
        use std::io::{Read, Seek, SeekFrom};
        f.seek(SeekFrom::Start(offset))
            .map_err(|e| format!("Error seeking: {}", e))?;
        // Read up to len bytes; the file may have shrunk since the metadata call.
        let mut filled = 0;
        while filled < len {
            match f.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) => return Err(format!("Error reading: {}", e)),
            }
        }
        // Only trim interior chunk seams; at end of file the remaining bytes are
        // passed through the lossy conversion as-is.
        if !at_end {
            filled = trim_incomplete_utf8(&buf[..filled]);
        }
        buf.truncate(filled);
        Ok(FileChunk {
            text: String::from_utf8_lossy(&buf).to_string(),
            bytes_read: filled as u64,
        })
    })
    .await
    .map_err(|e| format!("Error reading file: {}", e))?
}

#[tauri::command]
pub(crate) async fn authorize_view_image(
    path: String,
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
) -> Result<String, String> {
    if window.label() != "view" {
        return Err("Images can only be opened in the file viewer.".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let source = PathBuf::from(&path);
        let ext = source
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !matches!(
            ext.as_str(),
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp"
        ) {
            return Err("Unsupported image format.".to_string());
        }
        let canonical =
            fs::canonicalize(&source).map_err(|e| format!("Cannot open image {}: {}", path, e))?;
        if !fs::metadata(&canonical)
            .map_err(|e| format!("Cannot read image {}: {}", path, e))?
            .is_file()
        {
            return Err("The selected image is not a file.".to_string());
        }
        app.asset_protocol_scope()
            .allow_file(&canonical)
            .map_err(|e| format!("Cannot authorize image {}: {}", path, e))?;
        Ok(canonical.to_string_lossy().to_string())
    })
    .await
    .map_err(|e| format!("Error opening image: {}", e))?
}

fn highlight_syntax_text(
    text: &str,
    extension: &str,
    dark: bool,
) -> Result<Option<Vec<String>>, String> {
    let syntaxes = SYNTAXES.get_or_init(two_face::syntax::extra_newlines);
    let themes = SYNTAX_THEMES.get_or_init(ThemeSet::load_defaults);
    let extension = extension.trim_start_matches('.');
    let syntax = syntaxes.find_syntax_by_extension(extension).or_else(|| {
        text.lines()
            .next()
            .and_then(|line| syntaxes.find_syntax_by_first_line(line))
    });
    let Some(syntax) = syntax else {
        return Ok(None);
    };
    if syntax.name == "Plain Text" {
        return Ok(None);
    }
    let theme_name = if dark {
        "base16-ocean.dark"
    } else {
        "InspiredGitHub"
    };
    let theme = themes
        .themes
        .get(theme_name)
        .ok_or_else(|| format!("Syntax theme {} is unavailable.", theme_name))?;
    let mut highlighter = HighlightLines::new(syntax, theme);
    let mut result = Vec::new();
    for line in text.split_inclusive('\n') {
        let line_with_newline;
        let line = if line.ends_with('\n') {
            line
        } else {
            line_with_newline = format!("{}\n", line);
            &line_with_newline
        };
        let regions = highlighter
            .highlight_line(line, syntaxes)
            .map_err(|e| format!("Syntax highlighting failed: {}", e))?;
        let html_regions: Vec<_> = regions
            .into_iter()
            .filter_map(|(style, token)| {
                let token = token.strip_suffix('\n').unwrap_or(token);
                let token = token.strip_suffix('\r').unwrap_or(token);
                (!token.is_empty()).then_some((style, token))
            })
            .collect();
        let html = styled_line_to_highlighted_html(&html_regions, IncludeBackground::No)
            .map_err(|e| format!("Could not render highlighted code: {}", e))?;
        result.push(html);
    }
    if text.is_empty() || text.ends_with('\n') {
        result.push(String::new());
    }
    Ok(Some(result))
}

#[tauri::command]
pub(crate) async fn highlight_code_text(
    text: String,
    extension: String,
    dark: bool,
    window: tauri::WebviewWindow,
) -> Result<Option<Vec<String>>, String> {
    if window.label() != "view" {
        return Err("Syntax highlighting is only available in the file viewer.".to_string());
    }
    if text.len() > 2 * 1024 * 1024 {
        return Err("Syntax highlighting is limited to 2 MiB.".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || highlight_syntax_text(&text, &extension, dark))
        .await
        .map_err(|e| format!("Syntax highlighting failed: {}", e))?
}

#[cfg(test)]
mod syntax_highlighting_tests {
    use super::{highlight_syntax_text, trim_incomplete_utf8};

    #[test]
    fn bundled_syntaxes_cover_requested_file_formats() {
        let syntaxes = two_face::syntax::extra_newlines();
        for extension in ["js", "html", "css", "json", "yaml", "md", "rs", "toml"] {
            assert!(
                syntaxes.find_syntax_by_extension(extension).is_some(),
                "missing Syntect syntax for .{extension}"
            );
        }
    }

    #[test]
    fn highlighted_lines_do_not_include_line_breaks() {
        let highlighted = highlight_syntax_text("[section]\nkey = 1\n", "toml", true)
            .unwrap()
            .unwrap();
        assert_eq!(highlighted.len(), 3);
        assert!(
            highlighted
                .iter()
                .all(|line| !line.contains('\n') && !line.contains('\r'))
        );
    }

    #[test]
    fn trim_incomplete_utf8_only_drops_partial_tail_sequences() {
        assert_eq!(trim_incomplete_utf8(b""), 0);
        assert_eq!(trim_incomplete_utf8(b"abc"), 3);
        assert_eq!(trim_incomplete_utf8(b"ab\xD0"), 2);
        assert_eq!(trim_incomplete_utf8(b"ab\xD0\x80"), 4);
        assert_eq!(trim_incomplete_utf8(b"\xE0\xA0"), 0);
        assert_eq!(trim_incomplete_utf8(b"\xE0\xA0\xA0"), 3);
        assert_eq!(trim_incomplete_utf8(b"abc\xF0\x9F\x98"), 3);
        assert_eq!(trim_incomplete_utf8(b"abc\xF0\x9F\x98\x80"), 7);
        assert_eq!(trim_incomplete_utf8(b"\x80"), 1);
        assert_eq!(trim_incomplete_utf8(b"\xFF"), 1);
    }
}
