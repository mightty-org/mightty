//! Pane multiplexer. Owns every pane (a PTY plus its terminal state)
//! independently of any window and serves them over a JSON-RPC control
//! socket. The GUI is one client of it; `mightty ctl` and the MCP server are
//! others.

mod events;
mod keys;
mod rpc;
mod shell;
mod socket;
mod status;
pub mod tmux;

use std::collections::BTreeMap;
use std::env;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use mightty_json::Value;
use mightty_pty::{Foreground, Pty, WindowSize};
use mightty_term::{CommandEvent, NotificationRequest, Term, TermOptions};

pub use events::{EVENTS, Events};
pub use keys::key_bytes;
pub use rpc::{RpcError, handle};
pub use socket::{CallError, Client, listen, runtime_dir};
use status::Activity;
pub use status::{AGENTS, Attention, Reason, Status, is_agent, set_notify_after};

pub type PaneId = u64;

/// How the embedding front end reacts to pane events. Called from pane
/// reader threads, so implementations must hand work to their UI thread.
pub trait Host: Send + Sync {
    /// New output has been parsed into the pane's terminal.
    fn pane_output(&self, _id: PaneId) {}
    /// The pane's process exited.
    fn pane_exited(&self, _id: PaneId) {}
    /// The pane was closed through the API; drop any window showing it.
    fn pane_closed(&self, _id: PaneId) {}
    /// Its status or attention changed (see [`Pane::status`], [`Pane::attention`]).
    fn pane_status(&self, _id: PaneId) {}
    /// Its program asked to show or close desktop notifications (see
    /// [`Pane::take_notification_requests`]).
    fn pane_notifications(&self, _id: PaneId) {}
    /// The tmux session in control mode in pane `gateway` started,
    /// changed its windows or layouts, or ended (see [`Mux::tmux`]).
    fn tmux_changed(&self, _gateway: PaneId) {}
    /// Shows the pane, where `placement` says. Returns false if the host has no UI.
    fn show_pane(&self, _id: PaneId, _placement: Placement) -> bool {
        false
    }
    /// Where each shown pane is.
    fn locations(&self) -> Vec<(PaneId, Location)> {
        Vec::new()
    }
    /// Brings the pane to the front and gives it the keyboard. False if it isn't shown.
    fn focus_pane(&self, _id: PaneId) -> bool {
        false
    }
}

/// Where to show a new pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Placement {
    /// A window of its own.
    #[default]
    Window,
    /// A tab of the window `beside` is in.
    Tab { beside: Option<PaneId> },
    /// A split next to `beside`: to its right, or with `down` below it.
    Split { beside: Option<PaneId>, down: bool },
}

impl Placement {
    /// From its name in the API (`window`, `tab`, `right`, `down`); `beside`
    /// defaults to the pane the user is in.
    pub fn parse(name: &str, beside: Option<PaneId>) -> Option<Self> {
        Some(match name {
            "window" => Placement::Window,
            "tab" => Placement::Tab { beside },
            "right" => Placement::Split {
                beside,
                down: false,
            },
            "down" => Placement::Split { beside, down: true },
            _ => return None,
        })
    }
}

/// Where a shown pane is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Location {
    /// The window (or tab) it is in, by the window server's number.
    pub window: u64,
    /// Its tab's position in the window's tab bar, from 0.
    pub tab: usize,
    /// Keys go to it.
    pub focused: bool,
}

/// A host with no UI: the MCP server's fallback, and tests.
pub struct Headless;

impl Host for Headless {}

#[derive(Clone, Debug)]
pub struct SpawnOptions {
    /// Command line run with `$SHELL -l -c`; `None` starts an interactive login shell.
    pub command: Option<String>,
    /// Defaults to `$SHELL`.
    pub shell: Option<String>,
    /// Defaults to `$HOME`.
    pub cwd: Option<PathBuf>,
    /// Extra environment variables.
    pub env: Vec<(String, String)>,
    pub cols: u16,
    pub rows: u16,
    /// Ask the host to show the pane, at `placement`.
    pub visible: bool,
    pub placement: Placement,
}

impl Default for SpawnOptions {
    fn default() -> Self {
        Self {
            command: None,
            shell: None,
            cwd: None,
            env: Vec::new(),
            cols: 100,
            rows: 30,
            visible: false,
            placement: Placement::Window,
        }
    }
}

pub struct Pane {
    pub id: PaneId,
    pub term: Arc<Mutex<Term>>,
    /// What was launched, for listings.
    pub command: String,
    /// How it was started, to start it again (see [`Mux::respawn`]).
    options: SpawnOptions,
    /// Input for the writer thread (see [`Pane::write`]).
    input: Sender<Vec<u8>>,
    /// Bytes in `input` not yet written.
    queued: Arc<AtomicUsize>,
    /// The process's terminal; `None` for a pane of a tmux session (see
    /// `remote`).
    pty: Option<Mutex<Pty>>,
    /// The tmux pane it shows, for a pane of a tmux session.
    remote: Option<tmux::Remote>,
    /// The tmux session in control mode here, while there is one.
    tmux: Mutex<Option<Arc<tmux::Session>>>,
    /// `Some(exit code)` once the process is gone; the code is `None` if a signal killed it.
    exit: Mutex<Option<Option<i32>>>,
    visible: AtomicBool,
    /// Output generation counter, bumped after every read, for waiters.
    changed: (Mutex<u64>, Condvar),
    /// The generation at the monitor's last tick, and at the last trim of
    /// the terminal's history (see `trim_when_quiet`).
    ticked_at: AtomicU64,
    trimmed_at: AtomicU64,
    activity: Mutex<Activity>,
    /// `pane.run` is waiting for its command: whoever ran it hears when it
    /// finishes, so the user isn't told.
    pub(crate) awaited: AtomicBool,
    /// The user is looking at it: it can't need them.
    focused: AtomicBool,
    events: Arc<Events>,
    /// OSC 99 requests not yet taken by the host.
    notification_requests: Mutex<Vec<NotificationRequest>>,
}

/// A cell's size in pixels in the pane last resized, width in the high
/// half: new panes start with it, so a program that asks at once (an
/// image viewer run first thing) gets it before its window lays out.
/// Input a pane holds while its process isn't reading.
const MAX_QUEUED: usize = 16 << 20;

/// Writes `input` to the process until it closes or a write fails.
fn spawn_writer(
    mut writer: File,
    input: mpsc::Receiver<Vec<u8>>,
    queued: Arc<AtomicUsize>,
) -> io::Result<()> {
    thread::Builder::new()
        .name("pane-writer".into())
        .spawn(move || {
            for bytes in input {
                let written = writer.write_all(&bytes);
                queued.fetch_sub(bytes.len(), Ordering::Relaxed);
                if written.is_err() {
                    return;
                }
            }
        })?;
    Ok(())
}

static CELL_PIXELS: AtomicU64 = AtomicU64::new(0);

/// Sets the cell size new panes start with, until a pane is resized.
pub fn set_cell_pixels(width: u32, height: u32) {
    CELL_PIXELS.store(
        u64::from(width) << 32 | u64::from(height),
        Ordering::Relaxed,
    );
}

static LANG: OnceLock<String> = OnceLock::new();

/// Sets the `LANG` shells get when Mightty's own environment names no
/// locale, as when it's opened from the Finder or the Dock. Without one,
/// programs fall back to ASCII and show other characters as bytes.
pub fn set_default_lang(lang: String) {
    let _ = LANG.set(lang);
}

fn cell_pixels() -> (u32, u32) {
    let packed = CELL_PIXELS.load(Ordering::Relaxed);
    ((packed >> 32) as u32, packed as u32)
}

impl Pane {
    /// Sends input to the pane's process.
    /// A writer thread does the writing, so a process that stops reading
    /// holds up neither the window nor control clients; past
    /// [`MAX_QUEUED`] bytes waiting, input is refused.
    pub fn write(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if self.queued.fetch_add(bytes.len(), Ordering::Relaxed) + bytes.len() > MAX_QUEUED {
            self.queued.fetch_sub(bytes.len(), Ordering::Relaxed);
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "the pane isn't reading its input",
            ));
        }
        self.input.send(bytes.to_vec()).map_err(|_| {
            self.queued.fetch_sub(bytes.len(), Ordering::Relaxed);
            io::Error::from(io::ErrorKind::BrokenPipe)
        })
    }

    /// Resizes the terminal and tells the process (SIGWINCH). The pixel
    /// size is the grid's, without padding: programs divide it by the
    /// cells for a cell's size, to size images.
    pub fn resize(&self, cols: u16, rows: u16, pixel_width: u16, pixel_height: u16) {
        let mut term = self.term.lock().unwrap();
        let cell = (
            u32::from(pixel_width) / u32::from(cols.max(1)),
            u32::from(pixel_height) / u32::from(rows.max(1)),
        );
        let cell_changed = term.set_cell_pixels(cell.0, cell.1);
        set_cell_pixels(cell.0, cell.1);
        if (term.cols(), term.rows()) == (cols.into(), rows.into()) && !cell_changed {
            return;
        }
        if (term.cols(), term.rows()) == (cols.into(), rows.into()) {
            term.report_size();
        }
        // A tmux pane's size is tmux's to give (see `tmux::Session::resize`).
        let Some(pty) = &self.pty else {
            return;
        };
        term.resize(cols.into(), rows.into());
        let replies = term.take_responses();
        drop(term);
        let _ = pty.lock().unwrap().resize(WindowSize {
            cols,
            rows,
            pixel_width,
            pixel_height,
        });
        // The size report (mode 2048), after the pty has the new size too.
        if !replies.is_empty() {
            let _ = self.write(&replies);
        }
    }

    /// Whether the program is reading a password: a whole line, not echoed.
    pub fn hides_input(&self) -> bool {
        self.pty
            .as_ref()
            .is_some_and(|p| p.lock().unwrap().hides_input())
    }

    /// The terminal's foreground process group, to tell whether the
    /// program in front has changed.
    pub fn foreground_group(&self) -> Option<i32> {
        self.pty.as_ref()?.lock().unwrap().foreground_group()
    }

    /// The name of the program in the terminal's foreground, as it
    /// describes itself.
    pub fn foreground_name(&self) -> Option<String> {
        self.foreground().map(|f| f.name)
    }

    /// What runs in front: in its terminal, or what tmux says runs in its tmux pane.
    fn foreground(&self) -> Option<Foreground> {
        match (&self.pty, &self.remote) {
            (Some(pty), _) => pty.lock().unwrap().foreground(),
            (None, Some(remote)) => remote.foreground(),
            (None, None) => None,
        }
    }

    /// For a pane of a tmux session: the pane in control mode, and the tmux pane's number.
    pub fn tmux_pane(&self) -> Option<(PaneId, u32)> {
        let remote = self.remote.as_ref()?;
        Some((remote.gateway(), remote.id))
    }

    /// The tmux session in control mode in this pane, if there is one.
    pub fn tmux(&self) -> Option<Arc<tmux::Session>> {
        self.tmux.lock().unwrap().clone()
    }

    /// `None` while running; `Some(code)` after exit, where `code` is `None` for a signal.
    pub fn exit_status(&self) -> Option<Option<i32>> {
        *self.exit.lock().unwrap()
    }

    pub fn is_alive(&self) -> bool {
        self.exit_status().is_none()
    }

    /// Whether it's the pane being typed into.
    pub fn is_focused(&self) -> bool {
        self.focused.load(Ordering::Relaxed)
    }

    pub fn is_visible(&self) -> bool {
        self.visible.load(Ordering::Relaxed)
    }

    /// Desktop notifications its program asked to show or close, and
    /// questions about them, oldest first.
    pub fn take_notification_requests(&self) -> Vec<NotificationRequest> {
        std::mem::take(&mut *self.notification_requests.lock().unwrap())
    }

    pub fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Relaxed);
    }

    pub fn status(&self) -> Status {
        self.activity.lock().unwrap().status
    }

    /// Why it needs the user, if it does.
    pub fn attention(&self) -> Option<Attention> {
        self.activity.lock().unwrap().attention.clone()
    }

    /// Whether the user is looking at it. Looking clears its attention;
    /// returns whether that changed.
    pub fn set_focused(&self, focused: bool) -> bool {
        if !self.focused.swap(focused, Ordering::Relaxed) && focused {
            self.events
                .emit("pane.focused", || Value::object([("pane", self.id.into())]));
        }
        let changed = focused && self.activity.lock().unwrap().clear();
        if changed {
            self.status_changed();
        }
        changed
    }

    /// Asks for the user, unless they're looking at it. Returns whether it changed anything.
    pub fn request_attention(&self, reason: Reason) -> bool {
        let changed = !self.focused.load(Ordering::Relaxed)
            && self.activity.lock().unwrap().raise(reason, Instant::now());
        if changed {
            self.status_changed();
        }
        changed
    }

    /// Tells subscribers the status or attention changed.
    fn status_changed(&self) {
        self.events.emit("pane.status", || {
            let activity = self.activity.lock().unwrap();
            Value::object([
                ("pane", self.id.into()),
                ("status", activity.status.name().into()),
                ("attention", rpc::attention(activity.attention.as_ref())),
            ])
        });
    }

    /// Re-derives the status (see [`status`]). Returns whether it or attention changed.
    fn update_status(&self) -> bool {
        let (running, integrated) = {
            let term = self.term.lock().unwrap();
            (term.running_command(), !term.marks().is_empty())
        };
        // Without shell integration, whatever is in the foreground other than the shell.
        let foreground = if running.is_some() || !integrated {
            self.foreground()
        } else {
            None
        };
        let idle_name = |f: &Foreground| match &self.remote {
            Some(_) => tmux::is_shell(&f.name),
            None => f.name == self.command,
        };
        let busy = running.is_some()
            || (!integrated && foreground.as_ref().is_some_and(|f| !idle_name(f)));
        // A pane started with a command line is running that, at first.
        let command = running
            .as_deref()
            .or((!integrated).then_some(self.command.as_str()));
        let agent = is_agent(command, foreground.as_ref());
        let focused = self.focused.load(Ordering::Relaxed);
        let changed = self.activity.lock().unwrap().update(
            Instant::now(),
            !self.is_alive(),
            busy,
            agent,
            focused,
        );
        if changed {
            self.status_changed();
        }
        changed
    }

    /// Current output generation.
    pub fn generation(&self) -> u64 {
        *self.changed.0.lock().unwrap()
    }

    /// Blocks until the generation moves past `seen` or `timeout` elapses.
    pub fn wait_output(&self, seen: u64, timeout: Duration) -> u64 {
        let (lock, cv) = &self.changed;
        let guard = lock.lock().unwrap();
        let (guard, _) = cv
            .wait_timeout_while(guard, timeout, |g| *g == seen)
            .unwrap();
        *guard
    }

    fn notify(&self) {
        let (lock, cv) = &self.changed;
        *lock.lock().unwrap() += 1;
        cv.notify_all();
    }

    /// Has the terminal pack the rows that came into its history, once
    /// nothing has been written for a tick of the monitor: while output
    /// streams, rows are reused as they are (see `Term::trim_history`).
    fn trim_when_quiet(&self) {
        let generation = *self.changed.0.lock().unwrap();
        let quiet = self.ticked_at.swap(generation, Ordering::Relaxed) == generation;
        if quiet && self.trimmed_at.swap(generation, Ordering::Relaxed) != generation {
            self.term.lock().unwrap().trim_history();
        }
    }
}

pub struct Mux {
    panes: Mutex<BTreeMap<PaneId, Arc<Pane>>>,
    next_id: AtomicU64,
    host: Arc<dyn Host>,
    socket: OnceLock<PathBuf>,
    /// For every pane's terminal.
    options: Mutex<TermOptions>,
    events: Arc<Events>,
    /// Itself, for the tmux sessions its panes start.
    me: Weak<Mux>,
    /// Whether `tmux -CC` shows tmux's windows as tabs (see [`tmux`]).
    tmux_enabled: AtomicBool,
}

impl Mux {
    pub fn new(host: Arc<dyn Host>) -> Arc<Self> {
        Self::with_options(host, TermOptions::default())
    }

    pub fn with_options(host: Arc<dyn Host>, options: TermOptions) -> Arc<Self> {
        let mux = Arc::new_cyclic(|me| Self {
            panes: Mutex::default(),
            next_id: AtomicU64::new(1),
            host,
            socket: OnceLock::new(),
            options: Mutex::new(options),
            events: Arc::default(),
            me: me.clone(),
            tmux_enabled: AtomicBool::new(true),
        });
        spawn_monitor(Arc::downgrade(&mux));
        mux
    }

    /// Changes the options of every pane's terminal, and of panes to come.
    pub fn set_options(&self, options: TermOptions) {
        // Stored first, so a pane spawned meanwhile gets them either way.
        *self.options.lock().unwrap() = options.clone();
        for pane in self.panes() {
            // A change of theme can answer programs (mode 2031), which
            // otherwise would wait for the pane's next output.
            // Sent with the lock held, so it can't overtake a reply made
            // just before.
            let mut term = pane.term.lock().unwrap();
            term.set_options(&options);
            let _ = pane.write(&term.take_responses());
        }
    }

    /// Whether `tmux -CC` in a pane shows tmux's windows as tabs; if not,
    /// its protocol shows as text.
    pub fn set_tmux_enabled(&self, enabled: bool) {
        self.tmux_enabled.store(enabled, Ordering::Relaxed);
    }

    /// The tmux session in control mode in pane `gateway`, if there is one.
    pub fn tmux(&self, gateway: PaneId) -> Option<Arc<tmux::Session>> {
        self.pane(gateway)?.tmux()
    }

    /// Panes needing the user, the longest waiting first.
    pub fn attention_queue(&self) -> Vec<Arc<Pane>> {
        let mut waiting: Vec<_> = self
            .panes()
            .into_iter()
            .filter_map(|p| Some((p.attention()?.since, p)))
            .collect();
        waiting.sort_by_key(|w| w.0);
        waiting.into_iter().map(|w| w.1).collect()
    }

    /// The control socket, once `listen` has bound it.
    pub fn socket_path(&self) -> Option<&Path> {
        self.socket.get().map(PathBuf::as_path)
    }

    pub fn spawn(&self, opts: SpawnOptions) -> io::Result<Arc<Pane>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let shell = opts.shell.clone().unwrap_or_else(default_shell);
        let name = Path::new(&shell)
            .file_name()
            .map_or("sh".into(), |n| n.to_string_lossy().into_owned());
        let mut cmd = Command::new(&shell);
        let label = match &opts.command {
            Some(line) => {
                cmd.args(["-l", "-c", line]);
                line.clone()
            }
            None => {
                cmd.arg0(format!("-{name}")); // leading dash: login shell
                name
            }
        };
        let home = env::var_os("HOME").map(PathBuf::from);
        if let Some(cwd) = opts.cwd.clone().or(home) {
            cmd.current_dir(cwd);
        }
        if let Some(lang) = LANG.get()
            && ["LANG", "LC_ALL", "LC_CTYPE"]
                .iter()
                .all(|k| env::var_os(k).is_none_or(|v| v.is_empty()))
        {
            cmd.env("LANG", lang);
        }
        cmd.envs(opts.env.iter().map(|(k, v)| (k, v)));
        cmd.env("MIGHTTY_PANE_ID", id.to_string());
        if let Some(socket) = self.socket_path() {
            cmd.env("MIGHTTY_SOCKET", socket);
        }
        // Every pane gets a nonce, integrated or not: without one, output
        // could fake marks and the directory (an `ssh` pane, another shell).
        let nonce =
            shell::integrate(&mut cmd, &shell, opts.command.is_none()).or_else(shell::nonce);

        let (cw, ch) = cell_pixels();
        let pixels = |cells: u16, size: u32| (u32::from(cells) * size).min(u16::MAX.into()) as u16;
        let size = WindowSize {
            cols: opts.cols,
            rows: opts.rows,
            pixel_width: pixels(opts.cols, cw),
            pixel_height: pixels(opts.rows, ch),
        };
        let pty = Pty::spawn(cmd, size)?;
        let reader = pty.reader()?;
        let mut term = Term::with_options(
            opts.cols.into(),
            opts.rows.into(),
            &self.options.lock().unwrap(),
        );
        if cw > 0 && ch > 0 {
            term.set_cell_pixels(cw, ch);
        }
        if let Some(nonce) = &nonce {
            term.set_mark_nonce(nonce);
        }
        let (input, pending) = mpsc::channel();
        let queued = Arc::new(AtomicUsize::new(0));
        spawn_writer(pty.writer()?, pending, queued.clone())?;
        let pane = Arc::new(Pane {
            id,
            term: Arc::new(Mutex::new(term)),
            command: label,
            options: opts.clone(),
            input,
            queued,
            pty: Some(Mutex::new(pty)),
            remote: None,
            tmux: Mutex::new(None),
            exit: Mutex::new(None),
            visible: AtomicBool::new(false),
            changed: (Mutex::new(0), Condvar::new()),
            ticked_at: AtomicU64::new(u64::MAX),
            trimmed_at: AtomicU64::new(u64::MAX),
            activity: Mutex::new(Activity::new()),
            awaited: AtomicBool::new(false),
            focused: AtomicBool::new(false),
            events: self.events.clone(),
            notification_requests: Mutex::new(Vec::new()),
        });
        self.panes.lock().unwrap().insert(id, pane.clone());
        self.events.emit("pane.opened", || {
            Value::object([
                ("pane", id.into()),
                ("command", pane.command.as_str().into()),
            ])
        });
        spawn_reader(pane.clone(), reader, self.me.clone(), self.host.clone());
        if opts.visible {
            pane.set_visible(self.host.show_pane(id, opts.placement));
        }
        Ok(pane)
    }

    /// Starts what `pane` ran again, as a new pane `cols` by `rows`. A
    /// shell starts in `cwd` if given, the directory it was last in; a
    /// command where it first ran, as it did then. The host shows it in
    /// place of the old one, which is left for the caller to close.
    pub fn respawn(
        &self,
        pane: &Pane,
        cwd: Option<PathBuf>,
        cols: u16,
        rows: u16,
    ) -> io::Result<Arc<Pane>> {
        let mut opts = pane.options.clone();
        if opts.command.is_none() {
            opts.cwd = cwd.or(opts.cwd);
        }
        opts.cols = cols.max(1);
        opts.rows = rows.max(1);
        opts.visible = false;
        self.spawn(opts)
    }

    pub fn pane(&self, id: PaneId) -> Option<Arc<Pane>> {
        self.panes.lock().unwrap().get(&id).cloned()
    }

    pub fn host(&self) -> &dyn Host {
        &*self.host
    }

    /// Who is subscribed to what.
    pub fn events(&self) -> &Events {
        &self.events
    }

    pub fn panes(&self) -> Vec<Arc<Pane>> {
        self.panes.lock().unwrap().values().cloned().collect()
    }

    /// Hangs up the pane's process and forgets the pane. False if unknown.
    /// A process still running [`HANGUP_GRACE`] later is killed.
    pub fn close(&self, id: PaneId) -> bool {
        let Some(pane) = self.panes.lock().unwrap().remove(&id) else {
            return false;
        };
        if let Some(remote) = &pane.remote {
            remote.close();
        } else if let Some(pty) = pane.pty.as_ref().filter(|_| pane.is_alive()) {
            let _ = pty.lock().unwrap().hangup();
            let pane = pane.clone();
            let _ = thread::Builder::new()
                .name("pane-hangup".into())
                .spawn(move || {
                    thread::sleep(HANGUP_GRACE);
                    if let Some(pty) = pane.pty.as_ref().filter(|_| pane.is_alive()) {
                        let _ = pty.lock().unwrap().kill();
                    }
                });
        }
        self.events
            .emit("pane.closed", || Value::object([("pane", id.into())]));
        self.host.pane_closed(id);
        true
    }
}

/// How long a closed pane's process has to exit before it's killed.
const HANGUP_GRACE: Duration = Duration::from_secs(3);

/// How often statuses are re-derived: agents going quiet produce no event.
const STATUS_INTERVAL: Duration = Duration::from_millis(250);

/// Keeps pane statuses current while `mux` lives.
fn spawn_monitor(mux: Weak<Mux>) {
    thread::Builder::new()
        .name("pane-status".into())
        .spawn(move || {
            while let Some(mux) = mux.upgrade() {
                for pane in mux.panes() {
                    if pane.update_status() {
                        mux.host.pane_status(pane.id);
                    }
                    pane.trim_when_quiet();
                }
                drop(mux);
                thread::sleep(STATUS_INTERVAL);
            }
        })
        .expect("failed to spawn status thread");
}

/// `$SHELL`, else the account's shell (apps opened from Finder may not
/// get `$SHELL`), else sh.
fn default_shell() -> String {
    env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(account_shell)
        .unwrap_or_else(|| "/bin/sh".into())
}

fn account_shell() -> Option<String> {
    use std::ffi::{CStr, c_char};
    #[repr(C)]
    struct Passwd {
        name: *const c_char,
        passwd: *const c_char,
        uid: u32,
        gid: u32,
        #[cfg(target_os = "macos")]
        change: i64,
        #[cfg(target_os = "macos")]
        class: *const c_char,
        gecos: *const c_char,
        dir: *const c_char,
        shell: *const c_char,
    }
    unsafe extern "C" {
        fn getuid() -> u32;
        fn getpwuid(uid: u32) -> *const Passwd;
    }
    // SAFETY: getpwuid returns null or a valid entry, read before any other call.
    unsafe {
        let entry = getpwuid(getuid());
        if entry.is_null() || (*entry).shell.is_null() {
            return None;
        }
        Some(
            CStr::from_ptr((*entry).shell)
                .to_string_lossy()
                .into_owned(),
        )
        .filter(|s| !s.is_empty())
    }
}

/// Notification requests kept for the host per pane.
const MAX_NOTIFICATION_REQUESTS: usize = 32;

/// Reads and parses on one thread. macOS hands out at most 1 KiB per PTY
/// read, and the writer refills the kernel buffer while we parse, so a
/// separate parser thread only adds hand-off cost (measured with
/// `examples/pipeline.rs`); keeping the parser fast is what matters.
fn spawn_reader(pane: Arc<Pane>, mut reader: File, mux: Weak<Mux>, host: Arc<dyn Host>) {
    thread::Builder::new()
        .name(format!("pane-{}", pane.id))
        .spawn(move || {
            let mut buf = vec![0; 64 * 1024];
            let mut watch = Watch::default();
            let mut router = tmux::Router::default();
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    // EIO once the child side closes (Linux).
                    Err(_) => break,
                };
                router.route(&pane, &mux, &host, &buf[..n], &mut |bytes| {
                    received(&pane, bytes, &mut watch, &*host);
                });
            }
            router.closed(&pane, &host);
            // Polled, not waited on with the pty locked: a child can close
            // the terminal and go on running, and typing, resizing and
            // asking what's in the foreground all take the lock.
            let Some(pty) = &pane.pty else {
                return;
            };
            let mut pause = Duration::from_millis(1);
            let status = loop {
                match pty.lock().unwrap().try_wait() {
                    Ok(None) => {}
                    done => break done.ok().flatten(),
                }
                thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(250));
            };
            let code = status.and_then(|status| status.code());
            *pane.exit.lock().unwrap() = Some(code);
            pane.notify();
            if pane.update_status() {
                host.pane_status(pane.id);
            }
            pane.events.emit("pane.exited", || {
                Value::object([("pane", pane.id.into()), ("exit_code", code.into())])
            });
            host.pane_exited(pane.id);
        })
        .expect("failed to spawn pane reader thread");
}

/// Parses output from a pane's program into its terminal and tells
/// whoever needs to know.
pub(crate) fn received(pane: &Pane, bytes: &[u8], watch: &mut Watch, host: &dyn Host) {
    let (bells, notifications, requests, finished) = {
        let mut term = pane.term.lock().unwrap();
        term.feed(bytes);
        let finished = watch.check(pane, &mut term);
        // Sent with the lock held, so replies reach the program in the
        // order they were made, with those other threads make
        // (visibility, theme); writing only queues them.
        let _ = pane.write(&term.take_responses());
        (
            term.bells(),
            term.take_notifications(),
            term.take_notification_requests(),
            finished,
        )
    };
    if !requests.is_empty() {
        let mut queue = pane.notification_requests.lock().unwrap();
        queue.extend(requests);
        // Unless the host stopped taking them: the newest.
        let over = queue.len().saturating_sub(MAX_NOTIFICATION_REQUESTS);
        queue.drain(..over);
        drop(queue);
        host.pane_notifications(pane.id);
    }
    if let Some(reason) = finished
        && pane.request_attention(reason)
    {
        host.pane_status(pane.id);
    }
    pane.notify();
    host.pane_output(pane.id);
    let focused = pane.focused.load(Ordering::Relaxed);
    if pane
        .activity
        .lock()
        .unwrap()
        .output(Instant::now(), bells, notifications, focused)
    {
        pane.status_changed();
        host.pane_status(pane.id);
    }
}

/// What a pane's reader last told subscribers, to tell them what changed.
#[derive(Default)]
pub(crate) struct Watch {
    title: String,
    cwd: Option<String>,
    command_started: Option<Instant>,
}

impl Watch {
    /// Tells subscribers what changed. Returns why the pane needs the user,
    /// if a command that ran a while finished.
    fn check(&mut self, pane: &Pane, term: &mut Term) -> Option<Reason> {
        let mut finished = None;
        let events = &pane.events;
        let commands = term.take_command_events();
        let id = || ("pane", pane.id.into());
        if term.title() != self.title {
            self.title = term.title().to_owned();
            events.emit("pane.title", || {
                Value::object([id(), ("title", self.title.as_str().into())])
            });
        }
        if term.cwd() != self.cwd.as_deref() {
            self.cwd = term.cwd().map(str::to_owned);
            events.emit("pane.cwd", || {
                Value::object([id(), ("cwd", self.cwd.clone().into())])
            });
        }
        for event in commands {
            match event {
                CommandEvent::Started { command } => {
                    self.command_started = Some(Instant::now());
                    events.emit("command.started", || {
                        Value::object([id(), ("command", command.into())])
                    });
                }
                CommandEvent::Finished { command, exit_code } => {
                    let took = self.command_started.take().map(|t| t.elapsed());
                    let duration = took.map(|t| t.as_millis() as u64);
                    let awaited = pane.awaited.load(Ordering::Relaxed);
                    if let Some(took) = took.filter(|&t| !awaited && status::finish_needs_user(t)) {
                        finished = Some(Reason::Finished {
                            command: command.clone(),
                            exit_code,
                            took,
                        });
                    }
                    events.emit("command.finished", || {
                        Value::object([
                            id(),
                            ("command", command.into()),
                            ("exit_code", exit_code.into()),
                            ("duration_ms", duration.into()),
                        ])
                    });
                }
            }
        }
        finished
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn account_shell_exists() {
        let shell = account_shell().expect("an account shell");
        assert!(Path::new(&shell).exists(), "{shell}");
    }

    #[test]
    fn placements_by_name() {
        assert_eq!(Placement::parse("window", Some(3)), Some(Placement::Window));
        assert_eq!(
            Placement::parse("tab", Some(3)),
            Some(Placement::Tab { beside: Some(3) })
        );
        assert_eq!(
            Placement::parse("right", None),
            Some(Placement::Split {
                beside: None,
                down: false
            })
        );
        assert_eq!(
            Placement::parse("down", Some(1)),
            Some(Placement::Split {
                beside: Some(1),
                down: true
            })
        );
        assert_eq!(Placement::parse("left", None), None);
    }

    /// Without a UI, a visible pane isn't shown, wherever it was asked for.
    #[test]
    fn headless_spawns_stay_hidden() {
        let mux = Mux::new(Arc::new(Headless));
        let params =
            mightty_json::parse(r#"{"command":"sleep 5","placement":"right","beside":1}"#).unwrap();
        let pane = handle(&mux, "pane.spawn", &params).unwrap();
        assert_eq!(pane["visible"].as_bool(), Some(false));
        assert!(pane["window"].is_null());
        let bad = mightty_json::parse(r#"{"command":"true","placement":"sideways"}"#).unwrap();
        assert!(
            handle(&mux, "pane.spawn", &bad)
                .unwrap_err()
                .message
                .contains("unknown placement")
        );
        assert!(
            handle(
                &mux,
                "pane.focus",
                &pane_param(pane["id"].as_u64().unwrap())
            )
            .is_err()
        );
        mux.close(pane["id"].as_u64().unwrap());
    }

    /// Each integrated shell reports its directory with the pane's nonce,
    /// and odd names (`;`, `%`, spaces) arrive whole; output can't change it.
    #[test]
    fn writes_to_a_pane_that_isnt_reading_dont_block() {
        let mux = Mux::new(Arc::new(Headless));
        let pane = mux
            .spawn(SpawnOptions {
                command: Some("sleep 30".into()),
                ..Default::default()
            })
            .unwrap();
        let start = Instant::now();
        let chunk = vec![b'x'; 1 << 20];
        let refused = (0..=MAX_QUEUED >> 20).any(|_| pane.write(&chunk).is_err());
        assert!(
            refused && start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
        mux.close(pane.id);
    }

    #[test]
    fn an_ended_program_starts_again_as_a_new_pane() {
        let mux = Mux::new(Arc::new(Headless));
        let pane = mux
            .spawn(SpawnOptions {
                command: Some("printf \"$PWD\"; exit 3".into()),
                cwd: Some(fs::canonicalize(std::env::temp_dir()).unwrap()),
                cols: 40,
                rows: 10,
                ..Default::default()
            })
            .unwrap();
        let ended = |pane: &Pane| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while pane.is_alive() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            pane.exit_status()
        };
        assert_eq!(ended(&pane), Some(Some(3)));
        let dir = fs::canonicalize(std::env::temp_dir()).unwrap();
        let again = mux.respawn(&pane, None, 40, 10).unwrap();
        assert_ne!(again.id, pane.id);
        assert_eq!(again.command, pane.command);
        let term = again.term.lock().unwrap();
        assert_eq!((term.cols(), term.rows()), (40, 10));
        drop(term);
        assert_eq!(ended(&again), Some(Some(3)));
        // A command runs again where it first ran.
        let screen = again.term.lock().unwrap().screen_text();
        assert!(screen.contains(dir.to_str().unwrap()), "{screen}");
        mux.close(pane.id);
        mux.close(again.id);
    }

    #[test]
    fn shells_report_their_directory() {
        let dir = std::env::temp_dir().join(format!("mightty cwd;test %41 {}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dir = fs::canonicalize(&dir).unwrap();
        let mux = Mux::new(Arc::new(Headless));
        for shell in ["/bin/zsh", "/bin/bash", "/opt/homebrew/bin/fish"] {
            if !Path::new(shell).exists() {
                continue;
            }
            let opts = SpawnOptions {
                shell: Some(shell.into()),
                cwd: Some(dir.clone()),
                ..Default::default()
            };
            let pane = mux.spawn(opts).unwrap();
            let cwd = || pane.term.lock().unwrap().cwd().map(str::to_owned);
            let deadline = Instant::now() + Duration::from_secs(10);
            while cwd().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            assert_eq!(cwd().as_deref(), dir.to_str(), "{shell}");
            // A program's output naming another directory is ignored.
            pane.write(b"printf '\\033]7;file://h/etc\\a'\r").unwrap();
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(cwd().as_deref(), dir.to_str(), "{shell}");
            mux.close(pane.id);
        }
        fs::remove_dir(&dir).unwrap();
    }

    fn pane_param(id: u64) -> mightty_json::Value {
        mightty_json::Value::object([("pane", id.into())])
    }
}
