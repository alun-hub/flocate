use std::ffi::CString;
use std::io::{self, BufWriter, Write};

use crate::classify::TypeFlags;
use crate::index::format::EntryRecord;
use crate::search::content::{ContentSearchHit, MAX_SNIPPET_CHARS, content_marks};
use crate::search::matcher::highlight_positions;
use crate::search::query::Query;
use crate::search::ranker::SearchHit;
use crate::search::set::{HitVerifier, IndexSet};
use crate::tui::preview::TextView;

#[derive(Clone, Copy, Debug)]
pub struct OutputOptions {
    pub is_tty: bool,
    pub plain: bool,
    pub print0: bool,
    pub no_check: bool,
    /// Maximum number of files.
    pub limit: Option<usize>,
    /// For a content search, write every line that matches instead of the first one of each file.
    pub all_matches: bool,
}

/// Stream ranked search hits to `writer`, lazily checking existence via `lstat` unless `no_check`.
/// Handles `BrokenPipe` cleanly without error and returns the number of emitted hits.
pub fn write_hits<W: Write>(
    writer: W,
    set: &IndexSet,
    hits: &[SearchHit],
    query: &Query,
    opts: OutputOptions,
) -> io::Result<usize> {
    let mut out = BufWriter::with_capacity(16 * 1024, writer);
    let use_color = opts.is_tty && !opts.plain && !opts.print0;
    let mut full_path = Vec::with_capacity(256);
    let mut verifier = HitVerifier::new(set, opts.no_check);
    let mut emitted = 0usize;

    for hit in hits {
        if let Some(lim) = opts.limit {
            if emitted >= lim {
                break;
            }
        }
        let Some((index, entry)) = verifier.verify(hit, &mut full_path) else {
            continue;
        };

        let res = if use_color {
            let dir_path = index.dir_path(entry.dir_id).unwrap_or(b"");
            let name = index.entry_name(entry).unwrap_or(b"");
            let noise = index
                .dirs()
                .get(entry.dir_id as usize)
                .map(|d| d.noise_level)
                .unwrap_or(0);
            write_detail(&mut out, query, hit).and_then(|()| {
                write_colored_row(&mut out, entry, dir_path, name, noise, &query.terms)
            })
        } else {
            write_raw_row(&mut out, &full_path, opts.print0)
        };

        match res {
            Ok(()) => emitted += 1,
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Ok(emitted),
            Err(e) => return Err(e),
        }
    }

    match out.flush() {
        Ok(()) => Ok(emitted),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(emitted),
        Err(e) => Err(e),
    }
}

/// Stream content-grep hits to `writer`. In TTY mode displays `path:line  snippet`;
/// when piped or with `--plain`/`-0`, writes raw path bytes so scripts (`xargs`) keep working.
/// With `all_matches`, the latter become `path:line:text` as written by `grep -n`, or with `-0`
/// a NUL byte after the path like `grep -nZ`. Returns the number of files.
pub fn write_content_hits<W: Write>(
    writer: W,
    set: &IndexSet,
    hits: &[ContentSearchHit],
    query: &Query,
    opts: OutputOptions,
) -> io::Result<usize> {
    let mut out = BufWriter::with_capacity(16 * 1024, writer);
    let use_color = opts.is_tty && !opts.plain && !opts.print0;
    let mut full_path = Vec::with_capacity(256);
    // The file was just read, so only the visibility of shared entries needs checking.
    let mut verifier = HitVerifier::new(set, true);
    let mut emitted = 0usize;

    for ch in hits {
        if let Some(lim) = opts.limit {
            if emitted >= lim {
                break;
            }
        }
        let Some((index, entry)) = verifier.verify(&ch.hit, &mut full_path) else {
            continue;
        };

        // If the file was changed or removed since it was searched, the first match is all there is.
        let text = if opts.all_matches {
            TextView::load(&full_path, query.content_query.as_deref())
                .filter(|t| !t.matches.is_empty())
        } else {
            None
        };

        let res = if use_color {
            let dir_path = index.dir_path(entry.dir_id).unwrap_or(b"");
            let name = index.entry_name(entry).unwrap_or(b"");
            let noise = index
                .dirs()
                .get(entry.dir_id as usize)
                .map(|d| d.noise_level)
                .unwrap_or(0);
            let mut write_row = |line_no, snippet: &str| {
                write_detail(&mut out, query, &ch.hit)?;
                write_colored_content_row(
                    &mut out,
                    entry,
                    dir_path,
                    name,
                    noise,
                    &query.terms,
                    line_no,
                    snippet,
                    query.content_query.as_deref().unwrap_or(""),
                )
            };
            match &text {
                Some(text) => text.matches.iter().try_for_each(|&i| {
                    let snippet: String = text
                        .line(i)
                        .trim_start()
                        .chars()
                        .take(MAX_SNIPPET_CHARS)
                        .collect();
                    write_row(i + 1, &snippet)
                }),
                None => write_row(ch.content.line_no, &ch.content.line_text),
            }
        } else if let Some(text) = &text {
            text.matches.iter().try_for_each(|&i| {
                out.write_all(&full_path)?;
                write!(out, "{}{}:", if opts.print0 { '\0' } else { ':' }, i + 1)?;
                if opts.is_tty {
                    // The file could contain control sequences.
                    out.write_all(text.line(i).as_bytes())?;
                } else {
                    out.write_all(text.raw_line(i))?;
                }
                out.write_all(b"\n")
            })
        } else if opts.all_matches {
            out.write_all(&full_path).and_then(|()| {
                let separator = if opts.print0 { '\0' } else { ':' };
                writeln!(
                    out,
                    "{separator}{}:{}",
                    ch.content.line_no, ch.content.line_text
                )
            })
        } else {
            write_raw_row(&mut out, &full_path, opts.print0)
        };

        match res {
            Ok(()) => emitted += 1,
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Ok(emitted),
            Err(e) => return Err(e),
        }
    }

    match out.flush() {
        Ok(()) => Ok(emitted),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(emitted),
        Err(e) => Err(e),
    }
}

/// Time of change or size in front of the row, if the query is about it.
fn write_detail<W: Write>(out: &mut W, query: &Query, hit: &SearchHit) -> io::Result<()> {
    match query.detail() {
        Some(detail) => write!(
            out,
            "\x1b[36m{:>w$}\x1b[0m  ",
            detail.format(hit.value),
            w = detail.width()
        ),
        None => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
fn write_colored_content_row<W: Write>(
    out: &mut W,
    entry: &EntryRecord,
    dir_path: &[u8],
    name: &[u8],
    noise_level: u8,
    terms: &[crate::search::query::QueryTerm],
    line_no: usize,
    snippet: &str,
    pattern: &str,
) -> io::Result<()> {
    let tf = TypeFlags(entry.type_flags);
    let (badge, badge_color) = badge_style(tf);
    write!(out, "\x1b[{badge_color}m[{badge}]\x1b[0m ")?;

    let dir_color = if noise_level >= 2 { "2;90" } else { "90" };
    write!(out, "\x1b[{dir_color}m")?;
    write_sanitized_bytes(out, dir_path)?;
    if dir_path != b"/" && !dir_path.ends_with(b"/") {
        out.write_all(b"/")?;
    }
    out.write_all(b"\x1b[0m")?;

    let marks = highlight_positions(name, terms);
    write_highlighted_sanitized(out, name, &marks, "")?;
    write!(out, "\x1b[0;36m:{line_no}\x1b[0m  ")?;
    write_highlighted_sanitized(
        out,
        snippet.as_bytes(),
        &content_marks(snippet, pattern),
        "90",
    )?;
    out.write_all(b"\x1b[0m\n")
}

fn write_raw_row<W: Write>(out: &mut W, path: &[u8], print0: bool) -> io::Result<()> {
    out.write_all(path)?;
    if print0 {
        out.write_all(b"\0")
    } else {
        out.write_all(b"\n")
    }
}

fn write_colored_row<W: Write>(
    out: &mut W,
    entry: &EntryRecord,
    dir_path: &[u8],
    name: &[u8],
    noise_level: u8,
    terms: &[crate::search::query::QueryTerm],
) -> io::Result<()> {
    let tf = TypeFlags(entry.type_flags);
    let (badge, badge_color) = badge_style(tf);

    // Badge
    write!(out, "\x1b[{badge_color}m[{badge}]\x1b[0m ")?;

    // Directory prefix (dimmed; extra dim for noisy dirs)
    let dir_color = if noise_level >= 2 { "2;90" } else { "90" };
    write!(out, "\x1b[{dir_color}m")?;
    write_sanitized_bytes(out, dir_path)?;
    if dir_path != b"/" && !dir_path.ends_with(b"/") {
        out.write_all(b"/")?;
    }
    out.write_all(b"\x1b[0m")?;

    // Filename with matched character highlighting & control-char sanitization
    let marks = highlight_positions(name, terms);
    let base_style = if noise_level >= 2 {
        "2"
    } else if tf.contains(TypeFlags::DIR) {
        "1;34"
    } else {
        ""
    };

    write_highlighted_sanitized(out, name, &marks, base_style)?;

    out.write_all(b"\x1b[0m\n")
}

/// Sanitize raw bytes for safe terminal output (escapes control characters and ESC sequences).
pub fn sanitize_for_terminal(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for ch in String::from_utf8_lossy(bytes).chars() {
        if ch.is_control() {
            let code = ch as u32;
            if code <= 0xff {
                out.push_str(&format!("\\x{code:02x}"));
            } else {
                out.push('?');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn write_sanitized_bytes<W: Write>(out: &mut W, bytes: &[u8]) -> io::Result<()> {
    // Fast path for clean printable ASCII/UTF-8 without control bytes.
    if !bytes.iter().any(|&b| b < 0x20 || b == 0x7f || b == 0xc2) {
        return out.write_all(bytes);
    }
    let clean = sanitize_for_terminal(bytes);
    out.write_all(clean.as_bytes())
}

/// Write `bytes` with highlight spans aligned on UTF-8 character boundaries and all C0/C1
/// control characters escaped cleanly without corrupting multi-byte UTF-8 sequences.
fn write_highlighted_sanitized<W: Write>(
    out: &mut W,
    bytes: &[u8],
    marks: &[bool],
    base_style: &str,
) -> io::Result<()> {
    let mut in_hl = false;
    if !base_style.is_empty() {
        write!(out, "\x1b[{base_style}m")?;
    }

    let mut byte_pos = 0usize;
    let transition = |out: &mut W, want_hl: bool, in_hl: &mut bool| -> io::Result<()> {
        if want_hl != *in_hl {
            if want_hl {
                out.write_all(b"\x1b[1;33m")?;
            } else if !base_style.is_empty() {
                write!(out, "\x1b[0;{base_style}m")?;
            } else {
                out.write_all(b"\x1b[0m")?;
            }
            *in_hl = want_hl;
        }
        Ok(())
    };

    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            let blen = ch.len_utf8();
            let want_hl = marks
                .get(byte_pos..byte_pos + blen)
                .is_some_and(|s| s.iter().any(|&m| m));
            transition(out, want_hl, &mut in_hl)?;
            if ch.is_control() {
                let code = ch as u32;
                if code <= 0xff {
                    write!(out, "\\x{code:02x}")?;
                } else {
                    out.write_all(b"?")?;
                }
            } else {
                let mut buf = [0u8; 4];
                out.write_all(ch.encode_utf8(&mut buf).as_bytes())?;
            }
            byte_pos += blen;
        }
        let inv = chunk.invalid();
        if !inv.is_empty() {
            let blen = inv.len();
            let want_hl = marks
                .get(byte_pos..byte_pos + blen)
                .is_some_and(|s| s.iter().any(|&m| m));
            transition(out, want_hl, &mut in_hl)?;
            out.write_all("\u{FFFD}".as_bytes())?;
            byte_pos += blen;
        }
    }

    Ok(())
}

fn badge_style(tf: TypeFlags) -> (&'static str, &'static str) {
    let badge = tf.primary_badge();
    let color = if tf.contains(TypeFlags::DIR) {
        "1;34"
    } else if tf.contains(TypeFlags::CONF) {
        "33"
    } else if tf.contains(TypeFlags::LIB) {
        "35"
    } else if tf.contains(TypeFlags::SCRIPT) {
        "32"
    } else if tf.contains(TypeFlags::BIN) {
        "1;32"
    } else if tf.contains(TypeFlags::LOG) {
        "31"
    } else if tf.contains(TypeFlags::CODE) {
        "36"
    } else if tf.contains(TypeFlags::DOC) {
        "37"
    } else if tf.contains(TypeFlags::ARCHIVE) {
        "91"
    } else if tf.contains(TypeFlags::MEDIA) {
        "95"
    } else if tf.contains(TypeFlags::LINK) {
        "96"
    } else {
        "90"
    };
    (badge, color)
}

/// Check existence of raw byte path without following symlinks (`lstat`).
pub fn exists_lstat(path: &[u8]) -> bool {
    let Ok(c_path) = CString::new(path) else {
        return false;
    };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    unsafe { libc::lstat(c_path.as_ptr(), &mut st) == 0 }
}

/// Time of the last change in nanoseconds, and size in bytes, without following symbolic links.
pub fn file_times_and_size(path: &[u8]) -> Option<(i64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(std::ffi::OsStr::from_bytes(path)).ok()?;
    let changed = meta
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec());
    Some((changed, meta.len()))
}

/// Format Unix timestamp (seconds) as local time `yyyy-mm-dd HH:mm` (24h).
pub fn format_timestamp_local(unix_secs: i64) -> String {
    // `libc::time_t` is marked deprecated on musl only because its width is changing on 32-bit.
    #[allow(deprecated)]
    let t = unix_secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let res = unsafe { libc::localtime_r(&t, &mut tm) };
    if res.is_null() {
        return format!("{unix_secs}");
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_with_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn stdout_is_tty() -> bool {
    unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 }
}

pub fn stdin_and_stdout_are_tty() -> bool {
    unsafe { libc::isatty(libc::STDIN_FILENO) == 1 && libc::isatty(libc::STDOUT_FILENO) == 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_ansi_escape_and_newlines() {
        let evil = b"hello\x1b[31mred\nline2\r\x7f";
        let clean = sanitize_for_terminal(evil);
        assert!(!clean.contains('\x1b'));
        assert!(!clean.contains('\n'));
        assert!(!clean.contains('\r'));
        assert!(clean.contains("\\x1b"));
        assert!(clean.contains("\\x0a"));
    }

    #[test]
    fn highlighted_output_preserves_utf8_0x9b_and_escapes_c1_osc() {
        // `ě` is UTF-8 [0xC4, 0x9B], `ś` is [0xC5, 0x9B]; `\u{009D}` is C1 OSC [0xC2, 0x9D].
        let name = "ěś_file\u{009D}x".as_bytes();
        let marks = vec![false; name.len()];
        let mut out = Vec::new();
        write_highlighted_sanitized(&mut out, name, &marks, "").unwrap();
        let rendered = String::from_utf8(out).expect("must remain valid UTF-8");
        assert!(rendered.contains("ěś_file"), "rendered: {rendered}");
        assert!(!rendered.contains('\u{009D}'));
        assert!(rendered.contains("\\x9d"), "rendered: {rendered}");
    }
}
