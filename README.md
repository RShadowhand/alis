# Alis

A terminal connection manager in the spirit of mRemoteNG, written in Rust.
One binary, runs on Linux, macOS and Windows.

```
 Alis  1:web1 (2)      2:sftp web1   +                         vault: open │ mouse: on │ clip: built-in
┌ Connections ────────┐┌ web1 ───────────────────────┐┌ web1 ──────────────────────┐
│▾ production         ││deploy@web1:~$ tail -f app.log││deploy@web1:~$ htop         │
│  ● web1  deploy@web1││…                             ││…                           │
│  ○ db1   root@db1   ││                              ││                            │
│▸ lab                │└──────────────────────────────┘└────────────────────────────┘
└─────────────────────┘
```

## Features

- **Connection tree** with (nested) folders, search (`/`), reordering, right-click menus,
  a quick view of the selected connection, and a sidebar that collapses to a thin strip
  when you want the room for terminals (see [Connection list](#connection-list)).
- **External programs**: start WinSCP, a browser, `ping` or anything else for the
  selected connection, in a pane or in its own window
  (see [External programs](#external-programs)).
- **Search in a pane** (`prefix F3`): finds text on screen and in the scrollback
  (see [Search in a pane](#search-in-a-pane)).
- **Colour themes**: eight built in, and an editor for making your own
  (see [Colour themes](#colour-themes)).
- **Import / export**: share connections with other Alis users as one file, optionally
  including the stored passwords (encrypted with a file password you choose). Also
  imports `~/.ssh/config` and **mRemoteNG**'s connection file, passwords included
  (see [Coming from mRemoteNG](#coming-from-mremoteng)).
- **Two SSH backends, per connection**
  - *built-in*: pure-Rust client (russh) — no `ssh` needed on the machine. Verifies host
    keys against `~/.ssh/known_hosts` (asks on first contact, refuses changed keys),
    supports password, key file (with passphrase), ssh-agent / Pageant, keyboard-interactive.
  - *system*: runs the platform's `ssh` binary in a PTY, so everything in your
    `ssh_config` (ProxyJump, ControlMaster, certificates, …) keeps working.
- **Tabs and tmux-style panes**: split right / down, resize, zoom, move focus.
  Splitting a pane opens another session to the same host.
- **Grids and layout presets**: `g` on a folder opens all its hosts tiled in one tab
  (`g` on a connection: a 2x2 grid of it). `prefix W` saves any tab's layout as a preset
  that sits in the sidebar; opening it rebuilds the panes and connects all of them.
  A preset can also be opened at startup (`--open NAME` or the settings).
- **Synchronized input** (`prefix S`): type once, into every terminal pane of the tab.
- **Pass-through mode** (`F12`) for tmux / screen *inside* a pane: every key, the prefix
  included, goes to the pane until you press `F12` again.
- **Mouse mode**: click to focus panes, tabs and connections; double-click to connect;
  drag borders to resize; drag in a pane to select + copy; right-click to paste;
  wheel for scrollback.
  Applications that use the mouse themselves (vim, htop, mc) receive the events.
  Toggle with `prefix m` when you want the terminal's native selection back.
- **Clipboard switch** (`prefix y`): built-in (Alis writes the system clipboard) or
  terminal only (Alis selects, your terminal does the copying — see
  [Clipboard](#clipboard)).
- **File transfer**
  - two-panel SFTP browser (local | remote) with recursive upload / download,
    progress, cancel, mkdir, rename, delete; sort by name / size / date, filter
    (substring or `*.log` style), hide dotfiles; go to a directory by typing its path;
    opened from a shell pane it starts in the directory that shell is in;
  - `scp` through the system binary for hosts only reachable via your `ssh_config`.
- **Password vault**: passwords and key passphrases are stored encrypted
  (Argon2id key derivation, XChaCha20-Poly1305) and are filled in automatically when
  connecting — both for the built-in client and for the system `ssh` binary's password
  prompt. Protect it with a master password, or choose none and never be asked
  (see [Vault](#vault)).
- Local shell panes, 256-colour / true-colour terminal emulation, scrollback.
- Runs in the Windows console / Windows Terminal and equally inside **MSYS2, Git Bash
  and Cygwin** terminals (mintty), where it uses that environment's shell and tools
  (see [MSYS2, Git Bash, Cygwin](#msys2-git-bash-cygwin)).

## Build

```
cargo build --release
```

The binary is `target/release/alis` (`alis.exe` on Windows). No C libraries,
OpenSSL or NASM required.

```
cargo test
```

runs the unit tests plus end-to-end tests that drive the app headlessly against an
in-process SSH + SFTP server (and against the installed `ssh` binary, if there is one).

### Version numbers

`alis --version` (and the title of the help screen) shows `MAJOR.MINOR.BUILD` and
the day that build number was given, e.g. `alis 0.1.42 (2026-12-07)`.

- `BUILD` is counted by `build.rs` and kept in `build-number.txt`. It goes up by one
  whenever a build finds the sources (`src/`, `Cargo.toml`, `Cargo.lock`, `build.rs`)
  different from the ones the last number was given to.
- Building the same sources again — debug, release, the tests, or Linux and Windows
  out of the same directory — reports the same number, so a version always names one
  state of the code.
- `MAJOR.MINOR` come from `version` in `Cargo.toml`; change them there by hand. The
  third number in `Cargo.toml` is not used.

Commit `build-number.txt` together with the code.

## Keys

The prefix key is **Ctrl+B** by default (changeable in settings, `prefix ,`).
Press it, release, then:

| Key | Action |
| --- | --- |
| `\|` `%` `v` | split right |
| `-` `"` `s` | split down |
| arrows / `h j k l` | move focus between panes (left edge → sidebar) |
| Ctrl+arrows | resize pane |
| `z` | zoom / unzoom pane |
| `x` / `X` | close pane / close tab |
| `c` | new tab with a local shell |
| `n` `p` `1`–`9` | next / previous / numbered tab |
| `f` | SFTP browser for the pane's host, in the shell's current directory |
| `g` | scp transfer through the system binary |
| `e` | external programs, for the pane's host |
| `r` | reconnect a closed pane (an external program: run it again) |
| `PgUp` / `[` | scroll back (also Shift+PgUp/PgDn and the wheel) |
| `F3` / `/` | search the pane's text, scrollback included |
| `S` | synchronized input on / off for this tab |
| `W` | save this tab's layout as a preset |
| `t` / Tab | switch between sidebar and panes |
| `b` | collapse / expand the sidebar |
| `m` | mouse mode on / off |
| `y` | clipboard: built-in / terminal only |
| `,` | settings |
| `T` | colour themes: choose one, or make your own in the editor |
| `L` / `K` | lock the vault / set, change or remove the master password |
| `?` | help |
| `q` | quit |
| prefix again | send the prefix key to the pane |

Without the prefix: **F12** toggles pass-through for the focused pane (the key is
configurable in the settings; `prefix P` also turns it on).

Sidebar: `Enter` connect in a new tab (or open a preset) · `v` / `s` connect in a split ·
`g` grid · `f` SFTP · `t` scp · `l` local shell · `a` add · `n` new folder ·
`e` edit / move to another folder · `d` delete · `J` / `K` reorder ·
`/` or `Ctrl+F` search · `o` open with an external program · `p` show the stored
password · `D` addresses in the list on / off · `I` quick view on / off ·
`←` / `→` fold · `<` / `>` fold / unfold all · `i` import · `x` export ·
`b` collapse · `?` help · `q` quit. Right-click opens a menu with the same actions.

SFTP browser: `Tab` switch side · `Enter` open directory / copy file · `c` or `F5`
copy to the other side · `g` go to a directory (type the path; `~` and relative paths
work; clicking the path in a panel's title does the same) ·
`s` sort by name / size / date · `S` reverse · `/` filter ·
`.` dotfiles · `m` mkdir · `r` rename · `d` delete · `R` refresh · `Backspace` parent
directory · `Esc` cancel a running transfer / clear the filter. Column headers are
clickable; right-click opens a menu.

### tmux inside Alis

Alis's prefix is tmux's default prefix. Three ways to reach a tmux running in a pane:

- press **F12**: the pane's title turns to `[PASS-THROUGH]` and every key, Ctrl+B
  included, goes straight to it; F12 again returns to normal;
- press the prefix twice to send a single Ctrl+B;
- or give Alis another prefix in the settings (`prefix ,`), e.g. `ctrl-a`.

### SFTP in the shell's directory

`prefix f` in a shell pane opens the file browser in the directory that shell is in.
Alis cannot ask the remote shell where it is; it reads what the shell announces:

- the window title, when it looks like `user@host: ~/dir` or `user@host:/dir` — the
  default prompt of Debian, Ubuntu, Fedora, Arch and many others sets it;
- or, more reliably, the OSC 7 escape sequence. For bash, in the remote `~/.bashrc`:

  ```
  PROMPT_COMMAND='printf "\033]7;file://%s%s\033\\" "$HOSTNAME" "$PWD"'
  ```

  For zsh, in `~/.zshrc`:

  ```
  precmd() { printf '\033]7;file://%s%s\033\\' "$HOST" "$PWD" }
  ```

A shell that announces neither gets the home directory, as does a directory the SFTP
server cannot open (after `sudo -i` or inside a container the shell and the SFTP
session do not see the same files). From there `g` goes anywhere by typing.

## Connection list

- **Search**: `/`, `Ctrl+F` or a click on the search line at the top of the list. Type
  one or more words; all of them have to be found, in any order and any case, in a
  connection's name, address, user name or description, or in the name of a folder or
  preset. A folder that matches is shown with everything in it. `Enter` opens what is
  selected and ends the search, `Tab` keeps the result on show so the other keys
  (`f`, `e`, `o`, ...) can work on it, `Esc` clears it.
- **Names only**: `D` hides the `user@host` shown after each name (and brings it back).
- **Quick view**: the panel under the list shows the selected connection's name, host,
  port, user, how it logs in (and whether a password is stored), which client it uses
  and its description; for a folder, how many connections it holds. `I` hides it.

Both switches are remembered, and are in the right-click menu of the list as well.

## Search in a pane

`prefix F3` (or `prefix /`) opens a search bar in the bottom border of the focused
terminal pane. It searches while you type, ignoring case, through everything the pane
still has: the screen and its scrollback. All matches are marked; the pane scrolls to
the current one, starting with the newest.

`Enter`, `↑` or `F3` go to the next older match, `↓` or `Shift+F3` to the next newer
one, `PgUp` / `PgDn` scroll, `Esc` closes the bar and leaves the pane where the search
took it. The next search in that pane starts with the same text. While the bar is open
nothing you type reaches the program in the pane.

## External programs

`o` in the sidebar (or `prefix e` in a pane) lists your programs and starts the chosen
one for that connection; **Add a program ...** at the end of the list defines a new one,
`e` and `d` change and remove the selected one.

A program is a name, a command line, and where it runs:

- **a new tab** or **a split** — for terminal programs (`ping`, `mtr`, `telnet`,
  `mosh`, ...). They run in a pane like a shell does; `prefix r` runs them again.
- **its own window** — for programs with a window of their own (WinSCP, PuTTY, a
  browser, a remote-desktop client). Alis starts them and leaves them alone.

In the command line these stand for the connection's details:

| | |
| --- | --- |
| `{host}` `{port}` `{user}` | address, port, user name |
| `{target}` | `user@host` |
| `{name}` | the connection's name in Alis |
| `{key}` | its key file |
| `{password}` | its stored password |

Quote what has spaces in it. Examples:

```
ping {host}
https://{host}/
"C:\Program Files (x86)\WinSCP\WinSCP.exe" sftp://{user}:{password}@{host}:{port}/
mstsc /v:{host}
```

- A command that is just an address (`https://...`, `rdp://...`) is opened with
  whatever your system uses for it.
- On Windows a program that is installed but not on the `PATH` is found by its name
  alone when Windows knows it (the "App Paths" list that Start > Run uses): `winscp.exe
  sftp://...` works without the folder.
- In an address, user name and password are written the way addresses need them (`@`
  becomes `%40` and so on), so special characters do no harm.
- `{password}` is only filled in from a vault that is protected by a master password and
  is open — the same rule as for [seeing a stored password](#vault). Keep in mind that
  a password on a command line can be read by other programs running under your
  account for as long as the started program runs.
- A command without any of these needs no connection and starts from anywhere.

The programs are kept in `config.json` (`tools`), and are not part of an export.

## Colour themes

`prefix T` lists the themes. Moving through the list shows each one at once, on the
whole screen; `Enter` chooses it, `Esc` leaves things as they were. The settings
(`prefix ,`) have the same choice.

Built in: **default** and **light** use your terminal's own background and 16 colours
(light is for terminals with a light background); **solarized dark**, **solarized
light**, **gruvbox**, **nord**, **dracula** and **blackboard** bring their own
background and need a terminal with 24-bit colour. Those six also give the programs in
the panes their palette.

### Themes of your own

In the list, **New theme ...** opens the theme editor on a copy of the theme in use.
`n` does the same for the selected theme, `e` edits a theme of yours (a built-in one is
edited as a copy), `d` removes one of yours.

The editor lists every part of a theme with what it is for and its colour. The whole
screen is drawn in the colours being edited, and a strip in the editor shows the ones
that may not be in view. Nothing is kept until you save.

| Key | |
| --- | --- |
| `↑` `↓` `PgUp` `PgDn` `Home` `End` | select a part (or click it) |
| `Enter` | type a colour for it (a second click does the same) |
| `r` `g` `b` / `R` `G` `B` | a little more / less red, green, blue |
| `c` / `v` | copy the colour / paste it onto another part |
| `t` | the terminal's own colour |
| `d` | back to the colour of the theme this one started from |
| `a` | the panes' sixteen colours: own ones, or all the terminal's |
| `n` | the theme's name |
| `s` | save, and switch to the theme |
| `Esc` | leave (asks first when something was changed) |

A colour is typed as `#rrggbb` (the `#` may be left out; `#rgb` works too), as a number
of the 256-colour palette, as a name (`red`, `lightblue`, `gray`, ...) or as `default`
for the colour of the terminal itself.

The themes are kept in `config.json` under `themes`, each with its name, the built-in
theme it started from (`base`) and its colours; they can be copied from one
`config.json` to another, and a theme there may list only the colours that differ from
its base. The parts: `fg` `bg` (text and background), `accent` `on_accent` (focused
borders, the active tab), `bar_bg` `bar_fg` `bar_hi` (tab bar and status line),
`sel_bg` `sel_fg` (the selected row), `dim` `soft` (less important text), `key`
(shortcut keys in the hints), `notice` `ok` `error` `special` `dir`, `modal_bg`
`field_bg` (dialogs), and `ansi0` ... `ansi15` (the 16 colours of programs in the
panes).

`"colors"` in the settings replaces single colours on top of whichever theme is chosen
— for a tweak that should hold in every theme:

```json
"settings": {
  "theme": "nord",
  "colors": { "accent": "#ffaf00", "key": "lightgreen", "sel_bg": "238" }
}
```

A name or colour there that cannot be used is reported when Alis starts.

## MSYS2, Git Bash, Cygwin

Start `alis.exe` from an MSYS2, Git for Windows or Cygwin shell and it adapts to
that environment; there is nothing to switch on.

- **Their terminal.** mintty is not a Windows console: a program started in it gets a
  Cygwin pty. Alis detects that and talks to the pty directly - keyboard, mouse,
  paste, window resizing - without `winpty` and without the runtime's pseudo-console
  support (`MSYS=enable_pcon`). It needs the environment's own `stty`, which is on the
  PATH of those shells.
- **Their shell.** Local shell panes (`c`, `l`) run the shell Alis was started from
  (`$SHELL`, normally bash) as a login shell, instead of the Windows default. A shell
  set in the settings still wins.
- **Their tools.** The system backend and the scp dialog run `ssh` and `scp` from the
  PATH, and in those shells that is the environment's own OpenSSH, with its `~/.ssh`.

For copying, mintty needs `AllowSetSelection=yes` only in the terminal-only clipboard
mode (see below); the built-in mode writes the Windows clipboard itself.

## Clipboard

`prefix y` (or the settings) switches between two modes; the tab bar shows which one
is active.

- **built-in** (default): dragging in a pane copies the selection to the system
  clipboard directly (Windows, macOS, X11; inside WSL the Windows clipboard, through
  `powershell.exe`) and also sends it to the hosting terminal with the OSC 52 escape
  sequence. Right-click or middle-click pastes from the system clipboard.
- **terminal only**: Alis still does the selecting — per pane, not across the whole
  screen — but never touches the system clipboard itself. The selection is only handed
  to the terminal with OSC 52, and the terminal does the copying. Use this when the
  terminal knows the right clipboard and Alis does not: Alis running over SSH or
  in WSL, mintty, a terminal on another machine. Right-click then pastes the last text
  selected inside Alis; for the real clipboard use the terminal's own paste shortcut
  (Shift+Insert, Ctrl+Shift+V, ...).

The terminal must accept OSC 52, or nothing reaches the clipboard in this mode.
Windows Terminal, iTerm2, kitty, WezTerm and foot do. **mintty ignores it unless told
otherwise**: add the line

```
AllowSetSelection=yes
```

to its config file and open a new window. That file is `%APPDATA%\wsltty\config` for
wsltty, `~/.minttyrc` for Cygwin / MSYS2 / Git Bash. xterm needs `allowWindowOps`.

Programs inside a pane that copy with OSC 52 themselves (tmux with `set-clipboard on`,
vim / neovim with an OSC 52 clipboard provider) are passed on the same way, in both modes.

To let the terminal do the *selecting* as well, hold Shift while dragging, or turn
mouse mode off (`prefix m`); a terminal cannot do both at once.

## Vault

The first password you save creates the vault. You are asked for a master password:

- **with a master password** Alis asks for it once, when it starts (`prefix L` locks
  the vault again; `Esc` at the question carries on without the stored passwords, and
  you are asked again when one is needed). There is no recovery if it is lost.
- **leave it empty** and Alis never asks: the vault key is then kept in `vault.key`
  next to the vault. On Windows that file is protected with DPAPI (only your Windows
  account on this computer can use it); elsewhere by file permissions (`0600`). This is
  as safe as your user account — comparable to an unencrypted SSH private key.

`prefix K` switches between the two at any time.

**Seeing a stored password**: `p` on a connection in the sidebar (or *Show password*
in its right-click menu) shows the password and key passphrase stored for it, with a
button to copy it. This only works when the vault is protected by a master password
and is open: a locked vault asks for the master password first, and a vault without
one refuses — anyone at your keyboard could otherwise read every password — and offers
to set a master password instead.

## Sharing connections

`x` in the sidebar writes an export file (everything, or just the selected folder /
connection). Passwords are left out unless you choose to include them; they are then
encrypted with a *file password* that you pass on to the other person separately.
`i` imports such a file — into a new folder, never overwriting existing entries — and
stores the passwords in the importing user's own vault.

## Coming from mRemoteNG

`i` in the sidebar, Source **mRemoteNG (confCons.xml)**:

- **File**: mRemoteNG's connection file. Leave it empty and Alis looks in
  `%APPDATA%\mRemoteNG\confCons.xml` (from WSL: the same folder under `/mnt/c/Users`).
  For a portable mRemoteNG the file is next to its `.exe`; a file written with
  *File > Export to file* (format "mRemoteNG XML") works as well.
- **File password**: mRemoteNG's master password, if you set one there. Leave it empty
  otherwise.

What comes over: the folder tree and every SSH connection with name, host, port, user
name, description and stored password, with settings a connection inherits from its
folder resolved. Passwords are decrypted and put into Alis's own vault. Connections
of other protocols (RDP, VNC, ...) are counted and left out, as are folders that held
nothing else. Everything lands in a new folder `imported: mRemoteNG`; nothing existing
is overwritten.

Not carried over: PuTTY saved sessions (and with them key files), SSH tunnels,
external tools. Files encrypted with another cipher than the default AES/GCM import
without their passwords.

## Files

| | Linux | macOS | Windows |
| --- | --- | --- | --- |
| config dir | `~/.config/alis` | `~/Library/Application Support/alis` | `%APPDATA%\alis\config` |

- `config.json` — connection tree and settings (no secrets).
- `vault.json` — the encrypted password vault. It is created the first time you save
  a password. There is no recovery if the master password is lost.

- `vault.key` — only when the vault has no master password (see [Vault](#vault)).

`--config-dir DIR` or `ALIS_CONFIG_DIR` selects another location.
Settings and vault from before the rename (the program used to be called tremote) are
moved to the new folder the first time Alis starts; old export files still import.
`--open NAME` opens a layout preset, a connection, or all hosts of a folder at startup.

## Notes and limits

- Password autofill for the system backend answers the first
  `user@host's password:` / `Enter passphrase for key` prompt once; a prompt naming a
  different host (e.g. a jump host) is left for you to answer.
- The SFTP browser always uses the built-in client. For hosts that need ProxyJump or
  other `ssh_config` features, use the scp dialog (`prefix g`), which runs the system binary.
- Where the system clipboard cannot be read (Wayland without XWayland, a plain SSH
  session), right-click pastes the last text selected inside Alis, whatever the
  clipboard mode.
- On Windows the console delivers pasted text as key presses. Characters that a
  keyboard layout types with AltGr (`@`, `{`, on Turkish layouts also `i`) arrive
  flagged Ctrl+Alt; Alis recognises them from the installed layouts and types them
  normally.
- The terminal window's title names the active tab and, with more than one, which of
  how many it is (`web1 (2/5) - Alis`). The title from before is put back on exit by
  terminals that keep one (xterm's title stack: mintty, xterm, the Windows console);
  in others the shell's next prompt usually sets it again.
- An external program set to run in its own window gets no terminal: on Windows a
  console program started that way stays invisible. Run those in a tab or a split.
- Not implemented: port forwarding / X11 in the built-in client (use the system
  backend with `-L` / `-X` in "Extra ssh args"), other protocols (RDP, VNC, telnet),
  session logging.

## AI disclaimer

The code in this repository was written by an AI coding assistant. A human directed
the work — deciding what to build, how it should behave and what to change — and
reviewed the result.

AI-written code can contain mistakes that tests and review did not catch. Alis handles
SSH credentials and stores passwords, so read the code and judge it for yourself
before relying on it for anything that matters.

## Support

None is guaranteed. Alis is offered as it is: there is no promise of help, maintenance,
updates or fixes, and no promise that questions, bug reports or requests get an answer.

## License

Alis is free to use, at home and at work, under the Apache License 2.0 with the
Commons Clause added - see [LICENSE](LICENSE). That makes it source-available rather
than open source: the Apache License applies, minus the right to sell. In short:

- **You may** use it for anything; change it; pass it on, on its own or bundled with
  other things, changed or not - as long as the license and the copyright notices go
  with it and changed files say that they were changed.
- **You may not** sell it: that is, charge for a product or service whose value comes
  entirely or substantially from Alis - which includes charging for hosting it or for
  consulting and support around it.

It comes without warranty and without liability. The [LICENSE](LICENSE) file is what
counts; this summary is not. The libraries Alis is built from keep their own licenses.
