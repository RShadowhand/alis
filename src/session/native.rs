//! Built-in SSH client (russh): connect, verify host key, authenticate, and
//! run an interactive shell channel.

use crate::config::{Auth, Host, expand_tilde, home_dir};
use crate::event::{AppEvent, Events, PromptKind, ask, say};
use crate::layout::PaneId;
use anyhow::{Context, Result, anyhow, bail};
use russh::keys::agent::client::{AgentClient, AgentStream};
use russh::keys::agent::AgentIdentity;
use russh::keys::{
    Algorithm, HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, check_known_hosts,
    known_hosts::learn_known_hosts, load_secret_key,
};
use russh::client::{self, AuthResult, KeyboardInteractiveAuthResponse};
use russh::{ChannelMsg, Disconnect, MethodKind};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use zeroize::Zeroizing;

/// Everything needed to log in to a host.
#[derive(Clone)]
pub struct Creds {
    pub host: Host,
    pub password: Option<Zeroizing<String>>,
    pub passphrase: Option<Zeroizing<String>>,
}

pub struct Client {
    host: String,
    port: u16,
    pane: PaneId,
    events: Events,
}

impl client::Handler for Client {
    type Error = anyhow::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = server_public_key.public_key();
        let fingerprint = key.fingerprint(HashAlg::Sha256);
        match check_known_hosts(&self.host, self.port, &key) {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(russh::keys::Error::KeyChanged { line }) => {
                say(
                    &self.events,
                    self.pane,
                    format!(
                        "\x1b[0;1;31mHOST KEY HAS CHANGED for {}:{} (known_hosts line {line}).\x1b[0m\r\n\
                         Offered key: {} {fingerprint}\r\n\
                         This may be a man-in-the-middle attack. Refusing to connect.\r\n\
                         If the change is expected, remove the old entry from ~/.ssh/known_hosts.",
                        self.host,
                        self.port,
                        key.algorithm()
                    ),
                );
                return Ok(false);
            }
            // Unreadable known_hosts: treat the host as unknown and ask.
            Err(_) => {}
        }
        let message = format!(
            "The authenticity of host '{}' (port {}) can't be established.\n\
             {} key fingerprint is:\n{fingerprint}\n\n\
             Trust this host?",
            self.host,
            self.port,
            key.algorithm(),
        );
        let answer = ask(&self.events, self.pane, PromptKind::HostKey, "Unknown host key", message).await;
        match answer.as_deref() {
            Some("yes") => {
                if let Err(e) = learn_known_hosts(&self.host, self.port, &key) {
                    say(&self.events, self.pane, format!("Could not update known_hosts: {e}"));
                }
                Ok(true)
            }
            Some("once") => Ok(true),
            _ => Ok(false),
        }
    }

    async fn auth_banner(
        &mut self,
        banner: &str,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        let text = banner.replace('\n', "\r\n");
        let _ = self.events.send(AppEvent::Output(self.pane, text.into_bytes()));
        Ok(())
    }
}

pub type Handle = client::Handle<Client>;

/// Open a TCP connection, verify the host key and authenticate.
pub async fn connect(creds: &Creds, pane: PaneId, events: &Events) -> Result<Handle> {
    let host = &creds.host;
    let user = host.effective_user();
    say(events, pane, format!("Connecting to {} (built-in client) ...", host.display()));

    let stream = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::net::TcpStream::connect((host.host.as_str(), host.port)),
    )
    .await
    .map_err(|_| anyhow!("connection timed out"))?
    .with_context(|| format!("cannot connect to {}:{}", host.host, host.port))?;
    let _ = stream.set_nodelay(true);

    let config = Arc::new(client::Config {
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 4,
        ..Default::default()
    });
    let handler =
        Client { host: host.host.clone(), port: host.port, pane, events: events.clone() };
    let mut handle = client::connect_stream(config, stream, handler)
        .await
        .map_err(|e| anyhow!("handshake failed: {e:#}"))?;

    let mut ok = match host.auth {
        Auth::Agent => agent_auth(&mut handle, &user, pane, events).await?,
        Auth::Key => key_auth(&mut handle, &user, creds, pane, events).await?,
        Auth::Password => false,
    };
    if !ok {
        ok = password_auth(&mut handle, &user, creds, pane, events).await?;
    }
    if !ok {
        bail!("authentication failed");
    }
    Ok(handle)
}

async fn rsa_hash(handle: &Handle) -> Option<HashAlg> {
    handle.best_supported_rsa_hash().await.ok().flatten().flatten()
}

async fn agent_auth(handle: &mut Handle, user: &str, pane: PaneId, events: &Events) -> Result<bool> {
    #[cfg(unix)]
    {
        match AgentClient::connect_env().await {
            Ok(agent) => return agent_auth_with(handle, user, agent).await,
            Err(e) => say(events, pane, format!("ssh-agent not available: {e}")),
        }
    }
    #[cfg(windows)]
    {
        if let Ok(agent) = AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await {
            if agent_auth_with(handle, user, agent).await? {
                return Ok(true);
            }
        } else if let Ok(agent) = AgentClient::connect_pageant().await {
            return agent_auth_with(handle, user, agent).await;
        } else {
            say(events, pane, "ssh-agent not available (OpenSSH agent service or Pageant)");
        }
    }
    let _ = (pane, events);
    Ok(false)
}

async fn agent_auth_with<S>(handle: &mut Handle, user: &str, mut agent: AgentClient<S>) -> Result<bool>
where
    S: AgentStream + Send + Unpin + 'static,
{
    let identities = match agent.request_identities().await {
        Ok(ids) => ids,
        Err(_) => return Ok(false),
    };
    let rsa = rsa_hash(handle).await;
    for identity in identities {
        let AgentIdentity::PublicKey { key, .. } = identity else {
            continue;
        };
        let hash = if matches!(key.algorithm(), Algorithm::Rsa { .. }) { rsa } else { None };
        match handle.authenticate_publickey_with(user, key, hash, &mut agent).await {
            Ok(AuthResult::Success) => return Ok(true),
            Ok(AuthResult::Failure { .. }) => {}
            Err(_) => {}
        }
        if handle.is_closed() {
            bail!("connection closed during authentication");
        }
    }
    Ok(false)
}

fn default_keys() -> Vec<PathBuf> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .iter()
        .map(|name| home.join(".ssh").join(name))
        .filter(|p| p.exists())
        .collect()
}

async fn key_auth(
    handle: &mut Handle,
    user: &str,
    creds: &Creds,
    pane: PaneId,
    events: &Events,
) -> Result<bool> {
    let paths = if creds.host.key_path.trim().is_empty() {
        default_keys()
    } else {
        vec![expand_tilde(creds.host.key_path.trim())]
    };
    if paths.is_empty() {
        say(events, pane, "No private key configured and no default key found in ~/.ssh");
    }
    for path in paths {
        let mut passphrase = creds.passphrase.clone();
        let mut tries = 0;
        let key = loop {
            match load_secret_key(&path, passphrase.as_ref().map(|p| p.as_str())) {
                Ok(key) => break Some(key),
                Err(e) => {
                    let encrypted = matches!(e, russh::keys::Error::KeyIsEncrypted);
                    if !(encrypted || passphrase.is_some()) || tries >= 3 {
                        say(events, pane, format!("Cannot use key {}: {e}", path.display()));
                        break None;
                    }
                    tries += 1;
                    let answer = ask(
                        events,
                        pane,
                        PromptKind::Secret,
                        "Key passphrase",
                        format!("Enter passphrase for key '{}'", path.display()),
                    )
                    .await;
                    match answer {
                        Some(p) => passphrase = Some(Zeroizing::new(p)),
                        None => break None,
                    }
                }
            }
        };
        let Some(key) = key else { continue };
        let hash = if matches!(key.algorithm(), Algorithm::Rsa { .. }) {
            rsa_hash(handle).await
        } else {
            None
        };
        let result = handle
            .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
            .await?;
        if result.success() {
            return Ok(true);
        }
        say(events, pane, format!("Server refused key {}", path.display()));
    }
    Ok(false)
}

async fn password_auth(
    handle: &mut Handle,
    user: &str,
    creds: &Creds,
    pane: PaneId,
    events: &Events,
) -> Result<bool> {
    let mut stored = creds.password.clone();
    for _ in 0..3 {
        let password = match stored.take() {
            Some(p) => p,
            None => {
                let prompt = format!("{user}@{}'s password", creds.host.host);
                match ask(events, pane, PromptKind::Secret, "Password", prompt).await {
                    Some(p) => Zeroizing::new(p),
                    None => return Ok(false),
                }
            }
        };
        match handle.authenticate_password(user, password.as_str()).await? {
            AuthResult::Success => return Ok(true),
            AuthResult::Failure { remaining_methods, .. } => {
                if !remaining_methods.contains(&MethodKind::Password) {
                    if remaining_methods.contains(&MethodKind::KeyboardInteractive) {
                        return keyboard_interactive(handle, user, Some(password), pane, events).await;
                    }
                    return Ok(false);
                }
                say(events, pane, "Permission denied, please try again.");
            }
        }
    }
    Ok(false)
}

async fn keyboard_interactive(
    handle: &mut Handle,
    user: &str,
    mut password: Option<Zeroizing<String>>,
    pane: PaneId,
    events: &Events,
) -> Result<bool> {
    let mut response = handle.authenticate_keyboard_interactive_start(user, None::<String>).await?;
    loop {
        match response {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest { name, instructions, prompts } => {
                let mut answers = Vec::new();
                for prompt in prompts {
                    let wants_password =
                        !prompt.echo && prompt.prompt.to_lowercase().contains("password");
                    if wants_password && password.is_some() {
                        answers.push(password.take().map(|p| p.to_string()).unwrap_or_default());
                        continue;
                    }
                    let title = if name.is_empty() { "Authentication".to_string() } else { name.clone() };
                    let message = if instructions.is_empty() {
                        prompt.prompt.clone()
                    } else {
                        format!("{instructions}\n{}", prompt.prompt)
                    };
                    let kind = if prompt.echo { PromptKind::Text } else { PromptKind::Secret };
                    match ask(events, pane, kind, title, message).await {
                        Some(a) => answers.push(a),
                        None => return Ok(false),
                    }
                }
                response = handle.authenticate_keyboard_interactive_respond(answers).await?;
            }
        }
    }
}

pub enum NativeCmd {
    Data(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    Close,
}

pub struct NativeHandle {
    tx: UnboundedSender<NativeCmd>,
}

impl NativeHandle {
    pub fn send(&self, cmd: NativeCmd) {
        let _ = self.tx.send(cmd);
    }
}

impl Drop for NativeHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(NativeCmd::Close);
    }
}

/// Spawn the connection + shell task for a pane.
pub fn spawn_shell(
    rt: &tokio::runtime::Handle,
    creds: Creds,
    pane: PaneId,
    rows: u16,
    cols: u16,
    events: Events,
) -> NativeHandle {
    let (tx, rx) = unbounded_channel();
    rt.spawn(async move {
        let result = run_shell(&creds, pane, rows, cols, &events, rx).await;
        let _ = events.send(AppEvent::Closed(pane, result.err().map(|e| format!("{e:#}"))));
    });
    NativeHandle { tx }
}

async fn run_shell(
    creds: &Creds,
    pane: PaneId,
    mut rows: u16,
    mut cols: u16,
    events: &Events,
    mut rx: UnboundedReceiver<NativeCmd>,
) -> Result<()> {
    // Allow the user to close the pane while we are still connecting.
    let handle = tokio::select! {
        h = connect(creds, pane, events) => h?,
        _ = wait_close(&mut rx, &mut rows, &mut cols) => return Ok(()),
    };

    let mut channel = handle.channel_open_session().await?;
    channel
        .request_pty(false, "xterm-256color", cols as u32, rows as u32, 0, 0, &[])
        .await?;
    channel.request_shell(false).await?;
    let _ = events.send(AppEvent::Connected(pane));

    loop {
        tokio::select! {
            cmd = rx.recv() => match cmd {
                Some(NativeCmd::Data(data)) => channel.data_bytes(data).await?,
                Some(NativeCmd::Resize { cols, rows }) => {
                    channel.window_change(cols as u32, rows as u32, 0, 0).await?
                }
                Some(NativeCmd::Close) | None => break,
            },
            msg = channel.wait() => match msg {
                Some(ChannelMsg::Data { data }) => {
                    let _ = events.send(AppEvent::Output(pane, data.to_vec()));
                }
                Some(ChannelMsg::ExtendedData { data, .. }) => {
                    let _ = events.send(AppEvent::Output(pane, data.to_vec()));
                }
                Some(ChannelMsg::Close) | None => break,
                _ => {}
            },
        }
    }
    let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
    Ok(())
}

/// Resolves when the UI asks to close; meanwhile tracks resize requests so
/// the PTY is opened with the latest size.
async fn wait_close(rx: &mut UnboundedReceiver<NativeCmd>, rows: &mut u16, cols: &mut u16) {
    loop {
        match rx.recv().await {
            Some(NativeCmd::Resize { cols: c, rows: r }) => {
                *cols = c;
                *rows = r;
            }
            Some(NativeCmd::Data(_)) => {}
            Some(NativeCmd::Close) | None => return,
        }
    }
}
