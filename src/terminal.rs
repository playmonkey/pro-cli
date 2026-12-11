//! A single terminal tab: owns a PTY, a child shell and a `vt100` screen.
//!
//! All PTY I/O happens on two short-lived helper threads so the UI thread can
//! never block on a slow or hostile child process. The UI only ever talks to
//! the PTY through bounded channels.

use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;

use eframe::egui::{
    self, text::LayoutJob, text::TextFormat, text::TextWrapping, Color32, CornerRadius,
    EventFilter, FontId, Rect, Sense, Stroke, Vec2,
};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use vt100::{Callbacks, Parser, Screen};

use crate::themes::{self, Theme};

const INITIAL_ROWS: u16 = 24;
const INITIAL_COLS: u16 = 80;
const SCROLLBACK: usize = 5_000;

/// The shells the user is allowed to launch. This is a fixed allow-list; the
/// saved session file cannot introduce a new program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellKind {
    Cmd,
    PowerShell,
    Pwsh,
}

impl ShellKind {
    pub const ALL: [ShellKind; 3] = [ShellKind::Cmd, ShellKind::PowerShell, ShellKind::Pwsh];

    pub fn label(self) -> &'static str {
        match self {
            ShellKind::Cmd => "Command Prompt",
            ShellKind::PowerShell => "PowerShell",
            ShellKind::Pwsh => "PowerShell 7+",
        }
    }

    /// Stable identifier stored in the session file.
    pub fn id(self) -> &'static str {
        match self {
            ShellKind::Cmd => "cmd",
            ShellKind::PowerShell => "powershell",
            ShellKind::Pwsh => "pwsh",
        }
    }

    /// Map a stored identifier back through the allow-list.
    pub fn from_id(id: &str) -> Option<ShellKind> {
        match id {
            "cmd" => Some(ShellKind::Cmd),
            "powershell" => Some(ShellKind::PowerShell),
            "pwsh" => Some(ShellKind::Pwsh),
            _ => None,
        }
    }

    /// Resolve to an absolute, existing executable when possible so that a
    /// stray `PATH` entry cannot shadow the system shell.
    fn program(self) -> PathBuf {
        #[cfg(windows)]
        {
            let system_root = std::env::var_os("SystemRoot")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
            let candidate = match self {
                ShellKind::Cmd => system_root.join("System32").join("cmd.exe"),
                ShellKind::PowerShell => system_root
                    .join("System32")
                    .join("WindowsPowerShell")
                    .join("v1.0")
                    .join("powershell.exe"),
                ShellKind::Pwsh => PathBuf::from("pwsh.exe"),
            };
            if candidate.is_absolute() && candidate.is_file() {
                return candidate;
            }
            match self {
                ShellKind::Cmd => PathBuf::from("cmd.exe"),
                ShellKind::PowerShell => PathBuf::from("powershell.exe"),
                ShellKind::Pwsh => PathBuf::from("pwsh.exe"),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = self;
            std::env::var_os("SHELL")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute() && p.is_file())
                .unwrap_or_else(|| PathBuf::from("/bin/sh"))
        }
    }

    pub fn launch_command(self) -> LaunchCommand {
        #[cfg(windows)]
        {
            match self {
                ShellKind::Cmd => LaunchCommand {
                    program: self.program(),
                    args: Vec::new(),
                    label: self.label().to_string(),
                },
                ShellKind::PowerShell | ShellKind::Pwsh => LaunchCommand {
                    program: self.program(),
                    args: vec![
                        "-NoLogo".to_string(),
                        "-NoExit".to_string(),
                        "-Command".to_string(),
                        "$esc=[char]27; try { if ($PSStyle -and $PSStyle.FileInfo) { $PSStyle.FileInfo.Directory = \"$esc[1;34m\"; $PSStyle.FileInfo.Executable = \"$esc[1;32m\"; $PSStyle.FileInfo.SymbolicLink = \"$esc[1;36m\"; $PSStyle.FileInfo.Extension.Clear(); foreach($e in '.txt','.md','.log','.json','.xml','.yml','.yaml','.toml','.ini','.cfg','.csv'){ $PSStyle.FileInfo.Extension[$e] = \"$esc[0;37m\" }; foreach($e in '.exe','.bat','.cmd','.ps1','.sh','.com'){ $PSStyle.FileInfo.Extension[$e] = \"$esc[1;32m\" }; foreach($e in '.zip','.7z','.rar','.tar','.gz'){ $PSStyle.FileInfo.Extension[$e] = \"$esc[1;31m\" } } } catch {}; function global:prompt { $p=$executionContext.SessionState.Path.CurrentLocation.Path; $bel=[char]7; [Console]::Write($esc+']9;9;'+$p+$bel); \"PS $p> \" }".to_string(),
                    ],
                    label: self.label().to_string(),
                },
            }
        }
        #[cfg(not(windows))]
        {
            LaunchCommand {
                program: self.program(),
                args: Vec::new(),
                label: self.label().to_string(),
            }
        }
    }
}

/// Replies that the terminal emulator must send back to the child (for
/// example the cursor-position report that ConPTY waits for on startup).
#[derive(Default)]
struct TerminalCallbacks {
    replies: Vec<Vec<u8>>,
    osc_cwd: Arc<Mutex<Option<PathBuf>>>,
}

impl Callbacks for TerminalCallbacks {
    fn unhandled_osc(&mut self, _screen: &mut Screen, params: &[&[u8]]) {
        // OSC 9;9;C:\path (ConPTY/Windows shell cwd reports)
        if params.len() >= 2 && params[0] == b"9" && params[1] == b"9" {
            let raw = if params.len() >= 3 {
                // Join remaining params in case path contained ';'
                let mut joined: Vec<u8> = Vec::new();
                for (i, p) in params.iter().skip(2).enumerate() {
                    if i > 0 { joined.push(b';'); }
                    joined.extend_from_slice(p);
                }
                String::from_utf8_lossy(&joined).into_owned()
            } else {
                String::new()
            };
            let path = raw.trim().trim_matches('"').to_string();
            if !path.is_empty() {
                if let Ok(mut slot) = self.osc_cwd.lock() {
                    *slot = Some(PathBuf::from(path));
                }
            }
        }
        // Some terminals/shells may package as a single first param like "9;9;C:\path"
        if params.len() == 1 {
            if let Ok(s) = std::str::from_utf8(params[0]) {
                if let Some(rest) = s.strip_prefix("9;9;") {
                    let path = rest.trim().trim_matches('"');
                    if !path.is_empty() {
                        if let Ok(mut slot) = self.osc_cwd.lock() {
                            *slot = Some(PathBuf::from(path));
                        }
                    }
                }
            }
        }
        // OSC 7;file://host/path
        if params.len() >= 2 && params[0] == b"7" {
            let mut joined: Vec<u8> = Vec::new();
            for (i, p) in params.iter().skip(1).enumerate() {
                if i > 0 { joined.push(b';'); }
                joined.extend_from_slice(p);
            }
            if let Ok(uri) = std::str::from_utf8(&joined) {
                if let Some(path) = parse_file_uri_path(uri.trim()) {
                    if let Ok(mut slot) = self.osc_cwd.lock() {
                        *slot = Some(path);
                    }
                }
            }
        }
    }
    fn unhandled_csi(
        &mut self,
        screen: &mut Screen,
        _i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        match c {
            // Device Status Report.
            'n' => {
                let kind = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
                match kind {
                    5 => self.replies.push(b"\x1b[0n".to_vec()),
                    6 => {
                        let (row, col) = screen.cursor_position();
                        self.replies
                            .push(format!("\x1b[{};{}R", row + 1, col + 1).into_bytes());
                    }
                    _ => {}
                }
            }
            // Primary Device Attributes: VT100 with advanced video option.
            'c' => self.replies.push(b"\x1b[?1;2c".to_vec()),
            _ => {}
        }
    }
}

#[derive(Clone, Debug)]
pub struct LaunchCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub label: String,
}

/// A live terminal session.
pub struct Terminal {
    pub title: String,
    pub session_id: usize,
    pub theme: usize,
    pub cwd: PathBuf,
    pub shell: ShellKind,
    pub ssh: Option<crate::session::SshProfile>,
    pub history: Vec<String>,
    pub history_pos: Option<usize>,
    pub history_draft: String,
    pub input_buffer: String,
    parser: Parser<TerminalCallbacks>,
    master: Box<dyn MasterPty + Send>,
    input_tx: Sender<Vec<u8>>,
    output_rx: Receiver<Vec<u8>>,
    child: Box<dyn Child + Send + Sync>,
    rows: u16,
    cols: u16,
    exited: bool,
    reader_done: bool,
    scroll: usize,
    osc_cwd: Arc<Mutex<Option<PathBuf>>>,
    cwd_changed: bool,
    history_changed: bool,
    sel_start: Option<(u16, u16)>,
    sel_end: Option<(u16, u16)>,
    selecting: bool,
}

impl Terminal {
    pub fn new(
        title: String,
        theme: usize,
        cwd: PathBuf,
        shell: ShellKind,
    ) -> anyhow::Result<Terminal> {
        let command = shell.launch_command();
        Self::new_with_command(title, 0, theme, cwd, shell, command)
    }

    pub fn new_with_session(
        title: String,
        session_id: usize,
        theme: usize,
        cwd: PathBuf,
        shell: ShellKind,
    ) -> anyhow::Result<Terminal> {
        let command = shell.launch_command();
        Self::new_with_command(title, session_id, theme, cwd, shell, command)
    }

    pub fn new_with_command(
        title: String,
        session_id: usize,
        theme: usize,
        cwd: PathBuf,
        shell: ShellKind,
        launch: LaunchCommand,
    ) -> anyhow::Result<Terminal> {
        Self::new_with_command_sized(title, session_id, theme, cwd, shell, launch, INITIAL_ROWS, INITIAL_COLS)
    }

    pub fn new_with_command_sized(
        title: String,
        session_id: usize,
        theme: usize,
        cwd: PathBuf,
        shell: ShellKind,
        launch: LaunchCommand,
        rows: u16,
        cols: u16,
    ) -> anyhow::Result<Terminal> {
        let pty_system = native_pty_system();
        let rows = rows.max(1);
        let cols = cols.max(1);
        let pair = pty_system.openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;

        let portable_pty::PtyPair { slave, master } = pair;

        let mut command = CommandBuilder::new(&launch.program);
        for arg in &launch.args {
            command.arg(arg);
        }
        command.cwd(&cwd);
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        #[cfg(windows)]
        {
            // Make cmd.exe emit OSC 9;9 (cwd) and show a colored current directory.
            if shell == ShellKind::Cmd {
                command.env("PROMPT", "$E]9;9;$P$E\\$E[1;34m$P$E[0m$G$S");
            }
        }

        let child = slave.spawn_command(command)?;
        // The slave handle is no longer needed once the child has spawned.
        drop(slave);

        let reader = master.try_clone_reader()?;
        let writer = master.take_writer()?;

        let (output_tx, output_rx) = mpsc::channel::<Vec<u8>>();
        let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>();

        thread::Builder::new()
            .name("multitabconsole-reader".into())
            .spawn(move || reader_loop(reader, output_tx))?;
        thread::Builder::new()
            .name("multitabconsole-writer".into())
            .spawn(move || writer_loop(writer, input_rx))?;

        let osc_cwd = Arc::new(Mutex::new(None));
        let parser = Parser::new_with_callbacks(
            NonZeroU16::new(rows).unwrap_or(NonZeroU16::MIN),
            NonZeroU16::new(cols).unwrap_or(NonZeroU16::MIN),
            SCROLLBACK,
            TerminalCallbacks {
                replies: Vec::new(),
                osc_cwd: osc_cwd.clone(),
            },
        );

        Ok(Terminal {
            title,
            session_id,
            theme,
            cwd,
            shell,
            ssh: None,
            history: Vec::new(),
            history_pos: None,
            history_draft: String::new(),
            input_buffer: String::new(),
            parser,
            master,
            input_tx,
            output_rx,
            child,
            rows,
            cols,
            exited: false,
            reader_done: false,
            scroll: 0,
            osc_cwd,
            cwd_changed: false,
            history_changed: false,
            sel_start: None,
            sel_end: None,
            selecting: false,
        })
    }

    /// Drain any pending child output. Returns `true` if the screen changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;

        if !self.reader_done {
            loop {
                match self.output_rx.try_recv() {
                    Ok(bytes) => {
                        self.parser.process(&bytes);
                        changed = true;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        self.reader_done = true;
                        break;
                    }
                }
            }
        }
        self.flush_replies();

        if let Ok(mut slot) = self.osc_cwd.lock() {
            if let Some(path) = slot.take() {
                if path.is_absolute() && path.is_dir() && path != self.cwd {
                    self.cwd = path;
                    self.cwd_changed = true;
                }
            }
        }

        if !self.exited {
            if let Ok(Some(_status)) = self.child.try_wait() {
                self.exited = true;
                changed = true;
            }
        }

        changed
    }

    pub fn is_exited(&self) -> bool {
        self.exited
    }

    pub fn take_cwd_changed(&mut self) -> bool {
        let changed = self.cwd_changed;
        self.cwd_changed = false;
        changed
    }

    pub fn take_history_changed(&mut self) -> bool {
        let changed = self.history_changed;
        self.history_changed = false;
        changed
    }

    pub fn size(&self) -> (u16, u16) {
        (self.rows, self.cols)
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        let rows = rows.max(1);
        let cols = cols.max(1);
        if rows == self.rows && cols == self.cols {
            return;
        }
        self.rows = rows;
        self.cols = cols;

        let _ = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
        if let (Some(r), Some(c)) = (NonZeroU16::new(rows), NonZeroU16::new(cols)) {
            self.parser.set_size(r, c);
        }
    }

    /// Send any replies that the emulator owes the child for escape-sequence
    /// queries (cursor position report, device attributes, ...).
    fn flush_replies(&mut self) {
        let replies = std::mem::take(&mut self.parser.callbacks_mut().replies);
        for reply in replies {
            if self.input_tx.send(reply).is_err() {
                break;
            }
        }
    }

    fn write_input(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.scroll != 0 {
            self.scroll = 0;
            self.parser.screen_mut().set_scrollback(0);
        }
        let _ = self.input_tx.send(bytes.to_vec());
    }

    fn record_input_bytes(&mut self, bytes: &[u8]) {
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            match b {
                b'\r' | b'\n' => {
                    let cmd = self.input_buffer.trim().to_string();
                    if !cmd.is_empty() {
                        self.update_cwd_from_command(&cmd);
                        if self.history.last().map(|s| s.as_str()) != Some(cmd.as_str()) {
                            self.history.push(cmd);
                            self.history_changed = true;
                        }
                        if self.history.len() > crate::session::MAX_HISTORY {
                            let start = self.history.len() - crate::session::MAX_HISTORY;
                            self.history.drain(0..start);
                            self.history_changed = true;
                        }
                    }
                    self.input_buffer.clear();
                    self.history_pos = None;
                    self.history_draft.clear();
                    i += 1;
                }
                0x08 | 0x7f => {
                    self.input_buffer.pop();
                    i += 1;
                }
                0x15 => {
                    // Ctrl+U - clear line
                    self.input_buffer.clear();
                    i += 1;
                }
                0x03 => {
                    // Ctrl+C cancels current line edit
                    self.input_buffer.clear();
                    self.history_pos = None;
                    self.history_draft.clear();
                    i += 1;
                }
                0x1b => {
                    // Skip escape sequences (arrows, function keys, etc.) so they don't pollute the input buffer.
                    self.history_pos = None;
                    self.history_draft.clear();
                    i += 1;
                    if i < bytes.len() {
                        match bytes[i] {
                            b'[' => {
                                i += 1;
                                while i < bytes.len() && !(0x40..=0x7E).contains(&bytes[i]) {
                                    i += 1;
                                }
                                if i < bytes.len() { i += 1; }
                            }
                            b'O' => {
                                i += 1;
                                if i < bytes.len() { i += 1; }
                            }
                            _ => {}
                        }
                    }
                }
                0x20..=0x7e => {
                    self.input_buffer.push(b as char);
                    if self.input_buffer.len() > 4096 {
                        let excess = self.input_buffer.len() - 4096;
                        self.input_buffer.drain(0..excess);
                    }
                    i += 1;
                }
                _ => {
                    i += 1;
                }
            }
        }
    }

    fn update_cwd_from_command(&mut self, cmd: &str) {
        // Best-effort local cwd tracking so session restore works even when the
        // shell doesn't emit OSC cwd reports.
        let trimmed = cmd.trim();
        if trimmed.is_empty() {
            return;
        }
        // Ignore pipelines/chaining where intent is ambiguous.
        if trimmed.contains("&&") || trimmed.contains("||") || trimmed.contains('|') {
            return;
        }
        let lower = trimmed.to_ascii_lowercase();
        // Handle common cmd forms: cd.. cd\ cd"..." 
        let path_arg = if lower == "cd" || lower == "chdir" || lower == "sl" || lower == "set-location" {
            None
        } else if lower.starts_with("cd ") || lower.starts_with("cd\t") {
            Some(trimmed[2..].trim().to_string())
        } else if lower.starts_with("cd..") || lower.starts_with("cd\\") || lower.starts_with("cd/") || lower.starts_with("cd\"") {
            Some(trimmed[2..].trim().to_string())
        } else if lower.starts_with("chdir ") || lower.starts_with("chdir\t") {
            Some(trimmed[5..].trim().to_string())
        } else if lower.starts_with("set-location ") || lower.starts_with("set-location\t") {
            Some(trimmed["set-location".len()..].trim().to_string())
        } else if lower.starts_with("sl ") || lower.starts_with("sl\t") {
            Some(trimmed[2..].trim().to_string())
        } else {
            None
        };

        let Some(raw) = path_arg else {
            // `cd` alone in cmd prints cwd; in pwsh goes home. Don't guess.
            return;
        };
        let raw = raw.trim();
        if raw.is_empty() || raw == "-" {
            return;
        }
        // cmd: `cd /d C:\path`
        let mut raw = raw.to_string();
        let lower_raw = raw.to_ascii_lowercase();
        if lower_raw.starts_with("/d ") || lower_raw.starts_with("/d\t") {
            raw = raw[2..].trim().to_string();
        }
        // PowerShell: -Path / -LiteralPath
        let lower_raw2 = raw.to_ascii_lowercase();
        if lower_raw2.starts_with("-path ") || lower_raw2.starts_with("-path\t") {
            raw = raw[5..].trim().to_string();
        } else if lower_raw2.starts_with("-literalpath ") || lower_raw2.starts_with("-literalpath\t") {
            raw = raw["-literalpath".len()..].trim().to_string();
        }
        let raw = raw.trim_matches('"').trim_matches('\'').trim().to_string();
        if raw.is_empty() {
            return;
        }
        // Expand simple env/home cases.
        let expanded = if raw == "~" {
            crate::session::home_dir().to_string_lossy().into_owned()
        } else if raw.starts_with("~/") || raw.starts_with("~\\") {
            let home = crate::session::home_dir();
            home.join(&raw[2..]).to_string_lossy().into_owned()
        } else if raw.starts_with("%") && raw.ends_with("%") && raw.len() > 2 {
            let name = &raw[1..raw.len()-1];
            std::env::var(name).unwrap_or(raw.clone())
        } else {
            raw.clone()
        };

        let mut candidate = PathBuf::from(&expanded);
        if !candidate.is_absolute() {
            #[cfg(windows)]
            {
                let is_rooted = expanded.starts_with('\\') || expanded.starts_with('/');
                if is_rooted {
                    // \path -> keep current drive prefix
                    let drive: String = self
                        .cwd
                        .components()
                        .next()
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                        .unwrap_or_default();
                    candidate = PathBuf::from(format!("{drive}{}", expanded.replace('/', "\\")));
                } else {
                    candidate = self.cwd.join(&candidate);
                }
            }
            #[cfg(not(windows))]
            {
                candidate = self.cwd.join(&candidate);
            }
        }
        // Normalize .. and . best-effort
        if let Ok(canon) = candidate.canonicalize() {
            candidate = canon;
        }
        if candidate.is_dir() {
            #[cfg(windows)]
            let candidate = {
                // canonicalize may add \\?\ prefix; strip for display/persistence.
                let s = candidate.to_string_lossy().to_string();
                if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
                    PathBuf::from(format!(r"\\{}", stripped))
                } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
                    PathBuf::from(stripped.to_string())
                } else {
                    candidate
                }
            };
            if candidate != self.cwd {
                self.cwd = candidate;
                self.cwd_changed = true;
            }
        }
    }

    fn history_navigate(&mut self, dir: i32) -> Option<String> {
        if self.history.is_empty() {
            return None;
        }
        let len = self.history.len() as i32;
        let pos = match self.history_pos {
            Some(p) => p as i32 + dir,
            None => {
                if dir < 0 { len - 1 } else { return None; }
            }
        };
        if pos < 0 {
            return None;
        }
        if pos >= len {
            self.history_pos = None;
            let draft = std::mem::take(&mut self.history_draft);
            self.input_buffer = draft.clone();
            return Some(draft);
        }
        if self.history_pos.is_none() {
            self.history_draft = self.input_buffer.clone();
        }
        self.history_pos = Some(pos as usize);
        let cmd = self.history[pos as usize].clone();
        self.input_buffer = cmd.clone();
        Some(cmd)
    }

    fn scroll_by(&mut self, lines: i32) {
        if lines == 0 {
            return;
        }
        let max = self.parser.screen().scrollback_len() as i64;
        let next = (self.scroll as i64 + i64::from(lines)).clamp(0, max) as usize;
        if next != self.scroll {
            self.scroll = next;
            self.parser.screen_mut().set_scrollback(next);
        }
    }

    fn has_selection(&self) -> bool {
        match (self.sel_start, self.sel_end) {
            (Some(a), Some(b)) => a != b,
            _ => false,
        }
    }

    fn clear_selection(&mut self) {
        self.sel_start = None;
        self.sel_end = None;
        self.selecting = false;
    }

    fn selection_text(&self, rows: u16, cols: u16) -> Option<String> {
        let a = self.sel_start?;
        let b = self.sel_end?;
        if a == b { return None; }
        let text = selected_text(self.parser.screen(), rows, cols, a, b);
        if text.is_empty() { None } else { Some(text) }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // Terminate the child so closing a tab cannot leave a shell running.
        let _ = self.child.kill();
    }
}

fn reader_loop(mut reader: Box<dyn Read + Send>, tx: Sender<Vec<u8>>) {
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn writer_loop(mut writer: Box<dyn Write + Send>, rx: Receiver<Vec<u8>>) {
    for chunk in rx {
        if writer.write_all(&chunk).is_err() {
            break;
        }
        let _ = writer.flush();
    }
}

/// Render one terminal tab and forward keyboard input to it.
pub fn show(ui: &mut egui::Ui, term: &mut Terminal, font_size: f32, auto_focus: bool, id: egui::Id) {
    let palette = themes::THEMES[themes::clamp_index(term.theme)];

    let full_rect = ui.available_rect_before_wrap();
    let response = ui.interact(full_rect, id, Sense::click_and_drag());

    let has_other_focus = ui.ctx().memory(|mem| mem.focused().is_some() && !mem.has_focus(id));
    let wants_focus = auto_focus
        || response.clicked()
        || response.drag_started()
        || response.is_pointer_button_down_on()
        || !has_other_focus;
    if wants_focus {
        ui.ctx().memory_mut(|mem| mem.request_focus(id));
    }
    // Use the widget's keyboard focus from egui's memory rather than
    // `Response::has_focus`, which additionally requires the OS window to be
    // focused. Relying on that flag can leave the terminal silently unable to
    // accept input if the initial window-focus event was missed.
    let focused =
        ui.ctx().memory(|mem| mem.has_focus(id)) || response.has_focus() || wants_focus;
    if focused {
        ui.ctx().memory_mut(|mem| {
            mem.set_focus_lock_filter(
                id,
                EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            );
        });
    }

    let font = FontId::monospace(font_size);
    let painter = ui.painter().with_clip_rect(full_rect);
    painter.rect_filled(full_rect, CornerRadius::ZERO, palette.bg);

    // Measure the monospace cell using a representative glyph.
    let probe = painter.layout_no_wrap("M".to_owned(), font.clone(), palette.fg);
    let cell_w = probe.size().x.max(1.0);
    let cell_h = probe.size().y.max(1.0);

    let pad = 6.0;
    let usable_w = (full_rect.width() - pad * 2.0).max(cell_w);
    let usable_h = (full_rect.height() - pad * 2.0).max(cell_h);
    let cols = (usable_w / cell_w).floor().clamp(1.0, 1000.0) as u16;
    let rows = (usable_h / cell_h).floor().clamp(1.0, 1000.0) as u16;
    term.resize(rows, cols);

    if focused && !term.is_exited() {
        let in_alt = term.parser.screen().alternate_screen();
        let app_cursor = term.parser.screen().application_cursor();

        let (bytes, history_dir) = ui.input(|input| {
            let mut hist: Option<i32> = None;
            for event in &input.events {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = event
                {
                    if let Some(dir) = history_nav_dir(*modifiers, *key, in_alt) {
                        hist = Some(dir);
                        break;
                    }
                }
            }

            if let Some(_dir) = hist {
                let filtered_events: Vec<egui::Event> = input
                    .events
                    .iter()
                    .filter(|e| {
                        !matches!(
                            e,
                            egui::Event::Key {
                                key: egui::Key::ArrowUp | egui::Key::ArrowDown,
                                pressed: true,
                                ..
                            }
                        )
                    })
                    .cloned()
                    .collect();
                (event_bytes(&filtered_events, input.modifiers, app_cursor), hist)
            } else {
                (event_bytes(&input.events, input.modifiers, app_cursor), None)
            }
        });

        if let Some(dir) = history_dir {
            let current = term.input_buffer.clone();
            let repl = term.history_navigate(dir).unwrap_or_else(|| term.input_buffer.clone());
            let out = replace_line_bytes(&current, &repl);
            if !out.is_empty() {
                term.write_input(&out);
            }
        } else if !bytes.is_empty() {
            if !in_alt {
                term.record_input_bytes(&bytes);
            } else {
                term.input_buffer.clear();
                term.history_pos = None;
                term.history_draft.clear();
            }
            term.write_input(&bytes);
        }
    }

    if response.hovered() {
        let scroll = ui.input(|input| input.smooth_scroll_delta.y);
        if scroll.abs() > 0.5 {
            let lines = (scroll / cell_h).trunc() as i32;
            term.scroll_by(lines);
        }
    }

    let origin = full_rect.min + Vec2::splat(pad);

    // Mouse selection (left drag). Right-click opens context menu.
    if response.drag_started_by(egui::PointerButton::Primary) {
        if let Some(pos) = response.interact_pointer_pos() {
            if let Some(cell) = screen_cell_pos(origin, cell_w, cell_h, pos, rows, cols) {
                term.sel_start = Some(cell);
                term.sel_end = Some(cell);
                term.selecting = true;
            }
        }
    }
    if term.selecting && response.dragged_by(egui::PointerButton::Primary) {
        if let Some(pos) = ui.ctx().pointer_interact_pos().or(response.interact_pointer_pos()) {
            if let Some(cell) = screen_cell_pos(origin, cell_w, cell_h, pos, rows, cols) {
                term.sel_end = Some(cell);
            }
        }
    }
    if response.drag_stopped_by(egui::PointerButton::Primary) {
        term.selecting = false;
    }
    if response.clicked() && !term.selecting {
        term.clear_selection();
    }

    let mut do_copy = false;
    let mut do_paste = false;
    let mut do_select_all = false;
    response.context_menu(|ui| {
        let has_sel = term.has_selection();
        if ui.add_enabled(has_sel, egui::Button::new("Copy")).clicked() {
            do_copy = true;
            ui.close();
        }
        if ui.button("Paste").clicked() {
            do_paste = true;
            ui.close();
        }
        if ui.button("Select all").clicked() {
            do_select_all = true;
            ui.close();
        }
        if ui.add_enabled(has_sel, egui::Button::new("Clear selection")).clicked() {
            term.clear_selection();
            ui.close();
        }
    });

    if do_select_all {
        term.sel_start = Some((0, 0));
        term.sel_end = Some((rows.saturating_sub(1), cols.saturating_sub(1)));
        term.selecting = false;
    }
    if do_copy {
        if let Some(text) = term.selection_text(rows, cols) {
            ui.ctx().copy_text(text);
        }
    }
    if do_paste {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste);
    }

    // Keyboard copy: Ctrl+Shift+C, or Ctrl+C when there is a selection.
    if focused {
        let (copy_now, clear_now) = ui.input(|input| {
            let mut copy_now = false;
            let mut clear_now = false;
            for ev in &input.events {
                if let egui::Event::Key { key, pressed: true, modifiers, .. } = ev {
                    let ctrl = modifiers.ctrl || modifiers.command;
                    if ctrl && modifiers.shift && *key == egui::Key::C {
                        copy_now = true;
                    } else if *key == egui::Key::Escape {
                        clear_now = true;
                    } else if ctrl && !modifiers.shift && *key == egui::Key::C {
                        // handled later based on selection
                    }
                }
            }
            (copy_now, clear_now)
        });
        if clear_now { term.clear_selection(); }
        if copy_now {
            if let Some(text) = term.selection_text(rows, cols) {
                ui.ctx().copy_text(text);
            }
        }
        // Ctrl+C copies if selection exists, otherwise falls through to shell interrupt.
        let copy_on_ctrl_c = ui.input(|input| {
            input.events.iter().any(|ev| matches!(ev, egui::Event::Key { key: egui::Key::C, pressed: true, modifiers, .. } if (modifiers.ctrl || modifiers.command) && !modifiers.shift))
        });
        if copy_on_ctrl_c && term.has_selection() {
            if let Some(text) = term.selection_text(rows, cols) {
                ui.ctx().copy_text(text);
                // consume the Ctrl+C so it doesn't also interrupt
                ui.input_mut(|input| {
                    input.events.retain(|ev| !matches!(ev, egui::Event::Key { key: egui::Key::C, pressed: true, modifiers, .. } if (modifiers.ctrl || modifiers.command) && !modifiers.shift));
                });
            }
        }
    }


    let screen = term.parser.screen();
    let sel = if term.has_selection() { Some((term.sel_start.unwrap(), term.sel_end.unwrap())) } else { None };
    let overrides = listing_color_overrides(screen, rows, cols, &palette);

    // Selection highlight pass.
    if let Some(_) = sel {
        let sel_bg = Color32::from_rgba_unmultiplied(
            palette.cursor.r(), palette.cursor.g(), palette.cursor.b(), 70
        );
        for row in 0..rows {
            if let Some((c0, c1)) = selection_for_row(sel, row, cols) {
                let min = origin + Vec2::new(c0 as f32 * cell_w, row as f32 * cell_h);
                let size = Vec2::new((c1 as f32 - c0 as f32 + 1.0) * cell_w, cell_h);
                painter.rect_filled(Rect::from_min_size(min, size), CornerRadius::ZERO, sel_bg);
            }
        }
    }

    let mut runs: Vec<Run> = Vec::with_capacity(24);
    for row in 0..rows {
        runs.clear();
        for col in 0..cols {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }

            let mut text = cell.contents().to_string();
            if text.is_empty() {
                text.push(' ');
            }

            let mut fg = resolve_color(cell.fgcolor(), &palette, true);
            let mut bg = resolve_color(cell.bgcolor(), &palette, false);
            if cell.inverse() {
                std::mem::swap(&mut fg, &mut bg);
            } else if cell.fgcolor() == vt100::Color::Default {
                let idx = (row as usize) * (cols as usize) + (col as usize);
                if let Some(ov) = overrides.get(idx).copied().flatten() {
                    fg = ov;
                }
            }
            if cell.bold() && cell.fgcolor() != vt100::Color::Default {
                fg = brighten(fg);
            }

            let italic = cell.italic();
            let underline = cell.underline();

            if let Some(last) = runs.last_mut() {
                if last.fg == fg
                    && last.bg == bg
                    && last.italic == italic
                    && last.underline == underline
                {
                    last.text.push_str(&text);
                    continue;
                }
            }
            runs.push(Run {
                text,
                fg,
                bg,
                italic,
                underline,
            });
        }

        if runs.is_empty() {
            continue;
        }

        let mut job = LayoutJob {
            break_on_newline: false,
            wrap: TextWrapping {
                max_width: f32::INFINITY,
                ..Default::default()
            },
            ..Default::default()
        };
        for run in &runs {
            let background = if run.bg == palette.bg {
                Color32::TRANSPARENT
            } else {
                run.bg
            };
            let underline = if run.underline {
                Stroke::new(1.0, run.fg)
            } else {
                Stroke::NONE
            };
            let format = TextFormat {
                font_id: font.clone(),
                color: run.fg,
                background,
                italics: run.italic,
                underline,
                line_height: Some(cell_h),
                ..Default::default()
            };
            job.append(&run.text, 0.0, format);
        }

        let galley = painter.layout_job(job);
        let pos = origin + Vec2::new(0.0, row as f32 * cell_h);
        painter.galley(pos, galley, palette.fg);
    }

    // Cursor, only when looking at the live screen.
    if term.scroll == 0 && !screen.hide_cursor() {
        let (crow, ccol) = screen.cursor_position();
        if crow < rows && ccol < cols {
            let min = origin + Vec2::new(ccol as f32 * cell_w, crow as f32 * cell_h);
            let rect = Rect::from_min_size(min, Vec2::new(cell_w, cell_h));
            let alpha = if focused { 170 } else { 90 };
            let color = Color32::from_rgba_unmultiplied(
                palette.cursor.r(),
                palette.cursor.g(),
                palette.cursor.b(),
                alpha,
            );
            painter.rect_filled(rect, CornerRadius::ZERO, color);
        }
    }

    if !focused {
        painter.rect_stroke(
            full_rect.shrink(1.0),
            CornerRadius::ZERO,
            Stroke::new(1.0, palette.ansi[8].gamma_multiply(0.6)),
            egui::StrokeKind::Inside,
        );
    }
}

struct Run {
    text: String,
    fg: Color32,
    bg: Color32,
    italic: bool,
    underline: bool,
}

fn resolve_color(color: vt100::Color, palette: &Theme, is_fg: bool) -> Color32 {
    match color {
        vt100::Color::Default => {
            if is_fg {
                palette.fg
            } else {
                palette.bg
            }
        }
        vt100::Color::Idx(idx) => palette.ansi256(idx),
        vt100::Color::Rgb(r, g, b) => Color32::from_rgb(r, g, b),
    }
}

fn brighten(color: Color32) -> Color32 {
    Color32::from_rgb(
        color.r().saturating_add(40),
        color.g().saturating_add(40),
        color.b().saturating_add(40),
    )
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let lerp = |x: u8, y: u8| -> u8 { (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8 };
    Color32::from_rgb(lerp(a.r(), b.r()), lerp(a.g(), b.g()), lerp(a.b(), b.b()))
}

fn is_light(bg: Color32) -> bool {
    let l = 0.299 * f32::from(bg.r()) + 0.587 * f32::from(bg.g()) + 0.114 * f32::from(bg.b());
    l > 140.0
}

fn themed_file_color(palette: &Theme, kind: FileKind) -> Color32 {
    let light = is_light(palette.bg);
    match kind {
        FileKind::Dir => {
            let base = palette.ansi[12];
            if light { mix(base, Color32::from_rgb(0, 35, 160), 0.55) } else { mix(base, Color32::WHITE, 0.25) }
        }
        FileKind::Exe => {
            let base = palette.ansi[10];
            if light { mix(base, Color32::from_rgb(0, 100, 0), 0.55) } else { mix(base, Color32::WHITE, 0.20) }
        }
        FileKind::Script => {
            let base = palette.ansi[11];
            if light { mix(base, Color32::from_rgb(120, 70, 0), 0.55) } else { mix(base, Color32::WHITE, 0.10) }
        }
        FileKind::Text => {
            let base = palette.ansi[14];
            if light { mix(base, Color32::from_rgb(0, 70, 90), 0.45) } else { mix(base, palette.fg, 0.35) }
        }
        FileKind::Archive => {
            let base = palette.ansi[9];
            if light { mix(base, Color32::from_rgb(140, 0, 0), 0.40) } else { mix(base, Color32::WHITE, 0.10) }
        }
        FileKind::Media => {
            let base = palette.ansi[13];
            if light { mix(base, Color32::from_rgb(100, 0, 100), 0.40) } else { mix(base, Color32::WHITE, 0.10) }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Dir,
    Exe,
    Script,
    Text,
    Archive,
    Media,
}

fn classify_name(name: &str, is_dir_hint: bool) -> Option<FileKind> {
    let n = name.trim_matches('"').trim().trim_end_matches(['/', '\\']);
    if n.is_empty() { return None; }
    if n == "." || n == ".." {
        return if is_dir_hint { Some(FileKind::Dir) } else { None };
    }
    if is_dir_hint { return Some(FileKind::Dir); }
    let lower = n.to_ascii_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, e)| e);
    match ext {
        Some("exe" | "com" | "msi") => Some(FileKind::Exe),
        Some("bat" | "cmd" | "ps1" | "psm1" | "psd1" | "sh" | "bash" | "zsh" | "py" | "rb" | "pl") => Some(FileKind::Script),
        Some("txt" | "md" | "log" | "json" | "xml" | "yml" | "yaml" | "toml" | "ini" | "cfg" | "conf" | "csv" | "tsv" | "rst" | "rtf" | "doc" | "docx" | "pdf") => Some(FileKind::Text),
        Some("rs" | "js" | "ts" | "tsx" | "jsx" | "c" | "cc" | "cpp" | "h" | "hpp" | "go" | "java" | "cs" | "html" | "css" | "scss" | "sql") => Some(FileKind::Text),
        Some("zip" | "7z" | "rar" | "tar" | "gz" | "bz2" | "xz" | "tgz" | "jar" | "cab") => Some(FileKind::Archive),
        Some("png" | "jpg" | "jpeg" | "gif" | "bmp" | "svg" | "webp" | "ico" | "mp3" | "wav" | "flac" | "mp4" | "mkv" | "mov" | "avi") => Some(FileKind::Media),
        _ => None,
    }
}

fn is_mode_token(tok: &str) -> bool {
    let t = tok.trim();
    if t.len() < 5 { return false; }
    let mut chars = t.chars();
    let Some(first) = chars.next() else { return false; };
    if !matches!(first, 'd' | '-' | 'l' | 'a' | 'r' | 'h' | 's') { return false; }
    t.chars().all(|c| matches!(c, 'd' | '-' | 'l' | 'r' | 'w' | 'x' | 'a' | 's' | 'h' | 't' | '.'))
}

fn apply_color_to_name(out: &mut [Option<Color32>], line: &str, col_map: &[usize], row: u16, cols: u16, name: &str, color: Color32) {
    if name.is_empty() { return; }
    let Some(name_pos) = line.rfind(name) else { return; };
    let name_char_len = name.chars().count();
    for (char_idx, _ch) in line.chars().enumerate() {
        if char_idx >= name_pos && char_idx < name_pos + name_char_len && char_idx < col_map.len() {
            let c = col_map[char_idx];
            let idx = (row as usize) * (cols as usize) + c;
            if idx < out.len() { out[idx] = Some(color); }
        }
    }
}

fn parse_cmd_dir_name(line: &str) -> Option<(String, bool)> {
    let trimmed = line.trim_end();
    if trimmed.len() < 20 { return None; }
    let t = trimmed.trim_start();
    let first = t.chars().next()?;
    if !first.is_ascii_digit() { return None; }
    let has_time = t.contains(" AM ") || t.contains(" PM ") || t.contains(':');
    let has_date_sep = t.chars().nth(2) == Some('/') || t.chars().nth(4) == Some('-') || t.chars().nth(2) == Some('-');
    if !(has_time && has_date_sep) { return None; }
    if let Some(idx) = line.find("<DIR>") {
        let name = line[idx + 5..].trim().to_string();
        if name.is_empty() { return None; }
        return Some((name, true));
    }
    if let Some(pos) = line.rfind("  ") {
        let name = line[pos..].trim().to_string();
        if name.is_empty() { return None; }
        if name.chars().all(|c| c.is_ascii_digit() || c == ',' || c == '.') { return None; }
        return Some((name, false));
    }
    None
}

fn parse_ps_or_ls_name(line: &str) -> Option<(String, bool)> {
    let trimmed = line.trim_end();
    let t = trimmed.trim_start();
    if t.is_empty() { return None; }
    let first = t.split_whitespace().next().unwrap_or("");
    if !is_mode_token(first) { return None; }
    let name = if let Some(pos) = line.rfind("  ") {
        line[pos..].trim().to_string()
    } else {
        t.split_whitespace().last().unwrap_or("").to_string()
    };
    if name.is_empty() || name.eq_ignore_ascii_case("name") || name.eq_ignore_ascii_case("length") { return None; }
    let is_dir = first.starts_with('d');
    Some((name, is_dir))
}

fn listing_color_overrides(screen: &Screen, rows: u16, cols: u16, palette: &Theme) -> Vec<Option<Color32>> {
    let mut out = vec![None; (rows as usize) * (cols as usize)];
    for row in 0..rows {
        let mut line = String::new();
        let mut col_map: Vec<usize> = Vec::new();
        for col in 0..cols {
            if let Some(cell) = screen.cell(row, col) {
                if cell.is_wide_continuation() { continue; }
                let t = cell.contents();
                let ch = if t.is_empty() { ' ' } else { t.chars().next().unwrap_or(' ') };
                line.push(ch);
                col_map.push(col as usize);
            } else {
                line.push(' ');
                col_map.push(col as usize);
            }
        }
        let trimmed = line.trim_end();
        if trimmed.trim().is_empty() { continue; }
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("mode") && lower.contains("lastwritetime") && lower.contains("name") { continue; }
        if lower.trim_start().starts_with("directory of ") { continue; }
        if lower.trim_start().starts_with("volume in drive") || lower.trim_start().starts_with("volume serial number") { continue; }
        if lower.trim().ends_with("bytes free") { continue; }
        if lower.contains("file(s)") && lower.contains("bytes") { continue; }
        if lower.contains("dir(s)") && lower.contains("bytes") { continue; }

        if let Some((name, is_dir)) = parse_cmd_dir_name(&line) {
            let kind = if is_dir { FileKind::Dir } else { classify_name(&name, false).unwrap_or(FileKind::Text) };
            apply_color_to_name(&mut out, &line, &col_map, row, cols, &name, themed_file_color(palette, kind));
            continue;
        }

        if let Some((name, is_dir)) = parse_ps_or_ls_name(&line) {
            let kind = if is_dir { FileKind::Dir } else { classify_name(&name, false).unwrap_or(FileKind::Text) };
            apply_color_to_name(&mut out, &line, &col_map, row, cols, &name, themed_file_color(palette, kind));
            continue;
        }
    }
    out
}

fn append_text(out: &mut Vec<u8>, text: &str) {
    // Translate line endings into the carriage returns a terminal expects.
    let normalised = text.replace("\r\n", "\r").replace('\n', "\r");
    out.extend_from_slice(normalised.as_bytes());
}

fn parse_file_uri_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path = if let Some(idx) = rest.find(":/") {
        // file://host/C:/path or file:///C:/path-like
        &rest[idx + 1..]
    } else if rest.starts_with('/') {
        rest
    } else {
        return None;
    };
    let decoded = percent_decode_path(path);
    #[cfg(windows)]
    {
        let p = decoded.trim_start_matches('/');
        return Some(PathBuf::from(p.replace('/', "\\")));
    }
    #[cfg(not(windows))]
    {
        Some(PathBuf::from(decoded))
    }
}

fn percent_decode_path(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h1 = bytes[i + 1] as char;
            let h2 = bytes[i + 2] as char;
            if let (Some(a), Some(b)) = (h1.to_digit(16), h2.to_digit(16)) {
                out.push(((a << 4) | b) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn replace_line_bytes(current: &str, text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(current.chars().count() * 3 + text.len() + 8);
    // Erase current input from the shell line (backspace, space, backspace).
    // This avoids control chars that some shells echo literally.
    for _ in current.chars() {
        out.extend_from_slice(b"\x08 \x08");
    }
    out.extend_from_slice(text.as_bytes());
    out
}

fn strip_arrow_sequences(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 2 < bytes.len() && bytes[i + 1] == b'[' {
            let c = bytes[i + 2];
            if matches!(c, b'A' | b'B' | b'C' | b'D') {
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn screen_cell_pos(origin: egui::Pos2, cell_w: f32, cell_h: f32, pos: egui::Pos2, rows: u16, cols: u16) -> Option<(u16, u16)> {
    let x = ((pos.x - origin.x) / cell_w).floor() as i32;
    let y = ((pos.y - origin.y) / cell_h).floor() as i32;
    if x < 0 || y < 0 { return None; }
    let (x, y) = (x as u16, y as u16);
    if x >= cols || y >= rows { return None; }
    Some((y, x))
}

fn selected_text(screen: &Screen, rows: u16, cols: u16, start: (u16,u16), end: (u16,u16)) -> String {
    let (mut sr, mut sc) = start;
    let (mut er, mut ec) = end;
    if (er < sr) || (er == sr && ec < sc) { std::mem::swap(&mut sr, &mut er); std::mem::swap(&mut sc, &mut ec); }
    let mut out = String::new();
    for row in sr..=er.min(rows.saturating_sub(1)) {
        let c0 = if row == sr { sc } else { 0 };
        let c1 = if row == er { ec.min(cols.saturating_sub(1)) } else { cols.saturating_sub(1) };
        let mut line = String::new();
        let mut col = c0;
        while col <= c1 && col < cols {
            if let Some(cell) = screen.cell(row, col) {
                if !cell.is_wide_continuation() {
                    let t = cell.contents();
                    if t.is_empty() { line.push(' '); } else { line.push_str(t); }
                }
                col += if cell.is_wide() { 2 } else { 1 };
            } else {
                line.push(' ');
                col += 1;
            }
        }
        let trimmed = line.trim_end_matches(' ').to_string();
        out.push_str(&trimmed);
        if row != er { out.push('\n'); }
    }
    out
}

fn selection_for_row(sel: Option<((u16,u16),(u16,u16))>, row: u16, cols: u16) -> Option<(u16,u16)> {
    let ((mut sr, mut sc),(mut er, mut ec)) = sel?;
    if (er < sr) || (er == sr && ec < sc) { std::mem::swap(&mut sr, &mut er); std::mem::swap(&mut sc, &mut ec); }
    if row < sr || row > er { return None; }
    let c0 = if row == sr { sc } else { 0 };
    let c1 = if row == er { ec.min(cols.saturating_sub(1)) } else { cols.saturating_sub(1) };
    if c1 < c0 { None } else { Some((c0,c1)) }
}

/// Translate keyboard/paste events for one frame into bytes for the shell.
fn event_bytes(events: &[egui::Event], modifiers: egui::Modifiers, app_cursor: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut saw_special_key = false;
    for event in events {
        if let egui::Event::Key {
            key,
            pressed: true,
            modifiers: km,
            ..
        } = event
        {
            if !km.ctrl && !km.alt && key_sequence(*key, app_cursor).is_some() {
                saw_special_key = true;
                break;
            }
        }
    }

    for event in events {
        match event {
            egui::Event::Text(text) => {
                if !modifiers.ctrl || modifiers.alt {
                    // Filter control chars that are delivered as Key events too,
                    // to avoid double-sending (Tab/Enter/Backspace/Escape).
                    let filtered: String = text
                        .chars()
                        .filter(|c| !matches!(c, '\t' | '\n' | '\r' | '\x08' | '\x7f' | '\x1b'))
                        .collect();
                    if !filtered.is_empty() {
                        append_text(&mut bytes, &filtered);
                    } else if !saw_special_key && !text.is_empty() {
                        // Fallback: keep control text when no matching key event was seen.
                        append_text(&mut bytes, text);
                    }
                }
            }
            egui::Event::Paste(text) => append_text(&mut bytes, text),
            egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => {
                if modifiers.ctrl && !modifiers.alt {
                    // Ctrl+V is reserved for clipboard paste.
                    if *key == egui::Key::V {
                        continue;
                    }
                    if let Some(byte) = control_byte(*key) {
                        bytes.push(byte);
                    }
                } else if !modifiers.ctrl && !modifiers.alt {
                    if let Some(seq) = key_sequence(*key, app_cursor) {
                        bytes.extend_from_slice(seq);
                    }
                }
            }
            _ => {}
        }
    }
    bytes
}

fn history_nav_dir(modifiers: egui::Modifiers, key: egui::Key, in_alt: bool) -> Option<i32> {
    // Plain Up/Down must ALWAYS pass through to the PTY.
    // This preserves shell readline/editing and full-screen apps like qb.
    // Persisted session-history recall is explicit: Alt+Up / Alt+Down (normal screen only).
    if in_alt {
        return None;
    }
    if !modifiers.alt || modifiers.ctrl || modifiers.command || modifiers.shift {
        return None;
    }
    match key {
        egui::Key::ArrowUp => Some(-1),
        egui::Key::ArrowDown => Some(1),
        _ => None,
    }
}

fn control_byte(key: egui::Key) -> Option<u8> {
    use egui::Key;
    let byte = match key {
        Key::A => 0x01,
        Key::B => 0x02,
        Key::C => 0x03,
        Key::D => 0x04,
        Key::E => 0x05,
        Key::F => 0x06,
        Key::G => 0x07,
        Key::H => 0x08,
        Key::I => 0x09,
        Key::J => 0x0A,
        Key::K => 0x0B,
        Key::L => 0x0C,
        Key::M => 0x0D,
        Key::N => 0x0E,
        Key::O => 0x0F,
        Key::P => 0x10,
        Key::Q => 0x11,
        Key::R => 0x12,
        Key::S => 0x13,
        Key::T => 0x14,
        Key::U => 0x15,
        Key::W => 0x17,
        Key::X => 0x18,
        Key::Y => 0x19,
        Key::Z => 0x1A,
        Key::OpenBracket => 0x1B,
        Key::Backslash => 0x1C,
        Key::CloseBracket => 0x1D,
        Key::Space => 0x00,
        _ => return None,
    };
    Some(byte)
}

fn key_sequence(key: egui::Key, app_cursor: bool) -> Option<&'static [u8]> {
    use egui::Key;
    let seq: &'static [u8] = match key {
        Key::ArrowUp => if app_cursor { b"\x1bOA" } else { b"\x1b[A" },
        Key::ArrowDown => if app_cursor { b"\x1bOB" } else { b"\x1b[B" },
        Key::ArrowRight => if app_cursor { b"\x1bOC" } else { b"\x1b[C" },
        Key::ArrowLeft => if app_cursor { b"\x1bOD" } else { b"\x1b[D" },
        Key::Home => if app_cursor { b"\x1bOH" } else { b"\x1b[H" },
        Key::End => if app_cursor { b"\x1bOF" } else { b"\x1b[F" },
        Key::PageUp => b"\x1b[5~",
        Key::PageDown => b"\x1b[6~",
        Key::Insert => b"\x1b[2~",
        Key::Delete => b"\x1b[3~",
        Key::Enter => b"\r",
        Key::Tab => b"\t",
        Key::Backspace => b"\x7f",
        Key::Escape => b"\x1b",
        Key::F1 => b"\x1bOP",
        Key::F2 => b"\x1bOQ",
        Key::F3 => b"\x1bOR",
        Key::F4 => b"\x1bOS",
        Key::F5 => b"\x1b[15~",
        Key::F6 => b"\x1b[17~",
        Key::F7 => b"\x1b[18~",
        Key::F8 => b"\x1b[19~",
        Key::F9 => b"\x1b[20~",
        Key::F10 => b"\x1b[21~",
        Key::F11 => b"\x1b[23~",
        Key::F12 => b"\x1b[24~",
        _ => return None,
    };
    Some(seq)
}

/// Build a fresh title for a new tab.
pub fn default_title(shell: ShellKind, index: usize) -> String {
    format!("{} {}", shell.label(), index + 1)
}

pub fn ssh_program() -> PathBuf {
    #[cfg(windows)]
    {
        let system_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let candidate = system_root
            .join("System32")
            .join("OpenSSH")
            .join("ssh.exe");
        if candidate.is_file() {
            return candidate;
        }
        PathBuf::from("ssh.exe")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("ssh")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Key, Modifiers};

    fn key_event(key: Key, modifiers: Modifiers, pressed: bool) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn maps_typed_characters_and_enter() {
        let events = [
            Event::Text("ls".to_string()),
            key_event(Key::Enter, Modifiers::NONE, true),
        ];
        assert_eq!(event_bytes(&events, Modifiers::NONE, false), b"ls\r");
    }

    #[test]
    fn maps_special_keys() {
        let events = [
            key_event(Key::ArrowUp, Modifiers::NONE, true),
            key_event(Key::Backspace, Modifiers::NONE, true),
            key_event(Key::Tab, Modifiers::NONE, true),
        ];
        assert_eq!(event_bytes(&events, Modifiers::NONE, false), b"\x1b[A\x7f\t");
    }

    #[test]
    fn maps_ctrl_letters_and_skips_ctrl_v() {
        let events = [
            key_event(Key::C, Modifiers::CTRL, true),
            key_event(Key::V, Modifiers::CTRL, true),
        ];
        assert_eq!(event_bytes(&events, Modifiers::CTRL, false), b"\x03");
    }

    #[test]
    fn ignores_text_while_ctrl_is_held() {
        let events = [Event::Text("x".to_string())];
        assert!(event_bytes(&events, Modifiers::CTRL, false).is_empty());
    }

    #[test]
    fn history_nav_alt_only_plain_arrows_passthrough() {
        assert_eq!(history_nav_dir(Modifiers::ALT, Key::ArrowUp, false), Some(-1));
        assert_eq!(history_nav_dir(Modifiers::ALT, Key::ArrowDown, false), Some(1));
        assert_eq!(history_nav_dir(Modifiers::NONE, Key::ArrowUp, false), None);
        assert_eq!(history_nav_dir(Modifiers::SHIFT, Key::ArrowUp, false), None);
        assert_eq!(history_nav_dir(Modifiers::ALT, Key::ArrowUp, true), None);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "spawns a real cmd.exe; run explicitly with --ignored"]
    fn probe_cls() {
        let poll_for = |term: &mut Terminal, ms: u64| {
            let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            while std::time::Instant::now() < until {
                term.poll();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };

        for (label, shell, fill, immediate) in [
            ("cmd", ShellKind::Cmd, "for /l %i in (1,1,60) do @echo LINE%i\r", false),
            ("powershell", ShellKind::PowerShell, "1..60 | %% { \"LINE$_\" }\r", false),
            ("cmd-immediate", ShellKind::Cmd, "for /l %i in (1,1,60) do @echo LINE%i\r", true),
            ("powershell-immediate", ShellKind::PowerShell, "1..60 | %% { \"LINE$_\" }\r", true),
        ] {
            let mut term = Terminal::new(
                "test".to_string(),
                0,
                crate::session::home_dir(),
                shell,
            )
            .expect("spawn shell");

            if immediate {
                term.resize(40, 120);
            }
            poll_for(&mut term, 800);
            if !immediate {
                term.resize(40, 120);
            }
            poll_for(&mut term, 200);
            term.write_input(b"echo 0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789\r");
            poll_for(&mut term, 300);
            term.write_input(fill.as_bytes());
            poll_for(&mut term, 2500);
            let (rb, cb) = term.parser.screen().cursor_position();
            let sb = term.parser.screen().scrollback_len();
            println!("[{label}] before cls size={}x{} cursor={},{} scrollback={}", term.rows, term.cols, rb, cb, sb);
            term.write_input(b"cls\r");
            poll_for(&mut term, 1500);
            let screen = term.parser.screen();
            let (ar, ac) = screen.cursor_position();
            println!("[{label}] after cls size={}x{} cursor={},{} scrollback={}", term.rows, term.cols, ar, ac, screen.scrollback_len());
            let mut nonempty = 0;
            for row in 0..term.rows {
                let mut line = String::new();
                for col in 0..term.cols {
                    if let Some(cell) = screen.cell(row, col) {
                        let t = cell.contents();
                        if t.is_empty() { line.push(' '); } else { line.push_str(t); }
                    }
                }
                let trimmed = line.trim_end();
                if !trimmed.is_empty() {
                    nonempty += 1;
                    println!("  row {row:02}: {:?}", &trimmed.chars().take(50).collect::<String>());
                }
            }
            println!("  nonempty rows: {nonempty}");
            let _ = term.child.kill();
            let _ = term.child.wait();
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "spawns a real cmd.exe; run explicitly with --ignored"]
    fn pty_round_trip_echoes_input() {
        let mut term = Terminal::new(
            "test".to_string(),
            0,
            crate::session::home_dir(),
            ShellKind::Cmd,
        )
        .expect("spawn cmd");

        std::thread::sleep(std::time::Duration::from_millis(500));
        term.write_input(b"echo multitab_ok\r");

        let mut found = false;
        for _ in 0..100 {
            term.poll();
            if term.parser.screen().contents().contains("multitab_ok") {
                found = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let screen = term.parser.screen().contents();

        let _ = term.child.kill();
        let _ = term.child.wait();

        assert!(
            found,
            "input did not reach the shell; screen was: {screen:?}"
        );
    }
}
