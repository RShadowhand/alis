//! Run a local program (the system `ssh`/`scp` binary or a shell) in a PTY.

use crate::event::{AppEvent, Events};
use crate::layout::PaneId;
use anyhow::{Context, Result};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::sync::mpsc::{Sender, channel};

pub struct PtyHandle {
    master: Box<dyn MasterPty + Send>,
    tx: Sender<Vec<u8>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
}

impl PtyHandle {
    pub fn write(&self, data: &[u8]) {
        let _ = self.tx.send(data.to_vec());
    }

    pub fn resize(&self, rows: u16, cols: u16) {
        let _ = self.master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
    }
}

impl Drop for PtyHandle {
    fn drop(&mut self) {
        let _ = self.killer.kill();
    }
}

pub fn spawn(
    cmd: CommandBuilder,
    pane: PaneId,
    rows: u16,
    cols: u16,
    events: Events,
) -> Result<PtyHandle> {
    let program = cmd.get_argv().first().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let pair = native_pty_system()
        .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
        .context("cannot allocate a pseudo terminal")?;
    let mut child = pair
        .slave
        .spawn_command(cmd)
        .with_context(|| format!("cannot start '{program}'"))?;
    drop(pair.slave);
    let killer = child.clone_killer();

    let mut reader = pair.master.try_clone_reader()?;
    let mut writer = pair.master.take_writer()?;

    // Output pump.
    let out = events.clone();
    std::thread::Builder::new().name("pty-read".into()).spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if out.send(AppEvent::Output(pane, buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }
        }
    })?;

    // Input pump: keeps slow/blocked PTY writes off the UI thread.
    let (tx, rx) = channel::<Vec<u8>>();
    std::thread::Builder::new().name("pty-write".into()).spawn(move || {
        while let Ok(data) = rx.recv() {
            if writer.write_all(&data).is_err() || writer.flush().is_err() {
                break;
            }
        }
    })?;

    // Exit watcher. On Windows the ConPTY read side does not reach EOF until
    // the pseudo console is closed, so the child's exit is the real signal.
    std::thread::Builder::new().name("pty-wait".into()).spawn(move || {
        let status = child.wait();
        // Give the reader a moment to deliver the final output first.
        std::thread::sleep(std::time::Duration::from_millis(120));
        let message = match status {
            Ok(s) if s.success() => None,
            Ok(s) => Some(format!("exited with status {}", s.exit_code())),
            Err(e) => Some(e.to_string()),
        };
        let _ = events.send(AppEvent::Closed(pane, message));
    })?;

    Ok(PtyHandle { master: pair.master, tx, killer })
}

/// Split a command-line fragment into arguments, honoring quotes.
pub fn split_args(text: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut pending = false;
    for c in text.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                pending = true;
            }
            None if c.is_whitespace() => {
                if pending || !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                    pending = false;
                }
            }
            None => cur.push(c),
        }
    }
    if pending || !cur.is_empty() {
        args.push(cur);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::split_args;

    #[test]
    fn args() {
        assert_eq!(
            split_args(r#"-J jump -o "ProxyCommand=nc %h %p" -v"#),
            vec!["-J", "jump", "-o", "ProxyCommand=nc %h %p", "-v"]
        );
        assert!(split_args("   ").is_empty());
    }
}
