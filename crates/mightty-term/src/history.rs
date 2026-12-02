//! Scrollback: rows that have left the top of the primary screen.
//!
//! A row scrolls off as it was on screen, a full row of 8-byte cells, so
//! that under a stream of output its allocation can be reused once history
//! is full (a packed row has none to give back, so the first pass over
//! them allocates a row a line). When output pauses, the rows that came since are packed: runs
//! of cells sharing a style become the style once and the run's text as
//! UTF-8, and blank cells at the end are left out. A line of plain text
//! takes about a byte a character, against 8 bytes a cell across the full
//! width before. Packed rows are unpacked when read, which is cheap enough
//! to do for every row drawn.

use crate::cell::{Cell, Row, StyleId};
use std::borrow::Cow;
use std::collections::VecDeque;

#[derive(Clone, Debug)]
enum Line {
    Row(Row),
    Packed(Box<[u8]>),
}

/// Scrollback, oldest row first.
#[derive(Debug, Default)]
pub struct History {
    lines: VecDeque<Line>,
}

impl History {
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Row `k`, oldest first.
    pub fn get(&self, k: usize) -> Option<Cow<'_, Row>> {
        self.lines.get(k).map(Line::row)
    }

    /// Rows `from..`, oldest first.
    pub fn iter_from(
        &self,
        from: usize,
    ) -> impl DoubleEndedIterator<Item = Cow<'_, Row>> + ExactSizeIterator {
        self.lines.range(from.min(self.len())..).map(Line::row)
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = Cow<'_, Row>> + ExactSizeIterator {
        self.iter_from(0)
    }

    /// Rows kept packed.
    pub fn packed(&self) -> usize {
        self.lines
            .iter()
            .filter(|l| matches!(l, Line::Packed(_)))
            .count()
    }

    /// Bytes the rows hold on the heap, used or not.
    pub fn heap_bytes(&self) -> usize {
        self.lines
            .iter()
            .map(|line| match line {
                Line::Row(row) => row.cells.capacity() * size_of::<Cell>(),
                Line::Packed(bytes) => bytes.len(),
            })
            .sum::<usize>()
            + self.lines.capacity() * size_of::<Line>()
    }

    pub(crate) fn push_back(&mut self, row: Row) {
        self.lines.push_back(Line::Row(row));
    }

    /// Drops the oldest row, giving it back if it wasn't packed, so its
    /// allocation can be reused.
    pub(crate) fn pop_front(&mut self) -> Option<Row> {
        match self.lines.pop_front()? {
            Line::Row(row) => Some(row),
            Line::Packed(_) => None,
        }
    }

    /// Drops the oldest rows past `limit`.
    pub(crate) fn truncate_front(&mut self, limit: usize) {
        let excess = self.len().saturating_sub(limit);
        self.lines.drain(..excess);
    }

    pub(crate) fn clear(&mut self) {
        self.lines.clear();
        self.lines.shrink_to_fit();
    }

    /// Packs rows `from..`.
    pub(crate) fn pack(&mut self, from: usize) {
        let from = from.min(self.len());
        for line in self.lines.range_mut(from..) {
            if let Line::Row(row) = line {
                *line = Line::Packed(pack(row));
            }
        }
    }

    /// Calls `f` with every cell, without unpacking rows: for scans of the
    /// styles and clusters in use.
    pub(crate) fn for_each_cell(&self, mut f: impl FnMut(Cell)) {
        for line in &self.lines {
            match line {
                Line::Row(row) => row.cells.iter().for_each(|&c| f(c)),
                Line::Packed(bytes) => {
                    for run in Runs::new(bytes) {
                        for c in run.text.chars() {
                            f(Cell::from_packed(run.cell.packed(), c));
                        }
                    }
                }
            }
        }
    }

    /// Gives every cell the style `f` maps its own to, in place.
    pub(crate) fn restyle(&mut self, mut f: impl FnMut(StyleId) -> StyleId) {
        for line in &mut self.lines {
            match line {
                Line::Row(row) => {
                    for cell in &mut row.cells {
                        cell.set_style(f(cell.style()));
                    }
                }
                Line::Packed(bytes) => {
                    let mut at = header_len(bytes);
                    while at < bytes.len() {
                        let mut cell = Cell::from_packed(read_u32(bytes, at), ' ');
                        cell.set_style(f(cell.style()));
                        bytes[at..at + 4].copy_from_slice(&cell.packed().to_le_bytes());
                        let (len, n) = read_varint(bytes, at + 4);
                        at += 4 + n + len;
                    }
                }
            }
        }
    }
}

impl Line {
    fn row(&self) -> Cow<'_, Row> {
        match self {
            Line::Row(row) => Cow::Borrowed(row),
            Line::Packed(bytes) => Cow::Owned(unpack(bytes)),
        }
    }
}

// A packed row: the number of cells and whether it wrapped, then runs to
// the last cell that isn't blank. A run is the cells' shared style and
// layout bits (4 bytes, so they can be renumbered in place), the length of
// its text, and the text, a character a cell.

fn pack(row: &Row) -> Box<[u8]> {
    let end = row
        .cells
        .iter()
        .rposition(|&c| c != Cell::BLANK)
        .map_or(0, |i| i + 1);
    let mut out = Vec::with_capacity(end + 8);
    write_varint(&mut out, row.cells.len());
    out.push(row.wrapped as u8);
    let mut cells = &row.cells[..end];
    let mut text = String::new();
    while let Some(first) = cells.first() {
        let n = cells
            .iter()
            .position(|c| c.packed() != first.packed())
            .unwrap_or(cells.len());
        text.clear();
        text.extend(cells[..n].iter().map(|c| c.c));
        out.extend_from_slice(&first.packed().to_le_bytes());
        write_varint(&mut out, text.len());
        out.extend_from_slice(text.as_bytes());
        cells = &cells[n..];
    }
    out.into_boxed_slice()
}

fn unpack(bytes: &[u8]) -> Row {
    let (len, _) = read_varint(bytes, 0);
    let mut cells = Vec::with_capacity(len);
    for run in Runs::new(bytes) {
        cells.extend(
            run.text
                .chars()
                .map(|c| Cell::from_packed(run.cell.packed(), c)),
        );
    }
    cells.resize(len, Cell::BLANK);
    Row {
        cells,
        wrapped: bytes[header_len(bytes) - 1] != 0,
    }
}

fn header_len(bytes: &[u8]) -> usize {
    read_varint(bytes, 0).1 + 1
}

struct Run<'a> {
    /// The run's style and layout, with its first character.
    cell: Cell,
    text: &'a str,
}

struct Runs<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Runs<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            at: header_len(bytes),
        }
    }
}

impl<'a> Iterator for Runs<'a> {
    type Item = Run<'a>;

    fn next(&mut self) -> Option<Run<'a>> {
        if self.at >= self.bytes.len() {
            return None;
        }
        let packed = read_u32(self.bytes, self.at);
        let (len, n) = read_varint(self.bytes, self.at + 4);
        let start = self.at + 4 + n;
        self.at = start + len;
        // Written from a `String` by `pack`, so it's UTF-8.
        let text = std::str::from_utf8(&self.bytes[start..self.at]).unwrap_or_default();
        Some(Run {
            cell: Cell::from_packed(packed, text.chars().next().unwrap_or(' ')),
            text,
        })
    }
}

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn write_varint(out: &mut Vec<u8>, mut n: usize) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// The number at `at`, and how many bytes it took.
fn read_varint(bytes: &[u8], at: usize) -> (usize, usize) {
    let (mut n, mut shift, mut i) = (0, 0, at);
    while let Some(&b) = bytes.get(i) {
        n |= ((b & 0x7f) as usize) << shift;
        i += 1;
        if b < 0x80 {
            break;
        }
        shift += 7;
    }
    (n, i - at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cell::Flags;

    fn row(cells: Vec<Cell>, wrapped: bool) -> Row {
        Row { cells, wrapped }
    }

    #[test]
    fn rows_come_back_as_they_went() {
        let s1 = StyleId(1);
        let s7 = StyleId(70_000);
        let rows = [
            row(vec![], false),
            row(vec![Cell::BLANK; 80], true),
            row(
                "héllo wörld"
                    .chars()
                    .map(|c| Cell::new(c, s1, Flags::empty()))
                    .chain([Cell::BLANK; 60])
                    .collect(),
                false,
            ),
            row(
                vec![
                    Cell::new('中', s7, Flags::WIDE),
                    Cell::new(' ', s7, Flags::WIDE_SPACER),
                    Cell::new('\0', StyleId::DEFAULT, Flags::empty()),
                    Cell::new('\u{F0000}', s1, Flags::GRAPHEME),
                    Cell::new(' ', s1, Flags::empty()),
                ],
                true,
            ),
            row(vec![Cell::new('x', s1, Flags::empty()); 300], false),
        ];
        for row in rows {
            let packed = pack(&row);
            assert_eq!(unpack(&packed), row);
        }
    }

    #[test]
    fn plain_text_packs_to_about_a_byte_a_character() {
        let mut cells: Vec<Cell> = "cargo build --release"
            .chars()
            .map(|c| Cell::new(c, StyleId::DEFAULT, Flags::empty()))
            .collect();
        cells.resize(200, Cell::BLANK);
        assert!(pack(&row(cells, false)).len() < 32);
    }

    #[test]
    fn styles_are_renumbered_in_place() {
        let mut h = History::default();
        let cells = vec![
            Cell::new('a', StyleId(3), Flags::empty()),
            Cell::new('中', StyleId(5), Flags::WIDE),
            Cell::new(' ', StyleId(5), Flags::WIDE_SPACER),
        ];
        h.push_back(row(cells.clone(), false));
        h.push_back(row(cells, true));
        h.pack(1);
        assert_eq!(h.packed(), 1);
        h.restyle(|s| StyleId(s.0 + 10));
        for r in h.iter() {
            let styles: Vec<u32> = r.cells.iter().map(|c| c.style().0).collect();
            assert_eq!(styles, [13, 15, 15]);
            assert_eq!(r.cells[1].c, '中');
            assert!(r.cells[2].flags().contains(Flags::WIDE_SPACER));
        }
        let mut seen = Vec::new();
        h.for_each_cell(|c| seen.push((c.c, c.style().0)));
        assert_eq!(seen.len(), 6);
        assert_eq!(&seen[3..], [('a', 13), ('中', 15), (' ', 15)]);
    }
}
