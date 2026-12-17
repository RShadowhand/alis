//! Starting programs that run on their own, outside Alis.

use anyhow::{Context, Result};
use std::process::{Command, Stdio};

/// Start a program without waiting for it, cut loose from this terminal.
/// A command that is just an address ("https://host", "rdp://host") is
/// opened with whatever the system uses for it.
pub fn detached(argv: &[String]) -> Result<()> {
    let (program, args) = argv.split_first().context("the command is empty")?;
    let start = |program: &str| {
        let mut cmd = if program.contains("://") {
            let mut cmd = opener();
            cmd.arg(program);
            cmd
        } else {
            Command::new(program)
        };
        cmd.args(args);
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP: no share in this
            // console, and Ctrl+C here is not for it.
            cmd.creation_flags(0x0000_0008 | 0x0000_0200);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // A process group of its own: it outlives this terminal.
            cmd.process_group(0);
        }
        cmd.spawn()
    };
    let mut child = match start(program) {
        // Installed, but not on the PATH: Windows knows where.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match app_path(program) {
            Some(path) => start(&path),
            None => Err(e),
        },
        other => other,
    }
    .with_context(|| format!("cannot start '{program}'"))?;
    // Nobody waits for the result, but the process must not be left a zombie.
    let _ = std::thread::Builder::new().name("launched".into()).spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Where a program is that was named without its folder and is not on the
/// PATH: Windows keeps a list of installed programs ("App Paths", what
/// Start > Run goes by) that has WinSCP, browsers and the like.
#[cfg(windows)]
fn app_path(program: &str) -> Option<String> {
    use std::os::windows::process::CommandExt;
    if program.contains(['\\', '/', ':']) {
        return None;
    }
    let name = if program.to_lowercase().ends_with(".exe") { program.to_string() } else { format!("{program}.exe") };
    ["HKCU", "HKLM"].iter().find_map(|root| {
        let key = format!(r"{root}\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{name}");
        let mut reg = Command::new("reg.exe");
        reg.args(["query", &key, "/ve"]).stdin(Stdio::null()).stderr(Stdio::null());
        // CREATE_NO_WINDOW: no console flashing up when Alis has none itself.
        let out = reg.creation_flags(0x0800_0000).output().ok().filter(|out| out.status.success())?;
        // "    (Default)    REG_SZ    C:\Program Files (x86)\WinSCP\WinSCP.exe"
        let text = String::from_utf8_lossy(&out.stdout);
        let value = text.lines().find_map(|line| line.split_once("REG_SZ"))?.1;
        let path = value.trim().trim_matches('"');
        (!path.is_empty() && std::path::Path::new(path).is_file()).then(|| path.to_string())
    })
}

#[cfg(not(windows))]
fn app_path(_program: &str) -> Option<String> {
    None
}

/// The system's way of opening an address.
fn opener() -> Command {
    if cfg!(windows) || crate::clip::in_wsl() {
        // (Inside WSL, Windows' programs can be started as they are.)
        let mut cmd = Command::new("rundll32.exe");
        cmd.arg("url.dll,FileProtocolHandler");
        cmd
    } else if cfg!(target_os = "macos") {
        Command::new("open")
    } else {
        Command::new("xdg-open")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_does_not_exist_is_reported() {
        let error = detached(&["alis-no-such-program-anywhere".to_string()]).unwrap_err();
        assert!(format!("{error:#}").contains("cannot start 'alis-no-such-program-anywhere'"));
        assert!(detached(&[]).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn installed_programs_are_found_without_the_path() {
        // Only a bare name is looked up, and only what is really there counts.
        assert_eq!(app_path(r"C:\somewhere\winscp.exe"), None);
        assert_eq!(app_path("alis-no-such-program-anywhere"), None);
        // (What is installed differs from machine to machine.)
        for name in ["msedge", "wordpad.exe", "winscp.exe"] {
            if let Some(path) = app_path(name) {
                println!("{name}: {path}");
                assert!(std::path::Path::new(&path).is_file());
            }
        }
    }
}
