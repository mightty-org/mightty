//! tmux control mode: `tmux -CC` in a pane hands Mightty tmux's windows
//! and panes to show as its own tabs and splits. tmux runs the programs;
//! each of its panes is a [`Pane`] here without a process, its output
//! coming as `%output` lines through the pane `tmux -CC` runs in (the
//! gateway) and its input going back as `send-keys`.

mod protocol;

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread;

use mightty_json::Value;
use mightty_pty::Foreground;
use mightty_term::Term;

use crate::status::Activity;
use crate::{Host, Mux, Pane, PaneId, SpawnOptions, Watch, received};
pub use protocol::{Axis, Layout};
use protocol::{Event, Notice, START, Stream};

/// What may run in front of a pane when tmux's control mode starts there:
/// tmux itself, or a remote shell's client with tmux on the other side.
/// Anything else printing the start (a file shown with `cat`) would have
/// Mightty type tmux commands into the shell.
const STARTERS: &[&str] = &["tmux", "ssh", "mosh-client", "autossh", "et"];

/// Shown in the gateway while control mode lasts: typing there would
/// go to tmux as commands, so only Esc does anything.
const NOTE: &[u8] =
    b"\r\n\x1b[2mThis tmux session is open in the tabs after this one. Press Esc to detach.\x1b[m\r\n";

/// Lines of a tmux pane's history read when it's first shown.
const HISTORY: u32 = 10_000;

/// Panes shown of one session, at most, and cells in all of them.
const MAX_PANES: usize = 512;
const MAX_CELLS: usize = 16_000_000;

/// Bytes typed per `send-keys`, so a long paste doesn't make one huge command.
const KEYS_PER_COMMAND: usize = 256;

/// Shells, which a tmux pane isn't busy running.
const SHELLS: &[&str] = &[
    "zsh", "bash", "fish", "sh", "dash", "ksh", "tcsh", "csh", "nu", "elvish", "xonsh", "login",
];

pub(crate) fn is_shell(name: &str) -> bool {
    SHELLS.contains(&name.trim_start_matches('-'))
}

/// Finds control mode's start in a gateway's output and passes what's
/// tmux's to its session, the rest to its terminal.
#[derive(Default)]
pub(crate) struct Router {
    /// The end of the last read, if it might be the start of `START`.
    held: Vec<u8>,
}

impl Router {
    pub fn route(
        &mut self,
        pane: &Arc<Pane>,
        mux: &Weak<Mux>,
        host: &Arc<dyn Host>,
        bytes: &[u8],
        term: &mut dyn FnMut(&[u8]),
    ) {
        let joined;
        let mut bytes = if self.held.is_empty() {
            bytes
        } else {
            self.held.extend_from_slice(bytes);
            joined = std::mem::take(&mut self.held);
            &joined[..]
        };
        loop {
            let session = pane.tmux.lock().unwrap().clone();
            if let Some(session) = session {
                match session.feed(bytes) {
                    None => return,
                    // Control mode ended: the rest is the terminal's.
                    Some(rest) => {
                        *pane.tmux.lock().unwrap() = None;
                        session.ended(host);
                        if rest.is_empty() {
                            return;
                        }
                        // It may hold no start, or another session's.
                        return self.route(pane, mux, host, &rest, term);
                    }
                }
            }
            let Some(at) = find(bytes, START) else {
                // Hold back what may begin the start, until the next read.
                let keep = partial_start(bytes);
                let (now, later) = bytes.split_at(bytes.len() - keep);
                if !now.is_empty() {
                    term(now);
                }
                self.held.extend_from_slice(later);
                return;
            };
            let allowed = mux.upgrade().is_some_and(|m| {
                m.tmux_enabled.load(Ordering::Relaxed)
                    && pane
                        .foreground_name()
                        .is_some_and(|name| STARTERS.contains(&name.as_str()))
            });
            if !allowed {
                term(&bytes[..at + START.len()]);
                bytes = &bytes[at + START.len()..];
                continue;
            }
            if at > 0 {
                term(&bytes[..at]);
            }
            *pane.tmux.lock().unwrap() = Some(Session::new(mux.clone(), pane, host.clone()));
            bytes = &bytes[at + START.len()..];
        }
    }

    /// The gateway's program ended: so did tmux's control mode.
    pub fn closed(&mut self, pane: &Pane, host: &Arc<dyn Host>) {
        if let Some(session) = pane.tmux.lock().unwrap().take() {
            session.ended(host);
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let mut from = 0;
    while let Some(i) = haystack[from..].iter().position(|&b| b == needle[0]) {
        let at = from + i;
        if haystack[at..].starts_with(needle) {
            return Some(at);
        }
        from = at + 1;
    }
    None
}

/// How many bytes at the end of `bytes` begin `START` without finishing it.
fn partial_start(bytes: &[u8]) -> usize {
    (1..START.len())
        .rev()
        .find(|&n| bytes.len() >= n && START.starts_with(&bytes[bytes.len() - n..]))
        .unwrap_or(0)
}

/// A tmux pane shown as a [`Pane`].
pub(crate) struct Remote {
    session: Weak<Session>,
    gateway: PaneId,
    pub id: u32,
    /// What tmux says runs in it (`pane_current_command`).
    command: Mutex<String>,
    watch: Mutex<Watch>,
}

impl Remote {
    pub fn gateway(&self) -> PaneId {
        self.gateway
    }

    pub fn foreground(&self) -> Option<Foreground> {
        let name = self.command.lock().unwrap().clone();
        (!name.is_empty()).then(|| Foreground {
            args: vec![name.clone()],
            name,
        })
    }

    /// The user closed it: tmux closes it too, unless the session is
    /// going or gone anyway.
    pub fn close(&self) {
        if let Some(session) = self.session.upgrade() {
            session.kill_pane(self.id);
        }
    }
}

/// A tmux window, as the app shows it: a tab.
#[derive(Clone, Debug)]
pub struct Window {
    /// tmux's number for it (`@3` is 3).
    pub id: u32,
    pub name: String,
    /// Its panes, as Mightty's.
    pub layout: Layout<PaneId>,
    /// The pane tmux has active in it.
    pub active: Option<PaneId>,
}

/// The session as it stands, for the app to show.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub name: String,
    /// In tmux's order.
    pub windows: Vec<Window>,
    /// The window tmux has current.
    pub current: Option<u32>,
    /// Control mode is over: its tabs go.
    pub ended: bool,
}

struct WindowState {
    index: u32,
    name: String,
    layout: Option<Layout>,
    active: Option<u32>,
}

/// What a command's reply is for.
enum Pending {
    Ignore,
    /// `list-windows`: every window, with its layout.
    Windows,
    /// A pane's cursor and modes, read before its contents.
    Modes(u32),
    /// A pane's contents: the normal screen and history, or the alternate screen.
    Capture {
        pane: u32,
        alternate: bool,
    },
}

/// A pane being filled with what it showed before Mightty saw it. Its
/// output meanwhile is already in what's read, so it's dropped.
struct Loading {
    modes: Vec<String>,
    primary: Option<Vec<Vec<u8>>>,
}

struct State {
    stream: Stream,
    started: bool,
    pending: VecDeque<Pending>,
    name: String,
    windows: BTreeMap<u32, WindowState>,
    current: Option<u32>,
    panes: BTreeMap<u32, Arc<Pane>>,
    loading: BTreeMap<u32, Loading>,
    /// The size last asked for, in cells.
    size: Option<(u16, u16)>,
    /// Detaching or killing the session: closing its panes leaves tmux alone.
    leaving: bool,
    ended: bool,
}

/// tmux in control mode in a pane.
pub struct Session {
    mux: Weak<Mux>,
    gateway: Weak<Pane>,
    gateway_id: PaneId,
    host: Arc<dyn Host>,
    me: Weak<Session>,
    state: Mutex<State>,
}

impl Session {
    fn new(mux: Weak<Mux>, gateway: &Arc<Pane>, host: Arc<dyn Host>) -> Arc<Self> {
        Arc::new_cyclic(|me| Session {
            mux,
            gateway: Arc::downgrade(gateway),
            gateway_id: gateway.id,
            host,
            me: me.clone(),
            state: Mutex::new(State {
                stream: Stream::default(),
                started: false,
                pending: VecDeque::new(),
                name: String::new(),
                windows: BTreeMap::new(),
                current: None,
                panes: BTreeMap::new(),
                loading: BTreeMap::new(),
                size: None,
                leaving: false,
                ended: false,
            }),
        })
    }

    /// The pane `tmux -CC` runs in.
    pub fn gateway(&self) -> PaneId {
        self.gateway_id
    }

    pub fn snapshot(&self) -> Snapshot {
        let state = self.state.lock().unwrap();
        let mut windows: Vec<(&u32, &WindowState)> = state.windows.iter().collect();
        windows.sort_by_key(|(_, w)| w.index);
        let pane = |id: u32| state.panes.get(&id).map(|p| p.id);
        Snapshot {
            name: state.name.clone(),
            windows: windows
                .into_iter()
                .filter_map(|(&id, w)| {
                    Some(Window {
                        id,
                        name: w.name.clone(),
                        layout: w.layout.as_ref()?.map(&mut |p| pane(p))?,
                        active: w.active.and_then(pane),
                    })
                })
                .collect(),
            current: state.current,
            ended: state.ended,
        }
    }

    /// Asks tmux to make its windows `cols` by `rows` cells.
    pub fn resize(&self, cols: u16, rows: u16) {
        let mut state = self.state.lock().unwrap();
        let size = (cols.max(2), rows.max(2));
        if state.size != Some(size) && state.started {
            state.size = Some(size);
            self.command(
                &mut state,
                &format!("refresh-client -C {}x{}", size.0, size.1),
                Pending::Ignore,
            );
        }
    }

    pub fn new_window(&self) {
        self.run("new-window -c \"#{pane_current_path}\"");
    }

    /// Splits tmux pane `pane`, the new one right of it (`Axis::Row`) or below.
    pub fn split(&self, pane: u32, axis: Axis) {
        let flag = if axis == Axis::Row { "-h" } else { "-v" };
        self.run(&format!(
            "split-window {flag} -t %{pane} -c \"#{{pane_current_path}}\""
        ));
    }

    pub fn select_window(&self, window: u32) {
        let mut state = self.state.lock().unwrap();
        if state.current != Some(window) {
            state.current = Some(window);
            self.command(
                &mut state,
                &format!("select-window -t @{window}"),
                Pending::Ignore,
            );
        }
    }

    pub fn select_pane(&self, pane: u32) {
        let mut state = self.state.lock().unwrap();
        let window = state
            .windows
            .iter()
            .find(|(_, w)| w.layout.as_ref().is_some_and(|l| l.panes().contains(&pane)))
            .map(|(&id, _)| id);
        if let Some(window) = window
            && state.windows[&window].active != Some(pane)
        {
            state.windows.get_mut(&window).unwrap().active = Some(pane);
            self.command(
                &mut state,
                &format!("select-pane -t %{pane}"),
                Pending::Ignore,
            );
        }
    }

    pub fn rename_window(&self, window: u32, name: &str) {
        // tmux expands formats in the name: `#(...)` would run a command.
        let name = name.replace('#', "##");
        self.run(&format!("rename-window -t @{window} {}", quote(&name)));
    }

    /// Makes tmux pane `pane` `cells` wide (`Axis::Row`) or high.
    pub fn resize_pane(&self, pane: u32, axis: Axis, cells: u16) {
        let flag = if axis == Axis::Row { "-x" } else { "-y" };
        self.run(&format!("resize-pane -t %{pane} {flag} {cells}"));
    }

    /// Closes tmux window `window` and its programs. It's gone from the
    /// snapshot at once, not when tmux says so.
    pub fn kill_window(&self, window: u32) {
        let mut state = self.state.lock().unwrap();
        if state.windows.remove(&window).is_some() {
            self.sync_panes(&mut state);
            self.command(
                &mut state,
                &format!("kill-window -t @{window}"),
                Pending::Ignore,
            );
        }
    }

    /// Leaves tmux, its programs running on, to attach to again.
    pub fn detach(&self) {
        let mut state = self.state.lock().unwrap();
        state.leaving = true;
        self.command(&mut state, "detach-client", Pending::Ignore);
    }

    /// Ends the session and every program in it.
    pub fn kill(&self) {
        let mut state = self.state.lock().unwrap();
        state.leaving = true;
        self.command(&mut state, "kill-session", Pending::Ignore);
    }

    /// From now on, closing its panes leaves tmux alone: the gateway is
    /// closing, which detaches.
    pub fn leave(&self) {
        self.state.lock().unwrap().leaving = true;
    }

    fn kill_pane(&self, pane: u32) {
        // It stays in `panes` until tmux's layout loses it, so the
        // window's layout still maps meanwhile.
        let mut state = self.state.lock().unwrap();
        if !state.leaving && !state.ended {
            self.command(
                &mut state,
                &format!("kill-pane -t %{pane}"),
                Pending::Ignore,
            );
        }
    }

    fn send_keys(&self, pane: u32, bytes: &[u8]) {
        let mut state = self.state.lock().unwrap();
        if state.ended {
            return;
        }
        for chunk in bytes.chunks(KEYS_PER_COMMAND) {
            let mut command = format!("send-keys -H -t %{pane}");
            for b in chunk {
                command.push_str(&format!(" {b:02x}"));
            }
            self.command(&mut state, &command, Pending::Ignore);
        }
    }

    fn run(&self, command: &str) {
        let mut state = self.state.lock().unwrap();
        self.command(&mut state, command, Pending::Ignore);
    }

    /// Sends a command, with what its reply is for. Called with the state
    /// locked, so replies come back in the order `pending` expects.
    fn command(&self, state: &mut State, command: &str, pending: Pending) {
        // One command per line: a line break in it would make two.
        if state.ended || command.contains(['\n', '\r']) {
            return;
        }
        let Some(gateway) = self.gateway.upgrade() else {
            return;
        };
        let mut line = command.as_bytes().to_vec();
        line.push(b'\n');
        if gateway.write(&line).is_ok() {
            state.pending.push_back(pending);
        }
    }

    /// Takes tmux's output. Returns what follows once control mode ends,
    /// for the gateway's terminal; `None` while it goes on.
    fn feed(&self, bytes: &[u8]) -> Option<Vec<u8>> {
        let mut events = Vec::new();
        let mut state = self.state.lock().unwrap();
        state.stream.feed(bytes, &mut events);
        let mut changed = false;
        let mut rest = None;
        for event in events {
            match event {
                // The first reply is to the command tmux was started with
                // (`new`, `attach`). Nothing is sent before it: if it failed
                // ("no sessions"), tmux is exiting, and what was sent would
                // reach the shell instead.
                Event::Attached { ok, lines } => {
                    if ok {
                        state.started = true;
                        self.start(&mut state);
                    } else {
                        self.show_error(&lines);
                    }
                }
                Event::Reply { ok, lines } => {
                    let pending = state.pending.pop_front().unwrap_or(Pending::Ignore);
                    changed |= self.reply(&mut state, pending, ok, lines);
                }
                Event::Notice(notice) => changed |= self.notice(&mut state, notice),
                Event::End(after) | Event::NotTmux(after) => rest = Some(after),
            }
        }
        drop(state);
        if changed {
            self.host.tmux_changed(self.gateway_id);
        }
        rest
    }

    /// tmux attached: the gateway says where the session is, and its
    /// windows are read.
    fn start(&self, state: &mut State) {
        self.to_gateway(NOTE);
        self.command(
            state,
            "refresh-client -B mightty-command:%*:#{pane_current_command}",
            Pending::Ignore,
        );
        self.list_windows(state);
    }

    /// tmux couldn't attach: its message goes to the gateway's terminal.
    fn show_error(&self, lines: &[Vec<u8>]) {
        let mut bytes = Vec::new();
        for line in lines {
            bytes.extend(line.iter().filter(|&&b| b >= b' ' || b == b'\t'));
            bytes.extend_from_slice(b"\r\n");
        }
        self.to_gateway(&bytes);
    }

    fn to_gateway(&self, bytes: &[u8]) {
        if let Some(gateway) = self.gateway.upgrade() {
            let mut term = gateway.term.lock().unwrap();
            term.feed(bytes);
            term.take_responses();
            drop(term);
            gateway.notify();
            self.host.pane_output(self.gateway_id);
        }
    }

    fn list_windows(&self, state: &mut State) {
        self.command(
            state,
            "list-windows -F \"#{window_id} #{window_index} #{window_active} #{pane_id} #{window_layout} #{window_name}\"",
            Pending::Windows,
        );
    }

    /// Handles a reply. Returns whether what the app shows changed.
    fn reply(&self, state: &mut State, pending: Pending, ok: bool, lines: Vec<Vec<u8>>) -> bool {
        match pending {
            Pending::Ignore => false,
            Pending::Windows if ok => {
                let mut seen = Vec::new();
                for line in &lines {
                    let line = String::from_utf8_lossy(line);
                    let mut words = line.splitn(6, ' ');
                    let mut next = || words.next().unwrap_or_default();
                    let (id, index, active, pane, layout, name) =
                        (next(), next(), next(), next(), next(), next());
                    let (Some(id), Some(layout)) =
                        (protocol::id(id, '@'), protocol::parse_layout(layout))
                    else {
                        continue;
                    };
                    seen.push(id);
                    let window = state.windows.entry(id).or_insert(WindowState {
                        index: 0,
                        name: String::new(),
                        layout: None,
                        active: None,
                    });
                    window.index = index.parse().unwrap_or(id);
                    window.name = name.to_owned();
                    window.layout = Some(layout);
                    window.active = protocol::id(pane, '%');
                    if active == "1" && state.current.is_none() {
                        state.current = Some(id);
                    }
                }
                state.windows.retain(|id, _| seen.contains(id));
                self.sync_panes(state);
                true
            }
            Pending::Windows => false,
            Pending::Modes(pane) => {
                let modes: Vec<String> = lines
                    .first()
                    .map(|l| {
                        String::from_utf8_lossy(l)
                            .split(' ')
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let alternate = mode(&modes, 2) == 1;
                if let Some(loading) = state.loading.get_mut(&pane) {
                    loading.modes = modes;
                    self.command(
                        state,
                        &format!("capture-pane -p -e -t %{pane} -S -{HISTORY}"),
                        Pending::Capture {
                            pane,
                            alternate: false,
                        },
                    );
                    if alternate {
                        self.command(
                            state,
                            &format!("capture-pane -p -e -a -q -t %{pane}"),
                            Pending::Capture {
                                pane,
                                alternate: true,
                            },
                        );
                    }
                }
                false
            }
            Pending::Capture { pane, alternate } => {
                let Some(loading) = state.loading.get_mut(&pane) else {
                    return false;
                };
                let wants_alternate = mode(&loading.modes, 2) == 1;
                if !alternate && wants_alternate {
                    loading.primary = Some(lines);
                    return false;
                }
                let loading = state.loading.remove(&pane).unwrap();
                let (primary, alternate) = match loading.primary {
                    Some(primary) => (primary, Some(lines)),
                    None => (lines, None),
                };
                if let Some(pane) = state.panes.get(&pane) {
                    fill(pane, &primary, alternate.as_deref(), &loading.modes);
                    self.host.pane_output(pane.id);
                }
                false
            }
        }
    }

    /// Handles a notification. Returns whether what the app shows changed.
    fn notice(&self, state: &mut State, notice: Notice) -> bool {
        match notice {
            Notice::Output { pane, data } => {
                if state.loading.contains_key(&pane) {
                    return false;
                }
                if let Some(pane) = state.panes.get(&pane) {
                    let remote = pane.remote.as_ref().unwrap();
                    let mut watch = remote.watch.lock().unwrap();
                    received(pane, &data, &mut watch, &*self.host);
                }
                false
            }
            Notice::LayoutChange { window, layout } => {
                let w = state.windows.entry(window).or_insert(WindowState {
                    index: window,
                    name: String::new(),
                    layout: None,
                    active: None,
                });
                w.layout = Some(layout);
                self.sync_panes(state);
                true
            }
            Notice::WindowAdd(_) => {
                // Its name and place come with the list.
                self.list_windows(state);
                false
            }
            Notice::WindowClose(window) => {
                let gone = state.windows.remove(&window).is_some();
                if gone {
                    self.sync_panes(state);
                }
                gone
            }
            Notice::WindowRenamed { window, name } => match state.windows.get_mut(&window) {
                Some(w) => {
                    w.name = name;
                    true
                }
                None => false,
            },
            Notice::WindowPaneChanged { window, pane } => match state.windows.get_mut(&window) {
                Some(w) => {
                    w.active = Some(pane);
                    true
                }
                None => false,
            },
            Notice::SessionChanged { name } => {
                let switched = state.started && !state.name.is_empty();
                state.name = name;
                if switched {
                    // Another session's windows replace this one's.
                    state.windows.clear();
                    state.current = None;
                    self.sync_panes(state);
                    self.list_windows(state);
                }
                true
            }
            Notice::SessionRenamed { name } => {
                state.name = name;
                true
            }
            Notice::SessionWindowChanged { window } => {
                state.current = Some(window);
                true
            }
            Notice::Subscription { name, pane, value } => {
                if name == "mightty-command"
                    && let Some(pane) = state.panes.get(&pane)
                {
                    *pane.remote.as_ref().unwrap().command.lock().unwrap() = value;
                    // The title may show it.
                    self.host.pane_output(pane.id);
                }
                false
            }
            Notice::Exit(_) => {
                state.leaving = true;
                false
            }
            Notice::Other => false,
        }
    }

    /// Makes `panes` match the windows' layouts: new panes made, gone
    /// ones ended, sizes as tmux has them.
    fn sync_panes(&self, state: &mut State) {
        let Some(mux) = self.mux.upgrade() else {
            return;
        };
        let mut wanted: BTreeMap<u32, (u16, u16)> = BTreeMap::new();
        for w in state.windows.values() {
            for (id, cols, rows) in w.layout.iter().flat_map(Layout::sizes) {
                wanted.insert(id, (cols, rows));
            }
        }
        // Each pane is a terminal and a thread: a session can't ask for
        // any number, or any size in all. Panes past that aren't shown,
        // and those already made end, so what's kept stays within it.
        let mut cells = 0;
        let mut count = 0;
        wanted.retain(|_, &mut (cols, rows)| {
            cells += usize::from(cols) * usize::from(rows);
            count += 1;
            cells <= MAX_CELLS && count <= MAX_PANES
        });
        let gone: Vec<u32> = state
            .panes
            .keys()
            .filter(|id| !wanted.contains_key(id))
            .copied()
            .collect();
        for id in gone {
            if let Some(pane) = state.panes.remove(&id) {
                state.loading.remove(&id);
                end(&mux, &pane);
            }
        }
        for (&id, &(cols, rows)) in &wanted {
            if let Some(pane) = state.panes.get(&id) {
                let mut term = pane.term.lock().unwrap();
                if (term.cols(), term.rows()) != (cols.into(), rows.into()) {
                    term.resize(cols.into(), rows.into());
                    // A size report, if the program asked for them.
                    let replies = term.take_responses();
                    drop(term);
                    let _ = pane.write(&replies);
                }
                continue;
            }
            let pane = self.add_pane(&mux, id, cols, rows);
            state.panes.insert(id, pane);
            state.loading.insert(
                id,
                Loading {
                    modes: Vec::new(),
                    primary: None,
                },
            );
            self.command(
                state,
                &format!("display-message -p -t %{id} \"{MODES}\""),
                Pending::Modes(id),
            );
        }
    }

    /// A [`Pane`] for tmux pane `id`.
    fn add_pane(&self, mux: &Arc<Mux>, id: u32, cols: u16, rows: u16) -> Arc<Pane> {
        let pane_id = mux.next_id.fetch_add(1, Ordering::Relaxed);
        let mut term = Term::with_options(cols.into(), rows.into(), &mux.options.lock().unwrap());
        let (cw, ch) = crate::cell_pixels();
        if cw > 0 && ch > 0 {
            term.set_cell_pixels(cw, ch);
        }
        // A nonce no shell in tmux knows: what runs there can't fake the
        // marks of a finished command (see `Term::set_mark_nonce`). Without
        // randomness, ESC, which ends an OSC and so can't be in one.
        term.set_mark_nonce(&crate::shell::nonce().unwrap_or_else(|| "\x1b".into()));
        let (input, typed) = mpsc::channel::<Vec<u8>>();
        let queued = Arc::new(AtomicUsize::new(0));
        let pane = Arc::new(Pane {
            id: pane_id,
            term: Arc::new(Mutex::new(term)),
            command: "tmux".into(),
            options: SpawnOptions {
                cols,
                rows,
                visible: false,
                ..Default::default()
            },
            input,
            queued: queued.clone(),
            pty: None,
            remote: Some(Remote {
                session: self.me.clone(),
                gateway: self.gateway_id,
                id,
                command: Mutex::new(String::new()),
                watch: Mutex::new(Watch::default()),
            }),
            tmux: Mutex::new(None),
            exit: Mutex::new(None),
            visible: AtomicBool::new(false),
            changed: (Mutex::new(0), Condvar::new()),
            ticked_at: AtomicU64::new(u64::MAX),
            trimmed_at: AtomicU64::new(u64::MAX),
            activity: Mutex::new(Activity::new()),
            awaited: AtomicBool::new(false),
            focused: AtomicBool::new(false),
            events: mux.events.clone(),
            notification_requests: Mutex::new(Vec::new()),
        });
        // Typing goes to tmux as `send-keys`, from a thread of its own as
        // a process's input would.
        let session = self.me.clone();
        let _ = thread::Builder::new()
            .name(format!("tmux-pane-{id}"))
            .spawn(move || {
                for bytes in typed {
                    queued.fetch_sub(bytes.len(), Ordering::Relaxed);
                    match session.upgrade() {
                        Some(session) => session.send_keys(id, &bytes),
                        None => return,
                    }
                }
            });
        mux.panes.lock().unwrap().insert(pane_id, pane.clone());
        mux.events.emit("pane.opened", || {
            Value::object([("pane", pane_id.into()), ("command", "tmux".into())])
        });
        pane
    }

    /// Control mode is over: its panes end, and its tabs go.
    fn ended(&self, host: &Arc<dyn Host>) {
        let mut state = self.state.lock().unwrap();
        if state.ended {
            return;
        }
        state.ended = true;
        state.windows.clear();
        state.loading.clear();
        if let Some(mux) = self.mux.upgrade() {
            for pane in std::mem::take(&mut state.panes).into_values() {
                end(&mux, &pane);
            }
        }
        drop(state);
        host.tmux_changed(self.gateway_id);
    }
}

/// A tmux pane that's gone: it's gone from Mightty too.
fn end(mux: &Mux, pane: &Arc<Pane>) {
    *pane.exit.lock().unwrap() = Some(Some(0));
    pane.notify();
    // Unless the user closed it, which said so.
    if mux.panes.lock().unwrap().remove(&pane.id).is_some() {
        let id = pane.id;
        mux.events
            .emit("pane.closed", || Value::object([("pane", id.into())]));
    }
}

/// What's read of a pane before showing it: where the cursor is, which
/// screen, and the modes its program set, which `capture-pane` doesn't give.
const MODES: &str = "#{cursor_x} #{cursor_y} #{alternate_on} #{cursor_flag} #{keypad_cursor_flag} \
#{keypad_flag} #{mouse_standard_flag} #{mouse_button_flag} #{mouse_any_flag} #{mouse_sgr_flag} \
#{scroll_region_upper} #{scroll_region_lower} #{insert_flag} #{wrap_flag}";

fn mode(modes: &[String], i: usize) -> u32 {
    modes.get(i).and_then(|m| m.parse().ok()).unwrap_or(0)
}

/// Shows what tmux pane showed: its history and screen, the alternate
/// screen over them if that's up, then its modes and cursor.
fn fill(pane: &Pane, primary: &[Vec<u8>], alternate: Option<&[Vec<u8>]>, modes: &[String]) {
    let mut bytes = Vec::new();
    let lines = |bytes: &mut Vec<u8>, lines: &[Vec<u8>]| {
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                bytes.extend_from_slice(b"\r\n");
            }
            bytes.extend_from_slice(line);
            bytes.extend_from_slice(b"\x1b[m");
        }
    };
    lines(&mut bytes, primary);
    if let Some(alternate) = alternate {
        bytes.extend_from_slice(b"\x1b[?1049h\x1b[H");
        lines(&mut bytes, alternate);
    }
    let m = |i| mode(modes, i);
    let rows = pane.term.lock().unwrap().rows() as u32;
    let (upper, lower) = (m(10), m(11));
    if modes.len() > 11 && (upper, lower) != (0, rows.saturating_sub(1)) && lower > upper {
        bytes.extend_from_slice(format!("\x1b[{};{}r", upper + 1, lower + 1).as_bytes());
    }
    for (i, set, reset) in [
        (3, "", "\x1b[?25l"),
        (4, "\x1b[?1h", ""),
        (5, "\x1b=", ""),
        (6, "\x1b[?1000h", ""),
        (7, "\x1b[?1002h", ""),
        (8, "\x1b[?1003h", ""),
        (9, "\x1b[?1006h", ""),
        (12, "\x1b[4h", ""),
        (13, "", "\x1b[?7l"),
    ] {
        if modes.len() > i {
            bytes.extend_from_slice(if m(i) == 1 { set } else { reset }.as_bytes());
        }
    }
    bytes.extend_from_slice(format!("\x1b[{};{}H", m(1) + 1, m(0) + 1).as_bytes());
    let mut term = pane.term.lock().unwrap();
    term.feed(&bytes);
    // Answers to what was replayed aren't wanted by anyone.
    term.take_responses();
    drop(term);
    pane.notify();
}

/// `text` as one word for tmux's command parser: single quotes, which
/// expand nothing, with any single quote in it put in double quotes.
/// Control characters go: a line break would end the command, and what
/// followed would run as another.
fn quote(text: &str) -> String {
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_start() {
        assert_eq!(find(b"abc\x1bP1000pdef", START), Some(3));
        assert_eq!(find(b"\x1b[m\x1bP1000p", START), Some(3));
        assert_eq!(find(b"\x1bP100", START), None);
        assert_eq!(partial_start(b"text\x1bP10"), 4);
        assert_eq!(partial_start(b"text\x1b"), 1);
        assert_eq!(partial_start(b"text"), 0);
        assert_eq!(partial_start(b"\x1bP1000p"), 0);
    }

    #[test]
    fn quoting() {
        assert_eq!(quote("my tab"), "'my tab'");
        assert_eq!(quote("it's"), "'it'\"'\"'s'");
        assert_eq!(quote("a\nkill-server\r"), "'akill-server'");
    }

    fn wait(what: &str, mut done: impl FnMut() -> bool) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !done() {
            assert!(
                std::time::Instant::now() < until,
                "timed out waiting for {what}"
            );
            thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Against a real tmux, on a server of its own: windows and panes
    /// arrive, typing reaches them, splits and closes go back to tmux,
    /// and detaching ends control mode.
    #[test]
    fn a_tmux_session() {
        if std::process::Command::new("tmux")
            .arg("-V")
            .output()
            .is_err()
        {
            eprintln!("tmux isn't installed: skipped");
            return;
        }
        let server = format!("mightty-test-{}", std::process::id());
        let mux = Mux::new(Arc::new(crate::Headless));
        let gateway = mux
            .spawn(SpawnOptions {
                command: Some(format!(
                    "unset TMUX; exec tmux -L {server} -f /dev/null -CC new-session -x 80 -y 24"
                )),
                cols: 80,
                rows: 24,
                ..Default::default()
            })
            .unwrap();
        let snapshot = || {
            mux.tmux(gateway.id)
                .map(|s| s.snapshot())
                .unwrap_or_default()
        };
        wait("a window", || {
            snapshot()
                .windows
                .first()
                .is_some_and(|w| !w.layout.panes().is_empty())
        });
        let session = mux.tmux(gateway.id).unwrap();
        let first = snapshot().windows[0].layout.panes()[0];
        let pane = mux.pane(first).unwrap();
        assert_eq!(pane.tmux_pane().map(|p| p.0), Some(gateway.id));
        pane.write(b"echo tmux-$((6*7))\r").unwrap();
        wait("the echo", || {
            pane.term.lock().unwrap().screen_text().contains("tmux-42")
        });

        session.resize(100, 30);
        wait("the new size", || {
            let s = snapshot();
            let w = &s.windows[0].layout;
            (w.cols(), w.rows()) == (100, 30)
        });
        assert_eq!(pane.term.lock().unwrap().cols(), 100);

        let (_, tmux_id) = pane.tmux_pane().unwrap();
        session.split(tmux_id, Axis::Row);
        wait("the split", || {
            snapshot().windows[0].layout.panes().len() == 2
        });
        let second = snapshot().windows[0].layout.panes()[1];
        assert!(matches!(
            snapshot().windows[0].layout,
            Layout::Split {
                axis: Axis::Row,
                ..
            }
        ));
        mux.close(second);
        wait("the close", || {
            snapshot().windows[0].layout.panes().len() == 1
        });

        session.new_window();
        wait("a second window", || snapshot().windows.len() == 2);
        session.rename_window(snapshot().windows[1].id, "it's mine");
        wait("the name", || snapshot().windows[1].name == "it's mine");

        session.detach();
        wait("the end", || mux.tmux(gateway.id).is_none());
        assert!(mux.pane(first).is_none());
        assert!(!pane.is_alive());
        let _ = std::process::Command::new("tmux")
            .args(["-L", &server, "kill-server"])
            .output();
        mux.close(gateway.id);
    }

    #[test]
    fn shells() {
        assert!(is_shell("zsh") && is_shell("-bash"));
        assert!(!is_shell("vim"));
    }
}
