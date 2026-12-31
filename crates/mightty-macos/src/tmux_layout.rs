//! tmux's layouts as Mightty's splits. tmux sizes panes in cells with a
//! cell between them; Mightty's panes have padding and a thin divider, so
//! the splits are proportioned by the room each pane's cells need, and
//! tmux is asked for a size that leaves room for the padding.

use mightty_mux::tmux::{self, Layout};

use crate::split::{Axis, Node};

/// Sizes in points.
#[derive(Clone, Copy, Debug)]
pub struct Metrics {
    pub cell: (f64, f64),
    /// Each side of a pane, left and right, top and bottom.
    pub padding: (f64, f64),
    /// Between panes.
    pub gap: f64,
}

fn axis(a: tmux::Axis) -> Axis {
    match a {
        tmux::Axis::Row => Axis::Row,
        tmux::Axis::Column => Axis::Column,
    }
}

/// The split tree for `layout`.
pub fn tree<T: Copy>(layout: &Layout<T>, m: &Metrics) -> Node<T> {
    match layout {
        Layout::Pane { id, .. } => Node::Leaf(*id),
        Layout::Split { axis, parts, .. } => parts_tree(*axis, parts, m),
    }
}

/// Parts of a split, as a chain of two-part splits: the first part, then the rest.
fn parts_tree<T: Copy>(along: tmux::Axis, parts: &[Layout<T>], m: &Metrics) -> Node<T> {
    let [first, rest @ ..] = parts else {
        unreachable!("tmux's splits have parts");
    };
    if rest.is_empty() {
        return tree(first, m);
    }
    let a = extent(first, along, m);
    let b = rest.iter().map(|p| extent(p, along, m)).sum::<f64>() + (rest.len() - 1) as f64 * m.gap;
    Node::Split {
        axis: axis(along),
        ratio: if a + b > 0.0 { a / (a + b) } else { 0.5 },
        first: Box::new(tree(first, m)),
        second: Box::new(parts_tree(along, rest, m)),
    }
}

/// The points `layout` needs along `along`, its cells and padding.
fn extent<T: Copy>(layout: &Layout<T>, along: tmux::Axis, m: &Metrics) -> f64 {
    let (cell, pad) = match along {
        tmux::Axis::Row => (m.cell.0, m.padding.0),
        tmux::Axis::Column => (m.cell.1, m.padding.1),
    };
    match layout {
        Layout::Pane { cols, rows, .. } => {
            let cells = if along == tmux::Axis::Row {
                *cols
            } else {
                *rows
            };
            f64::from(cells) * cell + 2.0 * pad
        }
        Layout::Split { axis, parts, .. } if *axis == along => {
            parts.iter().map(|p| extent(p, along, m)).sum::<f64>()
                + (parts.len() - 1) as f64 * m.gap
        }
        Layout::Split { parts, .. } => parts
            .iter()
            .map(|p| extent(p, along, m))
            .fold(0.0, f64::max),
    }
}

/// The most borders between panes across `layout` along `along`.
fn borders<T: Copy>(layout: &Layout<T>, along: tmux::Axis) -> u16 {
    match layout {
        Layout::Pane { .. } => 0,
        Layout::Split { axis, parts, .. } if *axis == along => {
            parts.iter().map(|p| borders(p, along)).sum::<u16>() + (parts.len() as u16 - 1)
        }
        Layout::Split { parts, .. } => parts.iter().map(|p| borders(p, along)).max().unwrap_or(0),
    }
}

/// The size to ask tmux for, in cells, so that laid out as `layout` is,
/// its panes fit `width` by `height` points.
pub fn client_size<T: Copy>(
    layout: &Layout<T>,
    width: f64,
    height: f64,
    m: &Metrics,
) -> (u16, u16) {
    let fit = |size: f64, along: tmux::Axis, cell: f64, pad: f64| {
        let b = f64::from(borders(layout, along));
        // tmux spends a cell on each border; Mightty spends padding on
        // both sides of each pane and a gap.
        let cells = ((size - (b + 1.0) * 2.0 * pad - b * m.gap) / cell).floor() + b;
        cells.clamp(2.0, f64::from(u16::MAX)) as u16
    };
    (
        fit(width, tmux::Axis::Row, m.cell.0, m.padding.0),
        fit(height, tmux::Axis::Column, m.cell.1, m.padding.1),
    )
}

/// The pane along the far edge of a split's first part, nearest the
/// divider: which tmux resizes when the divider moves.
pub fn edge_pane<T: Copy>(node: &Node<T>, along: Axis) -> Option<T> {
    match node {
        Node::Leaf(t) => Some(*t),
        Node::Split {
            axis,
            first,
            second,
            ..
        } => {
            if *axis == along {
                edge_pane(second, along)
            } else {
                edge_pane(first, along)
            }
        }
    }
}

/// The part of `node` at `path` (see `split::Divider::path`).
pub fn at_path<'a, T>(node: &'a Node<T>, path: &[bool]) -> Option<&'a Node<T>> {
    match (node, path.split_first()) {
        (_, None) => Some(node),
        (Node::Split { first, second, .. }, Some((&side, rest))) => {
            at_path(if side { second } else { first }, rest)
        }
        (Node::Leaf(_), Some(_)) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: Metrics = Metrics {
        cell: (8.0, 16.0),
        padding: (4.0, 2.0),
        gap: 1.0,
    };

    fn pane(id: u32, cols: u16, rows: u16) -> Layout<u32> {
        Layout::Pane { id, cols, rows }
    }

    #[test]
    fn splits_are_proportioned_by_cells() {
        let layout = Layout::Split {
            axis: tmux::Axis::Row,
            cols: 81,
            rows: 24,
            parts: vec![pane(1, 40, 24), pane(2, 20, 24), pane(3, 19, 24)],
        };
        let Node::Split {
            axis: Axis::Row,
            ratio,
            second,
            ..
        } = tree(&layout, &M)
        else {
            panic!("not a split");
        };
        // 40 cells and padding against the other two and a gap.
        let a = 40.0 * 8.0 + 8.0;
        let b = (20.0 * 8.0 + 8.0) + (19.0 * 8.0 + 8.0) + 1.0;
        assert!((ratio - a / (a + b)).abs() < 1e-9);
        assert!(matches!(
            *second,
            Node::Split {
                axis: Axis::Row,
                ..
            }
        ));
        assert_eq!(tree(&pane(7, 80, 24), &M).leaves(), vec![7]);
    }

    #[test]
    fn the_size_asked_for_leaves_room_for_padding() {
        let one = pane(1, 80, 24);
        // 648 points: 80 cells and padding exactly.
        assert_eq!(client_size(&one, 648.0, 388.0, &M), (80, 24));
        let two = Layout::Split {
            axis: tmux::Axis::Row,
            cols: 80,
            rows: 24,
            parts: vec![pane(1, 40, 24), pane(2, 39, 24)],
        };
        // Two panes' padding and a gap where tmux has a cell: a cell fewer.
        let (cols, rows) = client_size(&two, 648.0, 388.0, &M);
        assert_eq!((cols, rows), (79, 24));
        // What tmux would give each then fits the splits made for it.
        let fits = |cells: u16| f64::from(cells) * 8.0 + 8.0;
        assert!(fits(39) + 1.0 + fits(39) <= 648.0);
    }

    #[test]
    fn edge_panes() {
        let node = Node::Split {
            axis: Axis::Row,
            ratio: 0.5,
            first: Box::new(Node::Split {
                axis: Axis::Row,
                ratio: 0.5,
                first: Box::new(Node::Leaf(1)),
                second: Box::new(Node::Leaf(2)),
            }),
            second: Box::new(Node::Leaf(3)),
        };
        let Node::Split { first, .. } = &node else {
            unreachable!()
        };
        assert_eq!(edge_pane(first, Axis::Row), Some(2));
        assert_eq!(edge_pane(first, Axis::Column), Some(1));
    }
}
