//! Width-aware composition and ANSI rendering for prompt segments.

use nu_ansi_term::{Color, Style};
use unicode_width::UnicodeWidthStr as _;

pub(super) struct Segment {
    text: String,
    priority: i32,
    paint: Paint,
    pub diagnostic_index: Option<usize>,
}

enum Paint {
    Single(Style),
    Group(Vec<(usize, Style)>),
}

impl Segment {
    pub(super) fn new(text: String, priority: i32, style: Style) -> Self {
        Self {
            text,
            priority,
            paint: Paint::Single(style),
            diagnostic_index: None,
        }
    }

    /// Keep the fragments together when fitting, while measuring the unstyled text.
    pub(super) fn group(parts: impl IntoIterator<Item = (String, Style)>, priority: i32) -> Self {
        let mut text = String::new();
        let mut styles = Vec::new();
        for (part, style) in parts {
            text.push_str(&part);
            styles.push((text.len(), style));
        }
        Self {
            text,
            priority,
            paint: Paint::Group(styles),
            diagnostic_index: None,
        }
    }

    pub(super) fn set_background(&mut self, background: Color) {
        match &mut self.paint {
            Paint::Single(style) => style.background = Some(background),
            Paint::Group(parts) => {
                for (_, style) in parts {
                    style.background = Some(background);
                }
            }
        }
    }

    fn render(&self, output: &mut String, color: bool) {
        if !color || self.text.contains('\n') {
            output.push_str(&self.text);
            return;
        }
        match &self.paint {
            Paint::Single(style) => paint(output, *style, &self.text),
            Paint::Group(styles) => {
                let mut start = 0;
                for &(end, style) in styles {
                    paint(output, style, &self.text[start..end]);
                    start = end;
                }
            }
        }
    }
}

fn paint(output: &mut String, style: Style, text: &str) {
    use std::fmt::Write as _;

    if style == Style::new() || text.is_empty() {
        output.push_str(text);
    } else {
        let _ = write!(output, "{}", style.paint(text));
    }
}

#[derive(Default)]
pub(super) struct Layout {
    pub left: Vec<Segment>,
    pub right: Vec<Segment>,
}

impl Layout {
    pub(super) fn fit(
        &mut self,
        width: Option<usize>,
        separator: &str,
        mut hide: impl FnMut(usize),
    ) {
        let Some(width) = width else { return };
        // A low-priority segment can yield room. The command character and
        // explicitly pinned segments are left to the editor's normal wrapping.
        while row_width(&self.left, separator) + row_width(&self.right, separator) + 1 > width {
            let candidate = self
                .right
                .iter()
                .enumerate()
                .map(|(i, s)| (true, i, s))
                .chain(self.left.iter().enumerate().map(|(i, s)| (false, i, s)))
                .filter(|(_, _, segment)| segment.priority < i32::MAX && segment.text != "\n")
                .min_by_key(|(_, _, segment)| segment.priority);
            let Some((right, index, _)) = candidate else {
                break;
            };
            let segments = if right {
                &mut self.right
            } else {
                &mut self.left
            };
            if let Some(diagnostic) = segments.remove(index).diagnostic_index {
                hide(diagnostic);
            }
        }
    }
}

fn row_width(segments: &[Segment], separator: &str) -> usize {
    let mut row = 0;
    let mut widest = 0;
    let mut spaced = false;
    for segment in segments {
        for (i, line) in segment.text.split('\n').enumerate() {
            if i != 0 {
                widest = widest.max(row);
                row = 0;
                spaced = false;
            }
            if !line.is_empty() {
                if spaced && i == 0 {
                    row += separator.width();
                }
                row += line.width();
                spaced = true;
            }
        }
    }
    widest.max(row)
}

pub(super) fn format(segments: &[Segment], separator: &str, color: bool) -> String {
    let mut result = String::new();
    for segment in segments {
        if !result.is_empty() && !result.ends_with('\n') && !segment.text.starts_with('\n') {
            result.push_str(separator);
        }
        segment.render(&mut result, color);
    }
    result
}

/// Fill the header to the terminal margin without moving the cursor.
pub(super) fn fill_header(prompt: &mut String, background: Style) {
    if let Some(end) = prompt.find('\n') {
        prompt.insert_str(end, &background.paint("\x1b[K").to_string());
    }
}

/// Keeps probe and path data literal. The layout supplies its own line breaks.
pub(super) fn literal(input: &str) -> String {
    input
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_low_priority_segments_using_terminal_cell_width() {
        let segment = |text: &str, priority| Segment::new(text.into(), priority, Style::new());
        let mut layout = Layout {
            left: vec![segment("目录", 80), segment(">", i32::MAX)],
            right: vec![segment("long", 0)],
        };
        layout.fit(Some(7), " ", |_| unreachable!());
        assert!(layout.right.is_empty());
        assert_eq!(format(&layout.left, " ", false), "目录 >");
    }
}
