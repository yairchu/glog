use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

/// Write styled text as ordinary lines, so it remains in terminal scrollback.
pub fn write_lines(
    mut output: impl std::io::Write,
    lines: impl IntoIterator<Item = Line<'static>>,
) -> std::io::Result<()> {
    use crossterm::{
        queue,
        style::{Attribute, ContentStyle, PrintStyledContent},
    };
    for line in lines {
        for span in display_spans(line.spans) {
            let style = line.style.patch(span.style);
            let mut content = ContentStyle {
                foreground_color: style.fg.map(Into::into),
                background_color: style.bg.map(Into::into),
                ..ContentStyle::default()
            };
            for (modifier, attribute) in [
                (Modifier::BOLD, Attribute::Bold),
                (Modifier::DIM, Attribute::Dim),
                (Modifier::ITALIC, Attribute::Italic),
                (Modifier::UNDERLINED, Attribute::Underlined),
                (Modifier::SLOW_BLINK, Attribute::SlowBlink),
                (Modifier::RAPID_BLINK, Attribute::RapidBlink),
                (Modifier::REVERSED, Attribute::Reverse),
                (Modifier::HIDDEN, Attribute::Hidden),
                (Modifier::CROSSED_OUT, Attribute::CrossedOut),
            ] {
                if style.add_modifier.contains(modifier) {
                    content.attributes.set(attribute);
                }
            }
            queue!(output, PrintStyledContent(content.apply(span.content)))?;
        }
        writeln!(output)?;
    }
    output.flush()
}

/// Write the text alone, without its styles.
pub fn write_plain_lines(
    mut output: impl std::io::Write,
    lines: impl IntoIterator<Item = Line<'static>>,
) -> std::io::Result<()> {
    for line in lines {
        for span in display_spans(line.spans) {
            write!(output, "{}", span.content)?;
        }
        writeln!(output)?;
    }
    output.flush()
}

pub fn normalized_line(input: &str) -> Line<'static> {
    let parsed = parse_line(input);
    if parsed
        .spans
        .iter()
        .all(|span| span.content.chars().all(char::is_whitespace))
    {
        Line::default()
    } else {
        parsed
    }
}

pub fn parse_line(input: &str) -> Line<'static> {
    let mut spans = Vec::new();
    let mut style = Style::default();
    let mut rest = input;
    while let Some(start) = rest.find("\x1b[") {
        if start > 0 {
            spans.push(Span::styled(rest[..start].to_owned(), style));
        }
        let sequence = &rest[start + 2..];
        let Some(end) = sequence.find('m') else {
            spans.push(Span::styled(rest[start..].to_owned(), style));
            rest = "";
            break;
        };
        apply_sgr(&mut style, &sequence[..end]);
        rest = &sequence[end + 1..];
    }
    if !rest.is_empty() {
        spans.push(Span::styled(rest.to_owned(), style));
    }
    Line::from(spans)
}

/// Git leaves tabs to the pager, whose default stops `less` and terminals
/// place every 8 columns.
const TAB_WIDTH: usize = 8;

/// Expand tabs and replace control characters, keeping each span's style.
/// A CRLF line's carriage return is hidden, as in Git's pager.
pub fn display_spans(spans: Vec<Span<'static>>) -> Vec<Span<'static>> {
    let last = spans.iter().rposition(|span| !span.content.is_empty());
    let mut column = 0;
    let mut output = Vec::with_capacity(spans.len());
    for (index, span) in spans.into_iter().enumerate() {
        let content = match span.content.strip_suffix('\r') {
            Some(content) if Some(index) == last => content,
            _ => &span.content,
        };
        let mut text = String::with_capacity(content.len());
        for (index, segment) in content.split('\t').enumerate() {
            if index > 0 {
                let spaces = TAB_WIDTH - column % TAB_WIDTH;
                text.extend(std::iter::repeat_n(' ', spaces));
                column += spaces;
            }
            let start = text.len();
            text.extend(segment.chars().map(|ch| {
                if ch.is_control() {
                    char::REPLACEMENT_CHARACTER
                } else {
                    ch
                }
            }));
            // Measure rendered text together so combining marks and emoji
            // sequences use the same display width as the terminal UI.
            column += Span::raw(&text[start..]).width();
        }
        output.push(Span::styled(text, span.style));
    }
    output
}

pub fn plain(input: &str) -> String {
    parse_line(input)
        .spans
        .into_iter()
        .map(|span| span.content.into_owned())
        .collect()
}

/// Patch byte ranges while preserving existing ANSI styles. Where ranges
/// overlap, the earliest-starting one styles the shared bytes.
pub fn style_ranges(
    mut line: Line<'static>,
    ranges: impl IntoIterator<Item = (std::ops::Range<usize>, Style)>,
) -> Line<'static> {
    let mut ranges: Vec<_> = ranges.into_iter().collect();
    ranges.sort_by_key(|(range, _)| range.start);
    let mut spans = Vec::new();
    let mut offset = 0;
    for span in line.spans {
        let end = offset + span.content.len();
        let mut cursor = 0;
        for (range, style) in ranges
            .iter()
            .filter(|(range, _)| range.start < end && range.end > offset)
        {
            let start = (range.start.max(offset) - offset).max(cursor);
            let stop = range.end.min(end) - offset;
            if start >= stop {
                continue;
            }
            if cursor < start {
                spans.push(Span::styled(
                    span.content[cursor..start].to_owned(),
                    span.style,
                ));
            }
            spans.push(Span::styled(
                span.content[start..stop].to_owned(),
                span.style.patch(*style),
            ));
            cursor = stop;
        }
        if cursor < span.content.len() {
            spans.push(Span::styled(span.content[cursor..].to_owned(), span.style));
        }
        offset = end;
    }
    line.spans = spans;
    line
}

fn apply_sgr(style: &mut Style, params: &str) {
    let values: Vec<u16> = if params.is_empty() {
        vec![0]
    } else {
        params.split(';').filter_map(|v| v.parse().ok()).collect()
    };
    let mut i = 0;
    while i < values.len() {
        match values[i] {
            0 => *style = Style::default(),
            1 => *style = style.add_modifier(Modifier::BOLD),
            2 => *style = style.add_modifier(Modifier::DIM),
            3 => *style = style.add_modifier(Modifier::ITALIC),
            4 => *style = style.add_modifier(Modifier::UNDERLINED),
            7 => *style = style.add_modifier(Modifier::REVERSED),
            22 => *style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => *style = style.remove_modifier(Modifier::ITALIC),
            24 => *style = style.remove_modifier(Modifier::UNDERLINED),
            27 => *style = style.remove_modifier(Modifier::REVERSED),
            30..=37 => style.fg = Some(basic(values[i] - 30, false)),
            39 => style.fg = None,
            40..=47 => style.bg = Some(basic(values[i] - 40, false)),
            49 => style.bg = None,
            90..=97 => style.fg = Some(basic(values[i] - 90, true)),
            100..=107 => style.bg = Some(basic(values[i] - 100, true)),
            38 | 48 if values.get(i + 1) == Some(&5) && values.get(i + 2).is_some() => {
                let color = Color::Indexed(values[i + 2] as u8);
                if values[i] == 38 {
                    style.fg = Some(color)
                } else {
                    style.bg = Some(color)
                }
                i += 2;
            }
            38 | 48 if values.get(i + 1) == Some(&2) && values.get(i + 4).is_some() => {
                let color = Color::Rgb(
                    values[i + 2] as u8,
                    values[i + 3] as u8,
                    values[i + 4] as u8,
                );
                if values[i] == 38 {
                    style.fg = Some(color)
                } else {
                    style.bg = Some(color)
                }
                i += 4;
            }
            _ => {}
        }
        i += 1;
    }
}

fn basic(index: u16, bright: bool) -> Color {
    match (index, bright) {
        (0, false) => Color::Black,
        (1, false) => Color::Red,
        (2, false) => Color::Green,
        (3, false) => Color::Yellow,
        (4, false) => Color::Blue,
        (5, false) => Color::Magenta,
        (6, false) => Color::Cyan,
        (7, false) => Color::Gray,
        (0, true) => Color::DarkGray,
        (1, true) => Color::LightRed,
        (2, true) => Color::LightGreen,
        (3, true) => Color::LightYellow,
        (4, true) => Color::LightBlue,
        (5, true) => Color::LightMagenta,
        (6, true) => Color::LightCyan,
        _ => Color::White,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_carriage_return_ending_the_line_is_hidden() {
        let text = |spans: Vec<Span<'static>>| -> String {
            display_spans(spans)
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        };
        // Git highlights a CRLF's carriage return as trailing whitespace.
        assert_eq!(text(parse_line("+a\x1b[41m\r\x1b[m").spans), "+a");
        // Elsewhere it is shown however the line happens to be split.
        for split in [vec!["a\rb"], vec!["a\r", "b"], vec!["a", "\rb"]] {
            let spans = split.into_iter().map(Span::raw).collect();
            assert_eq!(text(spans), "a\u{fffd}b");
        }
    }
    #[test]
    fn strips_and_styles_ansi() {
        let line = parse_line("a\x1b[31mred\x1b[0mz");
        assert_eq!(
            line.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>(),
            "aredz"
        );
        assert_eq!(line.spans[1].style.fg, Some(Color::Red));
    }

    #[test]
    fn styles_overlapping_ranges_once() {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let line = style_ranges(
            Line::from("abcdef"),
            [(2..4, bold), (1..3, bold), (2..4, bold)],
        );
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "abcdef");
    }

    #[test]
    fn normalizes_whitespace_only_lines() {
        let parsed: Vec<_> = "message\n    \nbody".lines().map(normalized_line).collect();
        assert_eq!(parsed.len(), 3);
        assert!(parsed[1].spans.is_empty());
    }
}
