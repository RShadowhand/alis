//! The Windows clipboard as seen from inside WSL.
//!
//! A Linux Alis running under WSL usually has no X11 display, so the
//! clipboard library finds nothing to talk to. Windows' own clipboard is
//! still within reach through `powershell.exe`. The text travels as base64
//! in both directions, which keeps it clear of console code pages.

use crate::event::{AppEvent, Events};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use std::io::Write;
use std::process::{Command, Stdio};

const POWERSHELL: [&str; 2] = ["powershell.exe", "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe"];

const SET: &str = "$t = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String([Console]::In.ReadToEnd())); \
                   Set-Clipboard -Value $t";
/// (Right after something was copied the clipboard can be busy for a moment.)
const GET: &str = "$t = Get-Clipboard -Raw; if (-not $t) { Start-Sleep -Milliseconds 150; $t = Get-Clipboard -Raw }; \
                   if ($t) { [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($t)) }";

/// Is this a Linux process inside WSL (with Windows programs runnable)?
pub fn in_wsl() -> bool {
    cfg!(target_os = "linux")
        && (std::env::var_os("WSL_DISTRO_NAME").is_some()
            || std::path::Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists()
            || std::path::Path::new("/proc/sys/fs/binfmt_misc/WSLInterop-late").exists())
}

fn powershell(script: &str, input: &str) -> Option<String> {
    for program in POWERSHELL {
        let child = Command::new(program)
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else { continue };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input.as_bytes());
        }
        let out = child.wait_with_output().ok()?;
        return out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned());
    }
    None
}

/// Put text on the Windows clipboard, without making the caller wait.
pub fn copy(text: String) {
    if text.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        powershell(SET, &STANDARD.encode(text));
    });
}

/// Fetch the Windows clipboard; it arrives as `AppEvent::Paste`.
pub fn paste(events: Events) {
    std::thread::spawn(move || {
        let text = powershell(GET, "")
            .and_then(|out| STANDARD.decode(out.trim()).ok())
            .map(|bytes| String::from_utf8_lossy(&bytes).replace("\r\n", "\n"))
            .unwrap_or_default();
        let _ = events.send(AppEvent::Paste(text));
    });
}
