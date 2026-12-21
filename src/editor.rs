use std::env;
use std::ffi::OsString;
use std::fs::{self, Metadata, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::config::EditorConfig;
use crate::security::is_running_as_root;

/// Resolve the CLI editor command for TUI (`config.editor.cli` -> `$EDITOR` -> `$VISUAL` -> `vi`).
pub fn resolve_cli_editor(cfg: &EditorConfig) -> String {
    if let Some(ref cli) = cfg.cli {
        let trimmed = cli.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    for var in ["EDITOR", "VISUAL"] {
        if let Ok(val) = env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "vi".to_string()
}

/// Resolve the graphical editor command for Web UI (`config.editor.gui` -> `xdg-open`).
pub fn resolve_gui_editor(cfg: &EditorConfig) -> String {
    if let Some(ref gui) = cfg.gui {
        let trimmed = gui.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "xdg-open".to_string()
}

/// Build an OS `Command` for launching `editor_spec` on `path` without shell interpolation,
/// passing line-jump flags for well-known CLI/GUI editors when `line` is provided.
pub fn build_editor_command(
    editor_spec: &str,
    path: &Path,
    line: Option<usize>,
) -> Result<(Command, String), String> {
    let mut parts = editor_spec.split_whitespace();
    let Some(program) = parts.next() else {
        return Err("Empty editor command.".to_string());
    };

    let mut cmd = Command::new(program);
    for arg in parts {
        cmd.arg(arg);
    }

    let base_name = Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program)
        .to_ascii_lowercase();

    if let Some(ln) = line.filter(|&n| n > 0) {
        match base_name.as_str() {
            "vim" | "nvim" | "vi" | "nano" | "emacs" | "emacsclient" | "micro" | "joe"
            | "less" | "gedit" | "gnome-text-editor" => {
                cmd.arg(format!("+{ln}"));
                cmd.arg("--");
                cmd.arg(path);
            }
            "code" | "codium" | "code-insiders" => {
                cmd.arg("--goto");
                cmd.arg(path_with_line(path, ln));
            }
            "hx" | "helix" | "zed" | "subl" | "sublime_text" => {
                cmd.arg("--");
                cmd.arg(path_with_line(path, ln));
            }
            "kate" | "kwrite" => {
                cmd.arg("-l");
                cmd.arg(ln.to_string());
                cmd.arg("--");
                cmd.arg(path);
            }
            _ => {
                cmd.arg(path);
            }
        }
    } else {
        match base_name.as_str() {
            "vim" | "nvim" | "vi" | "nano" | "emacs" | "emacsclient" | "micro" | "joe"
            | "less" | "gedit" | "gnome-text-editor" | "kate" | "kwrite" | "hx" | "helix"
            | "zed" | "subl" | "sublime_text" | "code" | "codium" | "code-insiders" => {
                cmd.arg("--");
                cmd.arg(path);
            }
            _ => {
                cmd.arg(path);
            }
        }
    }

    Ok((cmd, base_name))
}

fn path_with_line(path: &Path, line: usize) -> OsString {
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(":{line}"));
    os
}

fn ensure_regular_file(path: &Path) -> Result<Metadata, String> {
    let meta = fs::metadata(path).map_err(|e| format!("Cannot access file: {e}"))?;
    if !meta.is_file() {
        return Err("Only files can be opened in the editor.".to_string());
    }
    Ok(meta)
}

/// Block launching desktop launchers, AppImages, and executable binaries through the generic
/// `xdg-open` fallback so `/api/open` does not inadvertently execute arbitrary handlers.
fn ensure_safe_for_xdg_open(path: &Path, meta: &Metadata) -> Result<(), String> {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "desktop" | "directory" | "appimage" | "exe" | "msi" | "jar" | "url" | "webloc"
        ) {
            return Err(format!(
                "Refusing to launch '.{lower}' via xdg-open; configure [editor] gui in config.toml."
            ));
        }
    }
    if (meta.permissions().mode() & 0o111) != 0 {
        return Err(
            "Refusing to open executable file via xdg-open; configure [editor] gui in config.toml."
                .to_string(),
        );
    }
    Ok(())
}

/// Whether opening `path` in its default application cannot start a program that the file contains.
pub fn is_safe_to_open(path: &Path) -> bool {
    ensure_regular_file(path).and_then(|meta| ensure_safe_for_xdg_open(path, &meta)).is_ok()
}

/// Launch the configured CLI editor interactively on `/dev/tty` and wait for it to finish.
pub fn open_in_cli_editor(
    cfg: &EditorConfig,
    path: &Path,
    line: Option<usize>,
) -> Result<(), String> {
    let _ = ensure_regular_file(path)?;
    let spec = resolve_cli_editor(cfg);
    let (mut cmd, name) = build_editor_command(&spec, path, line)?;

    // Attach editor directly to `/dev/tty` so it works cleanly even when `flocate -i`'s stdout is captured.
    let tty_in = OpenOptions::new()
        .read(true)
        .open("/dev/tty")
        .map_err(|e| format!("Failed to open /dev/tty for editor: {e}"))?;
    let tty_out = OpenOptions::new()
        .write(true)
        .open("/dev/tty")
        .map_err(|e| format!("Failed to open /dev/tty for editor: {e}"))?;
    let tty_err = tty_out
        .try_clone()
        .map_err(|e| format!("Failed to clone /dev/tty: {e}"))?;

    cmd.stdin(Stdio::from(tty_in))
        .stdout(Stdio::from(tty_out))
        .stderr(Stdio::from(tty_err));

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to launch CLI editor '{name}': {e}"))?;
    let _ = child.wait();
    Ok(())
}

/// Launch the configured graphical editor detached (for Web UI) without blocking.
pub fn open_in_gui_editor(
    cfg: &EditorConfig,
    path: &Path,
    line: Option<usize>,
) -> Result<String, String> {
    let meta = ensure_regular_file(path)?;
    let spec = resolve_gui_editor(cfg);
    let (mut cmd, name) = build_editor_command(&spec, path, line)?;
    if name == "xdg-open" {
        ensure_safe_for_xdg_open(path, &meta)?;
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to launch graphical editor '{name}': {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(name)
}

/// Show `path` in the file manager of the desktop: the directory itself, or else the one it is in. Returns
/// the directory.
pub fn open_folder(path: &Path, is_dir: bool) -> Result<&Path, String> {
    if is_running_as_root() {
        return Err("The file manager is not started as root.".to_string());
    }
    if ["WAYLAND_DISPLAY", "DISPLAY"].iter().all(|var| env::var_os(var).is_none_or(|v| v.is_empty())) {
        return Err("There is no desktop here to open the folder on.".to_string());
    }
    let folder = if is_dir { path } else { path.parent().unwrap_or(path) };
    if !fs::metadata(folder).map_err(|e| format!("Cannot access the folder: {e}"))?.is_dir() {
        return Err("The folder no longer exists.".to_string());
    }
    let mut child = Command::new("xdg-open")
        .arg(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0) // stays open when the terminal is closed
        .spawn()
        .map_err(|e| format!("xdg-open could not be started: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_cli_and_gui_editor_from_config() {
        let cfg = EditorConfig {
            cli: Some("nvim -O".to_string()),
            gui: Some("code".to_string()),
        };
        assert_eq!(resolve_cli_editor(&cfg), "nvim -O");
        assert_eq!(resolve_gui_editor(&cfg), "code");

        let default_cfg = EditorConfig::default();
        assert_eq!(resolve_gui_editor(&default_cfg), "xdg-open");
    }

    #[test]
    fn builds_line_jump_args_for_known_editors() {
        let p = Path::new("/etc/nginx/nginx.conf");

        let (cmd_vim, name_vim) = build_editor_command("nvim", p, Some(42)).unwrap();
        assert_eq!(name_vim, "nvim");
        let args: Vec<&str> = cmd_vim
            .get_args()
            .map(|a| a.to_str().unwrap())
            .collect();
        assert_eq!(args, vec!["+42", "--", "/etc/nginx/nginx.conf"]);

        let (cmd_code, _) = build_editor_command("code", p, Some(42)).unwrap();
        let args_code: Vec<&str> = cmd_code
            .get_args()
            .map(|a| a.to_str().unwrap())
            .collect();
        assert_eq!(args_code, vec!["--goto", "/etc/nginx/nginx.conf:42"]);

        let (cmd_xdg, _) = build_editor_command("xdg-open", p, Some(42)).unwrap();
        let args_xdg: Vec<&str> = cmd_xdg
            .get_args()
            .map(|a| a.to_str().unwrap())
            .collect();
        assert_eq!(args_xdg, vec!["/etc/nginx/nginx.conf"]);
    }

    #[test]
    fn xdg_open_blocks_desktop_launchers_and_executables() {
        let dir = std::env::temp_dir().join(format!("flocate-ed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let desktop = dir.join("evil.desktop");
        fs::write(&desktop, "[Desktop Entry]\nExec=id\n").unwrap();
        let meta_d = fs::metadata(&desktop).unwrap();
        assert!(ensure_safe_for_xdg_open(&desktop, &meta_d).is_err());

        let bin = dir.join("script.sh");
        fs::write(&bin, "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        let meta_b = fs::metadata(&bin).unwrap();
        assert!(ensure_safe_for_xdg_open(&bin, &meta_b).is_err());

        let txt = dir.join("notes.txt");
        fs::write(&txt, "hello").unwrap();
        fs::set_permissions(&txt, fs::Permissions::from_mode(0o644)).unwrap();
        let meta_t = fs::metadata(&txt).unwrap();
        assert!(ensure_safe_for_xdg_open(&txt, &meta_t).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }
}
