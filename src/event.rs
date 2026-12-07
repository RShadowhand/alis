//! Messages flowing from background threads/tasks into the UI loop.

use crate::layout::PaneId;
use crate::sftp::SftpEvent;
use ratatui::crossterm::event::Event;
use std::sync::mpsc::Sender;
use tokio::sync::oneshot;

pub type Events = Sender<AppEvent>;

pub enum AppEvent {
    Input(Event),
    /// Terminal output (or a status line) for a pane.
    Output(PaneId, Vec<u8>),
    Connected(PaneId),
    /// The session ended; `Some` carries an error description.
    Closed(PaneId, Option<String>),
    /// A background connection needs an answer from the user.
    Prompt(PaneId, PromptReq),
    Sftp(PaneId, SftpEvent),
    /// The system clipboard's text, fetched in the background, to be pasted
    /// (empty when there was none).
    Paste(String),
    /// The terminal Alis runs in is gone (its window was closed).
    Hangup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptKind {
    /// Unknown host key: reply "yes" (remember), "once", or None (reject).
    HostKey,
    /// Hidden input (password / passphrase).
    Secret,
    /// Echoed input (keyboard-interactive question).
    Text,
}

pub struct PromptReq {
    pub kind: PromptKind,
    pub title: String,
    pub message: String,
    pub reply: oneshot::Sender<Option<String>>,
}

/// Ask the user something from an async task and wait for the answer.
pub async fn ask(
    events: &Events,
    pane: PaneId,
    kind: PromptKind,
    title: impl Into<String>,
    message: impl Into<String>,
) -> Option<String> {
    let (reply, rx) = oneshot::channel();
    let req = PromptReq { kind, title: title.into(), message: message.into(), reply };
    events.send(AppEvent::Prompt(pane, req)).ok()?;
    rx.await.ok().flatten()
}

/// Print a dim status line into a pane.
pub fn say(events: &Events, pane: PaneId, text: impl AsRef<str>) {
    let line = format!("\x1b[2m{}\x1b[0m\r\n", text.as_ref());
    let _ = events.send(AppEvent::Output(pane, line.into_bytes()));
}
