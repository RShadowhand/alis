//! Alis — a terminal connection manager (think mRemoteNG in a TUI):
//! connection tree, tabs, tmux-style split panes, built-in or system SSH,
//! SFTP file transfer and an encrypted password vault.

mod app;
mod clip;
mod config;
#[cfg(test)]
mod e2e;
mod event;
mod keys;
mod launch;
mod layout;
mod mremoteng;
mod msys;
mod session;
mod sftp;
mod theme;
mod ui;
mod vault;

use anyhow::{Context, Result};
use app::App;
use base64::Engine;
use event::AppEvent;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
};
use ratatui::crossterm::execute;
use ratatui::layout::Rect;
use ratatui::{Terminal, TerminalOptions, Viewport};
use std::io::{Write, stdout};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

/// MAJOR.MINOR.BUILD: the last number counts builds (see build.rs).
pub const VERSION: &str = env!("ALIS_VERSION");
/// The day this build's number was given.
pub const BUILD_DATE: &str = env!("ALIS_BUILD_DATE");

const HELP: &str = "\
Alis - terminal connection manager

USAGE:
    alis [OPTIONS]

OPTIONS:
    -c, --config-dir <DIR>   Use DIR for config.json and vault.json
                             (also: ALIS_CONFIG_DIR)
    -o, --open <NAME>        Open a layout preset, connection or folder (all
                             of its hosts, tiled) right away
    -h, --help               Show this help
    -V, --version            Show version

Inside the app press ? (sidebar) or the prefix key followed by ? for the
list of keys. The default prefix is Ctrl+B.";

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut open: Option<String> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            "-V" | "--version" => {
                println!("alis {VERSION} ({BUILD_DATE})");
                return Ok(());
            }
            "-c" | "--config-dir" => {
                let dir = args.next().context("--config-dir needs a directory")?;
                // SAFETY: no other threads exist yet.
                unsafe { std::env::set_var("ALIS_CONFIG_DIR", dir) };
            }
            "-o" | "--open" => open = Some(args.next().context("--open needs a name")?),
            other => anyhow::bail!("unknown argument '{other}' (try --help)"),
        }
    }

    let moved = config::adopt_old_config();
    let config = config::Config::load()?;
    let vault = vault::Vault::new(config::config_dir().join("vault.json"));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("cannot start the async runtime")?;
    let (tx, rx) = channel::<AppEvent>();
    let mut app = App::new(config, vault, runtime.handle().clone(), tx.clone());
    app.startup(open.as_deref());
    if let Some(note) = moved {
        app.notify(note);
    }

    // An MSYS2 / Git Bash / Cygwin terminal is a pty, not a Windows console.
    let pty = msys::pty();

    // Make sure a panic never leaves the terminal in mouse-reporting mode.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        title::pop();
        if pty {
            leave_pty();
        } else {
            let _ = execute!(stdout(), DisableMouseCapture, DisableBracketedPaste);
            ratatui::restore();
        }
        hook(info);
    }));

    let title = title::Saved::take(pty);
    let mut terminal;
    let mut fit = None;
    if pty {
        let size = msys::size().unwrap_or((80, 24));
        terminal = enter_pty(size, app.mouse)?;
        fit = Some(Fit { size, asked: 0, answered: false, last: Instant::now() });
        msys::spawn_input(tx)?;
    } else {
        terminal = ratatui::init();
        let _ = execute!(stdout(), EnableBracketedPaste);
        if app.mouse {
            let _ = execute!(stdout(), EnableMouseCapture);
        }
        // Keyboard / mouse reader.
        std::thread::Builder::new().name("input".into()).spawn(move || {
            while let Ok(ev) = ratatui::crossterm::event::read() {
                if tx.send(AppEvent::Input(ev)).is_err() {
                    break;
                }
            }
        })?;
    }

    let result = run(&mut terminal, &mut app, &rx, fit);

    title.restore();
    if pty {
        leave_pty();
    } else {
        let _ = execute!(stdout(), DisableMouseCapture, DisableBracketedPaste);
        ratatui::restore();
    }
    drop(app); // closes sessions and kills child processes
    runtime.shutdown_background();
    result
}

/// The title of the terminal window Alis runs in.
mod title {
    use std::io::{Write, stdout};

    fn write(text: &str) {
        let mut out = stdout();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
    }

    /// Name the window (and its tab, where the terminal has tabs).
    pub fn set(title: &str) {
        write(&format!("\x1b]0;{title}\x07"));
    }

    /// Have the terminal put back the title it kept (see `Saved::take`).
    pub fn pop() {
        write("\x1b[23;0t");
    }

    /// What the window was called before Alis named it.
    pub struct Saved(Option<Vec<u16>>);

    impl Saved {
        /// Remember the title. Terminals are asked to keep it themselves
        /// (xterm's title stack; those without one ignore the request); a
        /// Windows console can simply be asked for it.
        pub fn take(pty: bool) -> Saved {
            write("\x1b[22;0t");
            Saved(if pty { None } else { console::get() })
        }

        pub fn restore(self) {
            pop();
            if let Some(title) = self.0 {
                console::set(&title);
            }
        }
    }

    #[cfg(windows)]
    mod console {
        unsafe extern "system" {
            fn GetConsoleTitleW(title: *mut u16, size: u32) -> u32;
            fn SetConsoleTitleW(title: *const u16) -> i32;
        }

        pub fn get() -> Option<Vec<u16>> {
            let mut title = vec![0u16; 1024];
            // SAFETY: the buffer is as long as the size says.
            let len = unsafe { GetConsoleTitleW(title.as_mut_ptr(), title.len() as u32) } as usize;
            (len > 0 && len < title.len()).then(|| {
                title.truncate(len);
                title.push(0);
                title
            })
        }

        pub fn set(title: &[u16]) {
            // SAFETY: `get` ends the title with a NUL.
            unsafe { SetConsoleTitleW(title.as_ptr()) };
        }
    }

    #[cfg(not(windows))]
    mod console {
        pub fn get() -> Option<Vec<u16>> {
            None
        }

        pub fn set(_title: &[u16]) {}
    }
}

/// Set up a Cygwin pty the way `ratatui::init` sets up a console: raw mode,
/// alternate screen, bracketed paste, mouse reports. The size is ours to
/// keep track of (see `Fit`), hence the fixed viewport.
fn enter_pty(size: (u16, u16), mouse: bool) -> Result<ratatui::DefaultTerminal> {
    if std::env::var_os("TERM").is_none() {
        // SAFETY: no other threads read the environment at this point.
        unsafe { std::env::set_var("TERM", "xterm-256color") };
    }
    msys::raw_mode()?;
    let mut out = stdout();
    let _ = write!(out, "{}{}", msys::ENTER, if mouse { msys::MOUSE_ON } else { "" });
    let _ = out.flush();
    let area = Rect::new(0, 0, size.0, size.1);
    let options = TerminalOptions { viewport: Viewport::Fixed(area) };
    Terminal::with_options(CrosstermBackend::new(stdout()), options).context("cannot set up the terminal")
}

fn leave_pty() {
    let mut out = stdout();
    let _ = write!(out, "{}{}", msys::MOUSE_OFF, msys::LEAVE);
    let _ = out.flush();
    msys::restore_mode();
}

/// Keeping up with the window size on a Cygwin pty, where no resize events
/// arrive: the terminal is asked once a second (`CSI 18 t`); one that never
/// answers is checked through `stty` instead.
struct Fit {
    size: (u16, u16),
    asked: u32,
    answered: bool,
    last: Instant,
}

impl Fit {
    fn poll(&mut self, terminal: &mut ratatui::DefaultTerminal) {
        if self.last.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.last = Instant::now();
        if self.answered || self.asked < 3 {
            self.asked += 1;
            let mut out = stdout();
            let _ = write!(out, "{}", msys::ASK_SIZE);
            let _ = out.flush();
        } else if self.asked % 3 == 0 {
            // (Starting a program each time: every third second will do.)
            self.asked += 1;
            if let Some(size) = msys::size() {
                self.set(terminal, size);
            }
        } else {
            self.asked += 1;
        }
    }

    fn set(&mut self, terminal: &mut ratatui::DefaultTerminal, size: (u16, u16)) {
        if size != self.size && size.0 > 0 && size.1 > 0 {
            self.size = size;
            let _ = terminal.resize(Rect::new(0, 0, size.0, size.1));
        }
    }
}

fn run(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    rx: &Receiver<AppEvent>,
    mut fit: Option<Fit>,
) -> Result<()> {
    let pty = fit.is_some();
    let mut title = String::new();
    // Size reports come in with the input; they are for the terminal.
    let handle = |app: &mut App, terminal: &mut ratatui::DefaultTerminal, fit: &mut Option<Fit>, ev: AppEvent| {
        if let (Some(fit), AppEvent::Input(Event::Resize(cols, rows))) = (fit.as_mut(), &ev) {
            fit.answered = true;
            fit.set(terminal, (*cols, *rows));
        }
        app.handle(ev);
    };
    loop {
        if let Some(fit) = &mut fit {
            fit.poll(terminal);
        }
        terminal.draw(|frame| ui::draw(frame, app))?;

        // The window says which tab is in front, and of how many.
        let wanted = app.window_title();
        if wanted != title {
            title::set(&wanted);
            title = wanted;
        }
        if let Some(text) = app.clipboard.take() {
            // OSC 52: ask the hosting terminal to put the text on the clipboard.
            let encoded = base64::engine::general_purpose::STANDARD.encode(text);
            let mut out = stdout();
            let _ = write!(out, "\x1b]52;c;{encoded}\x07");
            let _ = out.flush();
        }
        if std::mem::take(&mut app.mouse_dirty) {
            if pty {
                let mut out = stdout();
                let _ = write!(out, "{}", if app.mouse { msys::MOUSE_ON } else { msys::MOUSE_OFF });
                let _ = out.flush();
            } else {
                let _ = if app.mouse {
                    execute!(stdout(), EnableMouseCapture)
                } else {
                    execute!(stdout(), DisableMouseCapture)
                };
            }
        }
        if app.should_quit {
            return Ok(());
        }

        // Block for the next event, then drain whatever else is queued so a
        // burst of output costs one redraw instead of hundreds.
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(ev) => handle(app, terminal, &mut fit, ev),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        let deadline = Instant::now() + Duration::from_millis(12);
        let mut handled = 0;
        while let Ok(ev) = rx.try_recv() {
            handle(app, terminal, &mut fit, ev);
            handled += 1;
            if handled >= 4000 || Instant::now() >= deadline {
                break;
            }
        }
    }
}
