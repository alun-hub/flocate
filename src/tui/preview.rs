use std::ffi::{CString, OsStr};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::classify::TypeFlags;
use crate::search::content::CompiledNeedle;
use crate::output::{format_bytes, format_timestamp_local, sanitize_for_terminal};

const MAX_PREVIEW_BYTES: usize = 8 * 1024;
const MAX_FOCUS_PREVIEW_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PREVIEW_LINE_BYTES: usize = 4 * 1024;
const MAX_PREVIEW_LINES: usize = 48;
const MAX_DIR_ITEMS: usize = 40;

#[derive(Clone, Debug, Default)]
pub struct PreviewData {
    pub metadata_lines: Vec<String>,
    pub body_title: String,
    pub body_lines: Vec<String>,
    /// Optional 0-based index into `body_lines` to highlight (used for content grep matches).
    pub highlight_body_line: Option<usize>,
}

/// A text file loaded for scrolling in the TUI preview pane.
#[derive(Debug, Default)]
pub struct TextView {
    data: Vec<u8>,
    /// Byte offset of the start of every line.
    starts: Vec<usize>,
    /// 0-based numbers of the lines that contain the search pattern, in order.
    pub matches: Vec<usize>,
    /// Only the first [`MAX_FOCUS_PREVIEW_BYTES`] were loaded.
    pub truncated: bool,
}

impl TextView {
    /// Load `path_bytes` if it is a non-empty regular text file, and find the lines matching `pattern`.
    pub fn load(path_bytes: &[u8], pattern: Option<&str>) -> Option<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(Path::new(OsStr::from_bytes(path_bytes)))
            .ok()?;
        if !file.metadata().is_ok_and(|m| m.file_type().is_file()) {
            return None;
        }
        let mut file = file.take(MAX_FOCUS_PREVIEW_BYTES + 1);
        // Do not read all of a binary file just to reject it.
        let mut data = Vec::new();
        file.by_ref().take(512).read_to_end(&mut data).ok()?;
        if data.is_empty() || data.contains(&0) {
            return None;
        }
        file.read_to_end(&mut data).ok()?;
        let truncated = data.len() as u64 > MAX_FOCUS_PREVIEW_BYTES;
        data.truncate(MAX_FOCUS_PREVIEW_BYTES as usize);
        Some(Self::from_bytes(data, truncated, pattern))
    }

    fn from_bytes(data: Vec<u8>, truncated: bool, pattern: Option<&str>) -> Self {
        let mut starts = vec![0];
        starts.extend(memchr::memchr_iter(b'\n', &data).map(|p| p + 1).filter(|&p| p < data.len()));
        let mut view = Self { data, starts, matches: Vec::new(), truncated };
        if let Some(pattern) = pattern.map(str::trim).filter(|p| !p.is_empty()) {
            let needle = CompiledNeedle::new(pattern);
            view.matches = (0..view.line_count())
                .filter(|&i| needle.matches_line(view.raw_line(i)))
                .collect();
        }
        view
    }

    pub fn line_count(&self) -> usize {
        self.starts.len()
    }

    fn raw_line(&self, idx: usize) -> &[u8] {
        let end = self.starts.get(idx + 1).copied().unwrap_or(self.data.len());
        let mut line = &self.data[self.starts[idx]..end];
        while let [rest @ .., b'\n' | b'\r'] = line {
            line = rest;
        }
        line
    }

    /// Line `idx` (0-based), safe to print and limited in length.
    pub fn line(&self, idx: usize) -> String {
        let raw = self.raw_line(idx);
        let raw = &raw[..raw.len().min(MAX_PREVIEW_LINE_BYTES)];
        sanitize_for_terminal(String::from_utf8_lossy(raw).replace('\t', "    ").as_bytes())
    }
}

/// Inspect a raw path on disk (`lstat` + safe bounded read) for the TUI preview pane.
pub fn build_preview(path_bytes: &[u8], type_flags: TypeFlags) -> PreviewData {
    build_preview_at_line(path_bytes, type_flags, None)
}

/// Inspect a raw path on disk, optionally centering the text preview around `focus_line` (1-based).
pub fn build_preview_at_line(
    path_bytes: &[u8],
    type_flags: TypeFlags,
    focus_line: Option<usize>,
) -> PreviewData {
    let mut meta_lines = Vec::new();
    meta_lines.push(format!("Path:     {}", sanitize_for_terminal(path_bytes)));

    let Ok(c_path) = CString::new(path_bytes) else {
        return PreviewData {
            metadata_lines: meta_lines,
            body_title: "Preview".to_string(),
            body_lines: vec!["Invalid path (contains NUL byte).".to_string()],
            highlight_body_line: None,
        };
    };

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(c_path.as_ptr(), &mut st) } != 0 {
        return PreviewData {
            metadata_lines: meta_lines,
            body_title: "Preview".to_string(),
            body_lines: vec!["File no longer exists on disk or cannot be accessed.".to_string()],
            highlight_body_line: None,
        };
    }

    let mode = st.st_mode as u32;
    let perm_str = format_mode(mode);
    let size_str = format_bytes(st.st_size.max(0) as u64);
    let mtime_str = format_timestamp_local(st.st_mtime);
    let badge = type_flags.primary_badge().trim();

    meta_lines.push(format!("Type:     {badge}  |  Mode: {perm_str}"));
    meta_lines.push(format!("Size:     {size_str}  |  Modified: {mtime_str}"));

    let fs_path = Path::new(OsStr::from_bytes(path_bytes));
    let file_type = mode & libc::S_IFMT;

    if file_type == libc::S_IFLNK {
        match fs::read_link(fs_path) {
            Ok(target) => {
                meta_lines.push(format!(
                    "Target:   -> {}",
                    sanitize_for_terminal(target.as_os_str().as_bytes())
                ));
            }
            Err(e) => {
                meta_lines.push(format!("Target:   (unreadable: {e})"));
            }
        }
        // Preview target content if it resolves to a readable regular file or directory.
        match fs::metadata(fs_path) {
            Ok(target_meta) if target_meta.is_dir() => {
                return PreviewData {
                    metadata_lines: meta_lines,
                    body_title: "Directory contents (symlink target)".to_string(),
                    body_lines: read_dir_preview(fs_path),
                    highlight_body_line: None,
                };
            }
            Ok(target_meta) if target_meta.is_file() => {
                let (body_lines, hl) = read_file_preview(fs_path, focus_line);
                return PreviewData {
                    metadata_lines: meta_lines,
                    body_title: "Text preview (symlink target)".to_string(),
                    body_lines,
                    highlight_body_line: hl,
                };
            }
            _ => {
                return PreviewData {
                    metadata_lines: meta_lines,
                    body_title: "Symlink".to_string(),
                    body_lines: vec!["(Broken or unreadable symlink target)".to_string()],
                    highlight_body_line: None,
                };
            }
        }
    }

    if file_type == libc::S_IFDIR {
        return PreviewData {
            metadata_lines: meta_lines,
            body_title: "Directory contents".to_string(),
            body_lines: read_dir_preview(fs_path),
            highlight_body_line: None,
        };
    }

    if file_type == libc::S_IFREG {
        let (body_lines, hl) = read_file_preview(fs_path, focus_line);
        let body_title = match focus_line {
            Some(ln) => format!("Contents (line {ln})"),
            None => "Contents".to_string(),
        };
        return PreviewData {
            metadata_lines: meta_lines,
            body_title,
            body_lines,
            highlight_body_line: hl,
        };
    }

    PreviewData {
        metadata_lines: meta_lines,
        body_title: "Special file".to_string(),
        body_lines: vec!["(Special file — no preview available)".to_string()],
        highlight_body_line: None,
    }
}

fn read_dir_preview(path: &Path) -> Vec<String> {
    let rd = match fs::read_dir(path) {
        Ok(r) => r,
        Err(e) => return vec![format!("Failed to open directory: {e}")],
    };

    let mut items: Vec<(bool, String)> = Vec::new();
    let mut total = 0usize;

    for entry in rd.flatten() {
        total += 1;
        if items.len() < MAX_DIR_ITEMS * 2 {
            let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
            let mut label = sanitize_for_terminal(entry.file_name().as_bytes());
            if is_dir {
                label.push('/');
            }
            items.push((is_dir, label));
        }
    }

    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut lines: Vec<String> = items
        .into_iter()
        .take(MAX_DIR_ITEMS)
        .map(|(_, name)| name)
        .collect();

    if total == 0 {
        lines.push("(empty directory)".to_string());
    } else if total > MAX_DIR_ITEMS {
        lines.push(format!("… +{} more entries", total - MAX_DIR_ITEMS));
    }
    lines
}

fn read_file_preview(path: &Path, focus_line: Option<usize>) -> (Vec<String>, Option<usize>) {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) => return (vec![format!("Failed to read file: {e}")], None),
    };
    if !file.metadata().is_ok_and(|m| m.file_type().is_file()) {
        return (vec!["(Special file — no preview available)".to_string()], None);
    }

    if let Some(target_line) = focus_line {
        let start_line = target_line.saturating_sub(5).max(1);
        let end_line = start_line.saturating_add(MAX_PREVIEW_LINES);
        let mut reader = BufReader::new(file.take(MAX_FOCUS_PREVIEW_BYTES));

        // Probe first bytes for binary NUL before scanning any lines (safe even on multi-GB files with no '\n').
        match reader.fill_buf() {
            Ok([]) => return (vec!["(empty file)".to_string()], None),
            Ok(probe) if probe[..probe.len().min(512)].contains(&0) => {
                return (vec!["Binary file — no text preview available.".to_string()], None);
            }
            Ok(_) => {}
            Err(e) => return (vec![format!("Read error: {e}")], None),
        }

        let mut raw = Vec::new();
        let mut lines = Vec::new();
        let mut hl_idx = None;
        let mut cur_line = 0usize;

        while cur_line < end_line {
            let Ok(read_any) = read_line_bounded(&mut reader, &mut raw, MAX_PREVIEW_LINE_BYTES) else {
                break;
            };
            if !read_any {
                break;
            }
            cur_line += 1;
            if cur_line >= start_line {
                if cur_line == target_line {
                    hl_idx = Some(lines.len());
                }
                while raw.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
                    raw.pop();
                }
                let text = String::from_utf8_lossy(&raw).replace('\t', "    ");
                lines.push(format!(
                    "{cur_line:>5} │ {}",
                    sanitize_for_terminal(text.as_bytes())
                ));
            }
        }
        if lines.is_empty() {
            lines.push("(no printable lines)".to_string());
        }
        return (lines, hl_idx);
    }

    let mut buf = vec![0u8; MAX_PREVIEW_BYTES];
    let n = match file.read(&mut buf) {
        Ok(n) => n,
        Err(e) => return (vec![format!("Read error: {e}")], None),
    };
    buf.truncate(n);

    if n == 0 {
        return (vec!["(empty file)".to_string()], None);
    }

    // Binary check: NUL byte in first 512 bytes indicates binary data.
    let probe = &buf[..n.min(512)];
    if probe.contains(&0) {
        return (vec!["Binary file — no text preview available.".to_string()], None);
    }

    let text = String::from_utf8_lossy(&buf);
    let mut lines = Vec::new();
    for raw_line in text.lines().take(MAX_PREVIEW_LINES) {
        let expanded = raw_line.replace('\t', "    ");
        lines.push(sanitize_for_terminal(expanded.as_bytes()));
    }
    if lines.is_empty() {
        lines.push("(no printable lines)".to_string());
    }
    (lines, None)
}

/// Read one `\n`-terminated line into `out`, retaining at most `max_bytes` while draining
/// any remaining bytes of an overlong line so memory usage stays strictly O(1).
fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<bool> {
    out.clear();
    let mut read_any = false;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(read_any);
        }
        read_any = true;
        if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            let take = (nl + 1).min(max_bytes.saturating_sub(out.len()));
            out.extend_from_slice(&buf[..take]);
            reader.consume(nl + 1);
            return Ok(true);
        }
        let take = buf.len().min(max_bytes.saturating_sub(out.len()));
        out.extend_from_slice(&buf[..take]);
        let consumed = buf.len();
        reader.consume(consumed);
    }
}

pub fn format_mode(mode: u32) -> String {
    let kind = match mode & libc::S_IFMT {
        libc::S_IFDIR => 'd',
        libc::S_IFLNK => 'l',
        libc::S_IFREG => '-',
        libc::S_IFCHR => 'c',
        libc::S_IFBLK => 'b',
        libc::S_IFIFO => 'p',
        libc::S_IFSOCK => 's',
        _ => '?',
    };
    let mut s = String::with_capacity(18);
    s.push(kind);
    let bits = [
        (0o400, 'r'),
        (0o200, 'w'),
        (0o100, 'x'),
        (0o040, 'r'),
        (0o020, 'w'),
        (0o010, 'x'),
        (0o004, 'r'),
        (0o002, 'w'),
        (0o001, 'x'),
    ];
    for (mask, ch) in bits {
        s.push(if (mode & mask) != 0 { ch } else { '-' });
    }
    s.push_str(&format!(" ({:04o})", mode & 0o7777));
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn formats_unix_mode_strings() {
        assert_eq!(format_mode(libc::S_IFREG | 0o644), "-rw-r--r-- (0644)");
        assert_eq!(format_mode(libc::S_IFDIR | 0o755), "drwxr-xr-x (0755)");
        assert_eq!(format_mode(libc::S_IFLNK | 0o777), "lrwxrwxrwx (0777)");
    }

    #[test]
    fn text_view_splits_lines_and_finds_all_matching_lines() {
        let load = |data: &[u8], pattern| TextView::from_bytes(data.to_vec(), false, pattern);
        let v = load(b"Root\r\n\n\tx \x1b[31m root root\nlast", Some("root"));
        assert_eq!(v.line_count(), 4);
        assert_eq!(v.matches, vec![0, 2]);
        assert_eq!(v.line(0), "Root");
        assert_eq!(v.line(1), "");
        assert!(v.line(2).starts_with("    x ") && !v.line(2).contains('\x1b'));
        assert_eq!(v.line(3), "last");
        assert_eq!(load(b"a\nb\n", None).line_count(), 2);
        assert_eq!(load("x\nSÖKORD\nsökord".as_bytes(), Some("sökord")).matches, vec![1, 2]);
    }

    #[test]
    fn preview_detects_binary_and_sanitizes_text() {
        let dir = std::env::temp_dir().join(format!("flocate-prev-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let text_path = dir.join("sample.conf");
        let mut f = File::create(&text_path).unwrap();
        f.write_all(b"listen 80;\n\x1b[31mevil\x1b[0m\n").unwrap();
        fs::set_permissions(&text_path, fs::Permissions::from_mode(0o644)).unwrap();

        let prev = build_preview(text_path.as_os_str().as_bytes(), TypeFlags::CONF);
        assert!(prev.metadata_lines.iter().any(|l| l.contains("0644")));
        assert_eq!(prev.body_lines[0], "listen 80;");
        assert!(!prev.body_lines[1].contains('\x1b'));

        let bin_path = dir.join("prog.bin");
        let mut fb = File::create(&bin_path).unwrap();
        fb.write_all(b"\x7fELF\x02\x01\x01\x00\x00\x00").unwrap();
        let prev_bin = build_preview(bin_path.as_os_str().as_bytes(), TypeFlags::BIN);
        assert!(prev_bin.body_lines[0].contains("Binary file"));

        // Focus-line preview must handle usize::MAX without overflow and binary files without OOM
        let prev_max = build_preview_at_line(
            text_path.as_os_str().as_bytes(),
            TypeFlags::CONF,
            Some(usize::MAX),
        );
        assert!(!prev_max.body_lines.is_empty());

        let prev_bin_focus = build_preview_at_line(
            bin_path.as_os_str().as_bytes(),
            TypeFlags::BIN,
            Some(1),
        );
        assert!(prev_bin_focus.body_lines[0].contains("Binary file"));

        let _ = fs::remove_dir_all(&dir);
    }
}
