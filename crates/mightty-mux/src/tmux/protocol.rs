//! What tmux says in control mode: lines, each a notification (`%output`,
//! `%layout-change`, ...) or part of a command's reply, which comes
//! between `%begin` and `%end` (or `%error`).

/// How control mode starts: DCS 1000 p, then lines until ST.
pub(crate) const START: &[u8] = b"\x1bP1000p";
/// How it ends, after `%exit`.
const END: &[u8] = b"\x1b\\";
/// Longer lines than this are dropped: no reply or notification is
/// close, and a stream that never ends a line can't eat memory.
const MAX_LINE: usize = 16 << 20;
/// tmux's first line, `%begin` and three numbers, is no longer than this.
const MAX_FIRST_LINE: usize = 64;
/// A reply's lines past this many bytes are dropped and it counts as
/// failed. A pane's history, escapes and all, is well under it.
const MAX_REPLY: usize = 64 << 20;
/// What a layout may hold. Each pane is a terminal of the size tmux
/// gives, so a stream that isn't really tmux mustn't ask for any size or number.
const MAX_SIZE: u16 = 2000;
const MAX_PANES: usize = 128;
const MAX_DEPTH: u32 = 32;

/// Which way a split divides its space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    /// Side by side, the first part on the left.
    Row,
    /// Stacked, the first part on top.
    Column,
}

/// How a tmux window's panes share it, from a layout string. Sizes are in
/// cells, without the one-cell borders tmux draws between panes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Layout<P = u32> {
    Pane {
        id: P,
        cols: u16,
        rows: u16,
    },
    Split {
        axis: Axis,
        cols: u16,
        rows: u16,
        parts: Vec<Layout<P>>,
    },
}

impl<P: Copy> Layout<P> {
    pub fn cols(&self) -> u16 {
        match self {
            Layout::Pane { cols, .. } | Layout::Split { cols, .. } => *cols,
        }
    }

    pub fn rows(&self) -> u16 {
        match self {
            Layout::Pane { rows, .. } | Layout::Split { rows, .. } => *rows,
        }
    }

    /// The panes, left to right and top to bottom.
    pub fn panes(&self) -> Vec<P> {
        let mut out = Vec::new();
        self.collect(&mut out);
        out
    }

    fn collect(&self, out: &mut Vec<P>) {
        match self {
            Layout::Pane { id, .. } => out.push(*id),
            Layout::Split { parts, .. } => parts.iter().for_each(|p| p.collect(out)),
        }
    }

    /// Each pane's size.
    pub fn sizes(&self) -> Vec<(P, u16, u16)> {
        let mut out = Vec::new();
        self.collect_sizes(&mut out);
        out
    }

    fn collect_sizes(&self, out: &mut Vec<(P, u16, u16)>) {
        match self {
            Layout::Pane { id, cols, rows } => out.push((*id, *cols, *rows)),
            Layout::Split { parts, .. } => parts.iter().for_each(|p| p.collect_sizes(out)),
        }
    }

    /// The same layout with each pane's id mapped, or `None` if one maps to nothing.
    pub fn map<Q>(&self, f: &mut impl FnMut(P) -> Option<Q>) -> Option<Layout<Q>> {
        Some(match self {
            Layout::Pane { id, cols, rows } => Layout::Pane {
                id: f(*id)?,
                cols: *cols,
                rows: *rows,
            },
            Layout::Split {
                axis,
                cols,
                rows,
                parts,
            } => Layout::Split {
                axis: *axis,
                cols: *cols,
                rows: *rows,
                parts: parts.iter().map(|p| p.map(f)).collect::<Option<_>>()?,
            },
        })
    }
}

/// What a reply's line takes in memory, its own bookkeeping included.
fn line_cost(line: &Vec<u8>) -> usize {
    line.capacity() + std::mem::size_of::<Vec<u8>>()
}

/// Parses a layout as tmux gives it: `b25d,80x24,0,0{40x24,0,0,1,39x24,41,0,2}`.
pub fn parse_layout(text: &str) -> Option<Layout> {
    // Past the checksum.
    let (_, body) = text.split_once(',')?;
    let mut at = body.as_bytes();
    let layout = node(&mut at, 0, &mut 0)?;
    at.is_empty().then_some(layout)
}

fn node(at: &mut &[u8], depth: u32, panes: &mut usize) -> Option<Layout> {
    if depth > MAX_DEPTH {
        return None;
    }
    let cols = number(at).filter(|n| (1..=MAX_SIZE).contains(n))?;
    eat(at, b'x')?;
    let rows = number(at).filter(|n| (1..=MAX_SIZE).contains(n))?;
    eat(at, b',')?;
    number::<u32>(at)?; // x
    eat(at, b',')?;
    number::<u32>(at)?; // y
    let (axis, close) = match at.first() {
        Some(b'{') => (Axis::Row, b'}'),
        Some(b'[') => (Axis::Column, b']'),
        Some(b',') => {
            *at = &at[1..];
            let id = number(at)?;
            *panes += 1;
            return (*panes <= MAX_PANES).then_some(Layout::Pane { id, cols, rows });
        }
        _ => return None,
    };
    *at = &at[1..];
    let mut parts = vec![node(at, depth + 1, panes)?];
    while at.first() == Some(&b',') {
        *at = &at[1..];
        parts.push(node(at, depth + 1, panes)?);
    }
    // Parts fit in what they divide.
    if parts.iter().any(|p| p.cols() > cols || p.rows() > rows) {
        return None;
    }
    eat(at, close)?;
    Some(Layout::Split {
        axis,
        cols,
        rows,
        parts,
    })
}

fn number<T: std::str::FromStr>(at: &mut &[u8]) -> Option<T> {
    let end = at
        .iter()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(at.len());
    let (digits, rest) = at.split_at(end);
    let n = std::str::from_utf8(digits).ok()?.parse().ok()?;
    *at = rest;
    Some(n)
}

fn eat(at: &mut &[u8], byte: u8) -> Option<()> {
    (at.first() == Some(&byte)).then(|| *at = &at[1..])
}

/// `%output` data with tmux's escapes undone: `\` and three octal digits.
pub fn unescape(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        let octal = data
            .get(i + 1..i + 4)
            .filter(|d| data[i] == b'\\' && d.iter().all(|b| (b'0'..=b'7').contains(b)));
        match octal {
            Some(d) => {
                out.push((d[0] - b'0') << 6 | (d[1] - b'0') << 3 | (d[2] - b'0'));
                i += 4;
            }
            None => {
                out.push(data[i]);
                i += 1;
            }
        }
    }
    out
}

/// `@3`, `%5` or `$0`: the number.
pub fn id(word: &str, sigil: char) -> Option<u32> {
    word.strip_prefix(sigil)?.parse().ok()
}

/// A notification: a line outside any reply.
#[derive(Debug, PartialEq, Eq)]
pub enum Notice {
    /// Output from a pane, unescaped.
    Output {
        pane: u32,
        data: Vec<u8>,
    },
    LayoutChange {
        window: u32,
        layout: Layout,
    },
    WindowAdd(u32),
    /// The window was closed, in this session or (unlinked) another.
    WindowClose(u32),
    WindowRenamed {
        window: u32,
        name: String,
    },
    /// The window's active pane.
    WindowPaneChanged {
        window: u32,
        pane: u32,
    },
    /// The client is attached to another session (or the first).
    SessionChanged {
        name: String,
    },
    SessionRenamed {
        name: String,
    },
    /// The session's current window.
    SessionWindowChanged {
        window: u32,
    },
    /// A subscription's value changed, for a pane.
    Subscription {
        name: String,
        pane: u32,
        value: String,
    },
    /// tmux is ending control mode, and why, if it says.
    Exit(Option<String>),
    /// Anything else (`%sessions-changed`, `%client-session-changed`, ...).
    Other,
}

pub fn notice(line: &[u8]) -> Notice {
    // `%output` data is any bytes; everything else is text.
    if let Some(rest) = line.strip_prefix(b"%output ") {
        let space = rest.iter().position(|&b| b == b' ').unwrap_or(rest.len());
        let pane = std::str::from_utf8(&rest[..space])
            .ok()
            .and_then(|p| id(p, '%'));
        return match pane {
            Some(pane) => Notice::Output {
                pane,
                data: unescape(rest.get(space + 1..).unwrap_or_default()),
            },
            None => Notice::Other,
        };
    }
    let text = String::from_utf8_lossy(line);
    let mut words = text.splitn(2, ' ');
    let kind = words.next().unwrap_or_default();
    let rest = words.next().unwrap_or_default();
    let (first, after) = rest.split_once(' ').unwrap_or((rest, ""));
    let window = id(first, '@');
    match (kind, window) {
        ("%layout-change", Some(window)) => {
            let layout = after.split(' ').next().and_then(parse_layout);
            layout.map_or(Notice::Other, |layout| Notice::LayoutChange {
                window,
                layout,
            })
        }
        ("%window-add", Some(w)) => Notice::WindowAdd(w),
        ("%window-close" | "%unlinked-window-close", Some(w)) => Notice::WindowClose(w),
        ("%window-renamed", Some(window)) => Notice::WindowRenamed {
            window,
            name: after.to_owned(),
        },
        ("%window-pane-changed", Some(window)) => match id(after, '%') {
            Some(pane) => Notice::WindowPaneChanged { window, pane },
            None => Notice::Other,
        },
        ("%session-window-changed", _) => match id(after, '@') {
            Some(window) => Notice::SessionWindowChanged { window },
            None => Notice::Other,
        },
        ("%session-changed", _) => Notice::SessionChanged {
            name: after.to_owned(),
        },
        ("%session-renamed", _) => Notice::SessionRenamed {
            // `$1 name` from tmux 3.2; the name alone before.
            name: if first.starts_with('$') { after } else { rest }.to_owned(),
        },
        ("%subscription-changed", _) => subscription(rest),
        ("%exit", _) => Notice::Exit((!rest.is_empty()).then(|| rest.to_owned())),
        _ => Notice::Other,
    }
}

/// `name $session @window index %pane ... : value`; `-` where there's none.
fn subscription(rest: &str) -> Notice {
    let Some((head, value)) = rest.split_once(" : ") else {
        return Notice::Other;
    };
    let words: Vec<&str> = head.split(' ').collect();
    match (words.first(), words.get(4).and_then(|p| id(p, '%'))) {
        (Some(name), Some(pane)) => Notice::Subscription {
            name: (*name).to_owned(),
            pane,
            value: value.to_owned(),
        },
        _ => Notice::Other,
    }
}

/// What the stream held, in order.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// The reply to a command this client sent, its lines, and whether it
    /// succeeded (`%end`) or not (`%error`).
    Reply {
        ok: bool,
        lines: Vec<Vec<u8>>,
    },
    /// The reply to the command tmux was started with (`new`, `attach`):
    /// whether it worked, and if not, why.
    Attached {
        ok: bool,
        lines: Vec<Vec<u8>>,
    },
    Notice(Notice),
    /// Control mode ended. The bytes after it are the terminal's again.
    End(Vec<u8>),
    /// What followed the start wasn't tmux: the bytes go to the terminal
    /// as they are.
    NotTmux(Vec<u8>),
}

/// Splits control mode's stream into events.
#[derive(Default)]
pub struct Stream {
    line: Vec<u8>,
    /// Inside a reply: whether it's to this client's command, what its
    /// `%begin` said (its `%end` says the same), and its lines.
    reply: Option<(bool, Vec<u8>, Vec<Vec<u8>>)>,
    /// The open reply's size so far, and whether lines were dropped.
    reply_bytes: usize,
    overflowed: bool,
    /// The first line has been seen, and was tmux's.
    verified: bool,
    ended: bool,
    /// Every byte so far, until verified, to give back if it isn't tmux.
    seen: Vec<u8>,
    /// The reply open is the first: to the command tmux was started with.
    first: bool,
}

impl Stream {
    pub fn feed(&mut self, bytes: &[u8], out: &mut Vec<Event>) {
        if self.ended {
            return;
        }
        if !self.verified {
            self.seen.extend_from_slice(bytes);
        }
        let mut rest = bytes;
        while let Some(i) = rest.iter().position(|&b| b == b'\n') {
            let (line, after) = rest.split_at(i);
            rest = &after[1..];
            if self.line.len() + line.len() <= MAX_LINE {
                self.line.extend_from_slice(line);
            }
            let mut line = std::mem::take(&mut self.line);
            // ST, and what follows it on its line, is the terminal's as it came.
            let ends = self.verified && line.starts_with(END);
            if line.last() == Some(&b'\r') && !ends {
                line.pop();
            }
            if let Some(after) = self.line_done(line, out) {
                // The terminal's again: what's left of this line and the rest.
                let mut tail = after;
                tail.push(b'\n');
                tail.extend_from_slice(rest);
                out.push(Event::End(tail));
                self.ended = true;
                return;
            }
            if self.ended {
                return;
            }
        }
        if self.line.len() + rest.len() <= MAX_LINE {
            self.line.extend_from_slice(rest);
        }
        // tmux's first line is short: a long one that doesn't end isn't it.
        if !self.verified && self.line.len() > MAX_FIRST_LINE {
            out.push(Event::NotTmux(std::mem::take(&mut self.seen)));
            self.ended = true;
            return;
        }
        // ST ends it without a newline after.
        if self.line.starts_with(END) && self.verified {
            let tail = self.line.split_off(END.len());
            self.line.clear();
            out.push(Event::End(tail));
            self.ended = true;
        }
    }

    /// Handles a whole line. Returns what follows ST if it ended control mode.
    fn line_done(&mut self, line: Vec<u8>, out: &mut Vec<Event>) -> Option<Vec<u8>> {
        if let Some(after) = line.strip_prefix(END).filter(|_| self.verified) {
            return Some(after.to_vec());
        }
        if !self.verified {
            if !line.starts_with(b"%begin ") {
                out.push(Event::NotTmux(std::mem::take(&mut self.seen)));
                self.ended = true;
                return None;
            }
            self.verified = true;
            self.seen = Vec::new();
            self.first = true;
        }
        if let Some((ours, guard, lines)) = &mut self.reply {
            // Only the end with the begin's numbers: a reply's lines can
            // be anything a pane printed, `%end` included.
            let closes = |prefix: &[u8]| line.strip_prefix(prefix) == Some(&guard[..]);
            let end = closes(b"%end ");
            if end || closes(b"%error ") {
                let overflowed = std::mem::take(&mut self.overflowed);
                let end = end && !overflowed;
                self.reply_bytes = 0;
                if std::mem::take(&mut self.first) {
                    out.push(Event::Attached {
                        ok: end,
                        lines: std::mem::take(lines),
                    });
                } else if *ours {
                    out.push(Event::Reply {
                        ok: end,
                        lines: std::mem::take(lines),
                    });
                }
                self.reply = None;
            } else if self.reply_bytes + line_cost(&line) <= MAX_REPLY {
                self.reply_bytes += line_cost(&line);
                lines.push(line);
            } else {
                self.overflowed = true;
            }
            return None;
        }
        if let Some(rest) = line.strip_prefix(b"%begin ") {
            // `%begin time number flags`: flag 1 is a command from this client.
            let flags = rest.rsplit(|&b| b == b' ').next().unwrap_or_default();
            let ours = std::str::from_utf8(flags)
                .ok()
                .and_then(|f| f.parse::<u32>().ok())
                .is_some_and(|f| f & 1 != 0);
            self.reply = Some((ours, rest.to_vec(), Vec::new()));
            return None;
        }
        if !line.is_empty() {
            out.push(Event::Notice(notice(&line)));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts() {
        let two = parse_layout("8205,80x24,0,0{40x24,0,0,0,39x24,41,0,1}").unwrap();
        assert_eq!(
            two,
            Layout::Split {
                axis: Axis::Row,
                cols: 80,
                rows: 24,
                parts: vec![
                    Layout::Pane {
                        id: 0,
                        cols: 40,
                        rows: 24
                    },
                    Layout::Pane {
                        id: 1,
                        cols: 39,
                        rows: 24
                    },
                ],
            }
        );
        let nested =
            parse_layout("aa33,80x24,0,0[80x12,0,0,3,80x11,0,13{40x11,0,13,4,39x11,41,13,5}]")
                .unwrap();
        assert_eq!(nested.panes(), vec![3, 4, 5]);
        assert_eq!(nested.sizes()[2], (5, 39, 11));
        assert_eq!(
            parse_layout("b25f,80x24,0,0,7").unwrap(),
            Layout::Pane {
                id: 7,
                cols: 80,
                rows: 24
            }
        );
        assert_eq!(parse_layout("b25f,80x24,0,0{"), None);
        assert_eq!(parse_layout("80x24"), None);
    }

    #[test]
    fn output_is_unescaped() {
        assert_eq!(unescape(b"echo hi\\015\\012"), b"echo hi\r\n");
        assert_eq!(unescape(b"\\033[1m\\134x\\9"), b"\x1b[1m\\x\\9");
        assert_eq!(
            notice(b"%output %12 a\\033b"),
            Notice::Output {
                pane: 12,
                data: b"a\x1bb".to_vec()
            }
        );
    }

    #[test]
    fn notices() {
        assert_eq!(notice(b"%window-add @3"), Notice::WindowAdd(3));
        assert_eq!(notice(b"%unlinked-window-close @3"), Notice::WindowClose(3));
        assert_eq!(
            notice(b"%window-renamed @0 my name"),
            Notice::WindowRenamed {
                window: 0,
                name: "my name".into()
            }
        );
        assert_eq!(
            notice(b"%window-pane-changed @0 %1"),
            Notice::WindowPaneChanged { window: 0, pane: 1 }
        );
        assert_eq!(
            notice(b"%session-changed $0 work"),
            Notice::SessionChanged {
                name: "work".into()
            }
        );
        assert_eq!(
            notice(b"%session-window-changed $0 @2"),
            Notice::SessionWindowChanged { window: 2 }
        );
        assert_eq!(
            notice(b"%subscription-changed cmd $0 @1 0 %4 : vim"),
            Notice::Subscription {
                name: "cmd".into(),
                pane: 4,
                value: "vim".into()
            }
        );
        assert_eq!(notice(b"%exit"), Notice::Exit(None));
        assert_eq!(
            notice(b"%exit server exited"),
            Notice::Exit(Some("server exited".into()))
        );
        assert!(matches!(
            notice(b"%layout-change @0 8205,80x24,0,0,1 8205,80x24,0,0,1 *"),
            Notice::LayoutChange { window: 0, .. }
        ));
        assert_eq!(notice(b"%sessions-changed"), Notice::Other);
    }

    fn events(chunks: &[&[u8]]) -> Vec<Event> {
        let mut stream = Stream::default();
        let mut out = Vec::new();
        for chunk in chunks {
            stream.feed(chunk, &mut out);
        }
        out
    }

    #[test]
    fn replies_and_notices() {
        // As tmux 3.8 sent it, split at awkward places.
        let out = events(&[
            b"%begin 1798736157 313 0\n%end 1798736157 313 0\n%sessions-changed\n%session-ch",
            b"anged $0 0\n%begin 1798736158 317 1\n@0 8205,80x24,0,0,0 zsh\n%end 1798736158 317 1\n",
            b"%begin 1 318 1\nno such window\n%error 1 318 1\n%output %0 hi\\015\\012\n",
        ]);
        assert_eq!(
            out,
            vec![
                Event::Attached {
                    ok: true,
                    lines: vec![]
                },
                Event::Notice(Notice::Other),
                Event::Notice(Notice::SessionChanged { name: "0".into() }),
                Event::Reply {
                    ok: true,
                    lines: vec![b"@0 8205,80x24,0,0,0 zsh".to_vec()]
                },
                Event::Reply {
                    ok: false,
                    lines: vec![b"no such window".to_vec()]
                },
                Event::Notice(Notice::Output {
                    pane: 0,
                    data: b"hi\r\n".to_vec()
                }),
            ]
        );
    }

    #[test]
    fn layouts_are_bounded() {
        assert!(parse_layout("x,80x24,0,0,1").is_some());
        assert!(parse_layout("x,0x24,0,0,1").is_none());
        assert!(parse_layout("x,60000x24,0,0,1").is_none());
        let deep = format!("x,{}80x24,0,0,1{}", "80x24,0,0{".repeat(40), "}".repeat(40));
        assert!(parse_layout(&deep).is_none());
        // A part bigger than what it divides.
        assert!(parse_layout("x,80x24,0,0{2000x24,0,0,1,39x24,41,0,2}").is_none());
        assert!(parse_layout("x,80x24,0,0{40x24,0,0,1,39x24,41,0,2}").is_some());
        let many: Vec<String> = (0..200).map(|i| format!("1x1,0,0,{i}")).collect();
        assert!(parse_layout(&format!("x,80x24,0,0{{{}}}", many.join(","))).is_none());
    }

    #[test]
    fn attaching_fails() {
        // `tmux -CC attach` with no session to attach to, as tmux 3.8 sent it.
        let out = events(&[
            b"%begin 1798744988 312 0\r\nno sessions\r\n%error 1798744988 312 0\r\n%exit\r\n\x1b\\",
        ]);
        assert_eq!(
            out,
            vec![
                Event::Attached {
                    ok: false,
                    lines: vec![b"no sessions".to_vec()]
                },
                Event::Notice(Notice::Exit(None)),
                Event::End(vec![]),
            ]
        );
    }

    #[test]
    fn an_overflow_fails_only_its_own_reply() {
        let mut stream = Stream::default();
        let mut out = Vec::new();
        stream.feed(b"%begin 1 1 0\n%end 1 1 0\n%begin 2 2 1\n", &mut out);
        stream.overflowed = true;
        stream.feed(b"%error 2 2 1\n%begin 3 3 1\nok\n%end 3 3 1\n", &mut out);
        assert_eq!(
            out[1..],
            [
                Event::Reply {
                    ok: false,
                    lines: vec![]
                },
                Event::Reply {
                    ok: true,
                    lines: vec![b"ok".to_vec()]
                },
            ]
        );
    }

    #[test]
    fn a_reply_ends_only_at_its_own_end() {
        // A pane's contents, read with capture-pane, that look like tmux.
        let out = events(&[
            b"%begin 1 1 0\n%end 1 1 0\n%begin 5 9 1\n%end 1 1 1\n%output %0 fake\n%end 5 9 1\n",
        ]);
        assert_eq!(
            out[1..],
            [Event::Reply {
                ok: true,
                lines: vec![b"%end 1 1 1".to_vec(), b"%output %0 fake".to_vec()]
            }]
        );
    }

    #[test]
    fn ends_and_gives_back_the_rest() {
        let out = events(&[b"%begin 1 1 0\n%end 1 1 0\n%exit\n\x1b\\$ prompt"]);
        assert_eq!(out[1], Event::Notice(Notice::Exit(None)));
        assert_eq!(out[2], Event::End(b"$ prompt".to_vec()));
        let out = events(&[b"%begin 1 1 0\r\n%end 1 1 0\r\n%exit\r\n\x1b\\\r\nnext\n"]);
        assert_eq!(out.last(), Some(&Event::End(b"\r\nnext\n".to_vec())));
    }

    #[test]
    fn not_tmux() {
        // Something printed the start without being tmux.
        let out = events(&[b"hello\nworld"]);
        assert_eq!(out, vec![Event::NotTmux(b"hello\nworld".to_vec())]);
    }
}
