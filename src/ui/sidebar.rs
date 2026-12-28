//! The sidebar: Inbox, Focus, Starred, Sent, All Mail, Trash and the user's labels. Label
//! names are untrusted text, so they are cleaned and cut like mail text.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::app::App;
use super::text::{cut, display_clean};
use crate::store::labels::{Category, Label, display_name};
use crate::store::threads::View;

/// Columns the sidebar takes, the dividing line included.
pub const COLUMNS: u16 = 20;
/// Narrower screens show the sidebar only while it has the keyboard.
pub const MIN_SCREEN: u16 = 60;

/// One line of the sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// `None`: a heading that only holds other labels and cannot be opened.
    pub view: Option<View>,
    pub text: String,
    pub depth: usize,
}

/// The fixed entries, then the labels, each under its parent.
pub fn entries(labels: &[Label]) -> Vec<Entry> {
    let fixed = [
        (View::Inbox(Some(Category::Primary)), "Inbox"),
        (View::Focus, "Focus"),
        (View::Starred, "Starred"),
        (View::Sent, "Sent"),
        (View::AllMail, "All Mail"),
        (View::Trash, "Trash"),
    ];
    let mut out: Vec<Entry> = fixed
        .into_iter()
        .map(|(view, text)| Entry {
            view: Some(view),
            text: text.into(),
            depth: 0,
        })
        .collect();
    let levels = |label: &Label| -> Vec<String> {
        if label.delimiter.is_empty() {
            vec![label.name.clone()]
        } else {
            label
                .name
                .split(&label.delimiter)
                .map(str::to_string)
                .collect()
        }
    };
    let mut sorted: Vec<&Label> = labels.iter().collect();
    sorted.sort_by_cached_key(|l| {
        let shown: Vec<String> = levels(l)
            .iter()
            .map(|s| display_name(s).to_lowercase())
            .collect();
        (shown, l.name.clone())
    });
    for label in sorted {
        let parts = levels(label);
        // How many of the levels above are labels themselves.
        let parents: Vec<usize> = (1..parts.len())
            .filter(|&n| {
                let above = parts[..n].join(&label.delimiter);
                labels.iter().any(|l| l.name == above)
            })
            .collect();
        let from = parents.last().copied().unwrap_or(0);
        out.push(Entry {
            view: label.selectable.then(|| View::Label(label.name.clone())),
            text: display_name(&parts[from..].join(&label.delimiter)),
            depth: parents.len(),
        });
    }
    out
}

/// Draws the sidebar into `area`. With `divider`, its last column is a line.
pub fn render(app: &App, area: Rect, buf: &mut Buffer, divider: bool) {
    let room = usize::from(area.width).saturating_sub(usize::from(divider));
    if divider {
        let dim = Style::new().add_modifier(Modifier::DIM);
        for y in area.y..area.y + area.height {
            buf.set_stringn(area.x + area.width - 1, y, "|", 1, dim);
        }
    }
    let shown = app
        .side_entries()
        .iter()
        .enumerate()
        .skip(app.side_top())
        .take(usize::from(area.height));
    for (y, (index, entry)) in (area.y..).zip(shown) {
        let current = match (&entry.view, app.view()) {
            (Some(View::Inbox(_)), View::Inbox(_)) => true,
            (Some(view), now) => view == now,
            (None, _) => false,
        };
        let style = if app.sidebar_focused() && index == app.cursor() {
            Style::new().bg(Color::Blue).fg(Color::White)
        } else if current {
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
        } else if entry.view.is_none() {
            Style::new().add_modifier(Modifier::DIM)
        } else {
            Style::default()
        };
        buf.set_style(Rect::new(area.x, y, room as u16, 1), style);
        let indent = 1 + 2 * entry.depth.min(5);
        let left = room.saturating_sub(indent);
        let text = cut(&display_clean(&entry.text), left);
        buf.set_stringn(area.x + indent as u16, y, text, left, style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(name: &str, selectable: bool) -> Label {
        Label {
            name: name.into(),
            delimiter: "/".into(),
            selectable,
        }
    }

    #[test]
    fn labels_sidebar_nests_children_under_parents_and_decodes_names() {
        let list = entries(&[
            label("Work/Old/2024", true),
            label("Work-archive", true),
            label("Work", false),
            label("Work/Old", true),
            label("Tom &- Jerry", true),
            label("Lone/Child", true),
        ]);
        let shown: Vec<(usize, &str, bool)> = list[6..]
            .iter()
            .map(|e| (e.depth, e.text.as_str(), e.view.is_some()))
            .collect();
        assert_eq!(
            shown,
            [
                (0, "Lone/Child", true),
                (0, "Tom & Jerry", true),
                (0, "Work", false),
                (1, "Old", true),
                (2, "2024", true),
                (0, "Work-archive", true),
            ]
        );
        assert_eq!(list[7].view, Some(View::Label("Tom &- Jerry".into())));
        assert_eq!(list[5].view, Some(View::Trash));
    }
}
