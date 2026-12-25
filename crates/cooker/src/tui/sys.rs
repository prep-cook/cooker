//! The desktop helpers Go's TUI calls: `openBrowser` (internal/tui/browser.go) and
//! `clipboard.WriteAll` (github.com/atotto/clipboard v0.1.4).
use std::io::Write;
use std::process::{Command, Stdio};

/// Go `openBrowser`: starts the Linux opener without waiting for it.
pub fn open_browser(url: &str) -> std::io::Result<()> {
    Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
}

/// atotto's copy command: wl-copy under Wayland (when wl-paste exists too), then
/// xclip, then xsel.
fn copy_command(wayland: bool, on_path: impl Fn(&str) -> bool) -> Option<Vec<&'static str>> {
    if wayland && on_path("wl-copy") && on_path("wl-paste") {
        return Some(vec!["wl-copy"]);
    }
    [
        vec!["xclip", "-in", "-selection", "clipboard"],
        vec!["xsel", "--input", "--clipboard"],
    ]
    .into_iter()
    .find(|args| on_path(args[0]))
}

/// Go `clipboard.WriteAll`.
pub fn write_clipboard(text: &str) -> Result<(), String> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let Some(args) = copy_command(wayland, on_path) else {
        return Err("No clipboard utilities available. Please install xsel, xclip, or wl-clipboard.".into());
    };
    let mut child = Command::new(args[0])
        .args(&args[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("exit status {}", status.code().unwrap_or(-1)))
    }
}

#[cfg(test)]
mod tests {
    use super::copy_command;

    #[test]
    fn clipboard_selects_only_linux_backends() {
        assert_eq!(
            copy_command(false, |name| matches!(name, "termux-clipboard-set" | "clip.exe")),
            None
        );
        assert_eq!(
            copy_command(true, |name| matches!(name, "wl-copy" | "wl-paste" | "xclip")),
            Some(vec!["wl-copy"])
        );
        assert_eq!(
            copy_command(false, |name| name == "xclip"),
            Some(vec!["xclip", "-in", "-selection", "clipboard"])
        );
        assert_eq!(
            copy_command(false, |name| name == "xsel"),
            Some(vec!["xsel", "--input", "--clipboard"])
        );
    }
}
