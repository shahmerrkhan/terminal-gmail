//! The line of inbox tabs. Only tabs that have mail are on it.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::text::{cut, width};
use crate::store::labels::Category;

fn short(category: Category) -> &'static str {
    match category {
        Category::Primary => "Prim",
        Category::Promotions => "Promo",
        Category::Social => "Soc",
        Category::Updates => "Upd",
        Category::Forums => "Forum",
    }
}

/// Where each tab goes on a line of `columns`: the tab, its first column and
/// its text. Narrow lines get short names, and then drop tabs from the left
/// until the current one fits.
pub fn spans(
    shown: &[Category],
    current: Category,
    columns: usize,
) -> Vec<(Category, usize, String)> {
    let full = |c: &Category| format!(" {} ", c.title());
    let fits = shown.iter().map(|c| width(&full(c))).sum::<usize>() <= columns;
    let mut texts: Vec<(Category, String)> = shown
        .iter()
        .map(|c| {
            let text = if fits {
                full(c)
            } else {
                format!(" {} ", short(*c))
            };
            (*c, text)
        })
        .collect();
    let at = texts.iter().position(|(c, _)| *c == current).unwrap_or(0);
    let mut first = 0;
    while first < at && texts[first..=at].iter().map(|t| width(&t.1)).sum::<usize>() > columns {
        first += 1;
    }
    let mut x = 0;
    let mut out = Vec::new();
    for (category, text) in texts.drain(first..) {
        if x >= columns {
            break;
        }
        let text = cut(&text, columns - x);
        let used = width(&text);
        out.push((category, x, text));
        x += used;
    }
    out
}

pub fn render(shown: &[Category], current: Category, line: Rect, buf: &mut Buffer) {
    for (category, x, text) in spans(shown, current, usize::from(line.width)) {
        let style = if category == current {
            Style::new()
                .bg(Color::Blue)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().add_modifier(Modifier::DIM)
        };
        buf.set_stringn(line.x + x as u16, line.y, &text, width(&text), style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories_tab_line_keeps_the_current_tab_on_narrow_screens() {
        for columns in [1usize, 8, 20, 30, 80] {
            for current in Category::ALL {
                let spans = spans(&Category::ALL, current, columns);
                assert!(spans.iter().map(|s| width(&s.2)).sum::<usize>() <= columns);
                if columns >= 8 {
                    assert!(
                        spans.iter().any(|s| s.0 == current),
                        "{columns} {current:?}"
                    );
                }
            }
        }
    }
}
