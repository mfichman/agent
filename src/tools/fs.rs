//! Filesystem tools: read_file, list_files/search, and edit_file.
use super::{clip, Tools, ToolOutput, max_bytes, text};
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::{
    io::Read,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

pub(super) const READ_FILE_MAX_SIZE: u64 = 2 * 1024 * 1024;
pub(super) const READ_FILE_DEFAULT_BYTES: usize = 8 * 1024;
pub(super) const READ_FILE_MIN_BYTES: usize = 1024;
pub(super) const READ_FILE_MAX_BYTES: usize = 32 * 1024;

impl Tools<'_> {
    pub(super) fn read_file(&self, a: &Value) -> Result<ToolOutput> {
        let budget = max_bytes(a, READ_FILE_DEFAULT_BYTES, READ_FILE_MIN_BYTES, READ_FILE_MAX_BYTES)?;
        let (_, path) = self.checked_path(text(a, "path")?, false)?;
        let file = std::fs::File::open(path)?;
        if file.metadata()?.len() > READ_FILE_MAX_SIZE {
            bail!("File exceeds 2 MiB; use search or run");
        }
        let mut bytes = Vec::new();
        file.take(READ_FILE_MAX_SIZE + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > READ_FILE_MAX_SIZE {
            bail!("File exceeds 2 MiB; use search or run");
        }
        let content = std::str::from_utf8(&bytes).context("File is not valid UTF-8")?;
        let start =
            usize::try_from(a["start_line"].as_u64().unwrap_or(1).max(1)).unwrap_or(usize::MAX);
        let count = a["line_count"].as_u64().unwrap_or(200).min(500) as usize;
        let text = numbered_file_page(content, start, count, budget)?;
        Ok(ToolOutput { text, image: None, attachment: None })
    }

    pub(super) fn list_or_search(&self, search: bool, a: &Value) -> Result<String> {
        let root = self.path(a["path"].as_str().unwrap_or("."), false)?;
        let pattern =
            if search { Some(regex::Regex::new(text(a, "pattern")?)?) } else { None };
        let mut output = String::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        for entry in ignore::WalkBuilder::new(root).follow_links(false).build() {
            if output.len() > 24 * 1024
                || Instant::now() > deadline
                || self.cancelled.load(Ordering::Relaxed)
            {
                output.push_str("\n[truncated]");
                break;
            }
            let entry = entry?;
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let path = entry.path();
            if !std::fs::canonicalize(path)?.starts_with(self.root) {
                continue;
            }
            let relative = path.strip_prefix(self.root)?.display();
            if let Some(pattern) = &pattern {
                if entry.metadata()?.len() > 2 * 1024 * 1024 {
                    continue;
                }
                let Ok(content) = std::fs::read_to_string(path) else {
                    continue;
                };
                if content.contains('\0') {
                    continue;
                }
                for (line, text) in content.lines().enumerate() {
                    if pattern.is_match(text) {
                        output.push_str(&format!("{relative}:{}:{}\n", line + 1, clip(text, 2000)));
                    }
                    if output.len() > 24 * 1024 {
                        break;
                    }
                }
            } else {
                output.push_str(&format!("{relative}\n"));
            }
        }
        Ok(output)
    }

    pub(super) fn edit_file(&self, a: &Value) -> Result<String> {
        let path = self.path(text(a, "path")?, true)?;
        let old = text(a, "old")?;
        let new = text(a, "new")?;
        let content = if old.is_empty() {
            if path.exists() {
                bail!("Empty old only creates new files");
            }
            new.to_string()
        } else {
            if std::fs::metadata(&path)?.len() > 2 * 1024 * 1024 {
                bail!("File exceeds 2 MiB");
            }
            let content = std::fs::read_to_string(&path)?;
            if content.matches(old).count() != 1 {
                bail!("Old text must occur exactly once; read the file and retry");
            }
            content.replacen(old, new, 1)
        };
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new_in(path.parent().context("Missing parent")?)?;
        if path.exists() {
            file.as_file().set_permissions(std::fs::metadata(&path)?.permissions())?;
        }
        file.write_all(content.as_bytes())?;
        file.persist(&path)?;
        Ok("File saved".into())
    }
}

pub(super) fn numbered_file_page(content: &str, start: usize, count: usize, budget: usize) -> Result<String> {
    let mut output = String::new();
    for (i, line) in content.lines().enumerate().skip(start - 1).take(count) {
        let number = i + 1;
        let prefix = format!("{number}: ");
        let bytes = prefix.len() + line.len() + 1;
        if output.len() + bytes <= budget {
            output.push_str(&prefix);
            output.push_str(line);
            output.push('\n');
            continue;
        }

        if output.is_empty() {
            if bytes <= READ_FILE_MAX_BYTES {
                bail!("Line {number} needs {bytes} bytes (including numbering). Retry with start_line={number}, line_count=1, and max_bytes={bytes}.");
            }
            bail!("Line {number} needs {bytes} bytes (including numbering), exceeding the {READ_FILE_MAX_BYTES}-byte cap. Use run to inspect the line in smaller chunks.");
        }

        // Only reserve space for a footer when the requested page actually overflows.
        // If needed, remove whole lines and move the continuation back with them.
        let mut next = number;
        while !output.is_empty() {
            let remaining = count - (next - start);
            let footer =
                format!("[read_file byte limit; continue with start_line={next}, line_count={remaining}]\n");
            if output.len() + footer.len() <= budget {
                output.push_str(&footer);
                return Ok(output);
            }
            let previous = output[..output.len() - 1].rfind('\n').map_or(0, |i| i + 1);
            output.truncate(previous);
            next -= 1;
        }
        bail!("Line {start} fits within max_bytes={budget}, but not with a continuation. Retry with start_line={start}, line_count=1, then resume at start_line={}, line_count={}.", start + 1, count - 1);
    }
    Ok(output)
}
