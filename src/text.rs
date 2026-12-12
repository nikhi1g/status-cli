//! Terminal cell-width measurement, clipping, and ANSI colour primitives.

use std::{
    borrow::Cow,
    env,
    io::{self, IsTerminal},
    sync::LazyLock,
};

// Copy terminal styling and links intact, counting only displayed cells.
pub(crate) fn append_clipped(output: &mut String, text: &str, columns: usize) -> usize {
    append_window(output, text, 0, columns)
}

pub(crate) fn append_window(output: &mut String, text: &str, offset: usize, columns: usize) -> usize {
    use unicode_width::UnicodeWidthChar;
    let mut index = 0;
    let mut position = 0usize;
    let mut written = 0;
    let mut clipped = false;
    let mut visible_base = false;
    while index < text.len() {
        if text.as_bytes()[index] == 0x1b {
            let end = terminal_escape_end(text.as_bytes(), index);
            output.push_str(&text[index..end]);
            index = end;
            continue;
        }
        let ch = text[index..].chars().next().unwrap();
        index += ch.len_utf8();
        if ch.is_control() {
            continue;
        }
        let cells = ch.width().unwrap_or(0);
        if cells == 0 {
            if visible_base && !clipped {
                output.push(ch);
            }
            continue;
        }
        visible_base = false;
        if position < offset {
            let overlap = position.saturating_add(cells).saturating_sub(offset).min(columns);
            for _ in 0..overlap {
                output.push(' ');
            }
            written += overlap;
        } else if !clipped && written + cells <= columns {
            output.push(ch);
            written += cells;
            visible_base = true;
        } else {
            clipped = true;
        }
        position = position.saturating_add(cells);
    }
    written
}

pub(crate) fn terminal_width(text: &str) -> usize {
    use unicode_width::UnicodeWidthChar;
    let mut index = 0;
    let mut width = 0usize;
    while index < text.len() {
        if text.as_bytes()[index] == 0x1b {
            index = terminal_escape_end(text.as_bytes(), index);
        } else {
            let ch = text[index..].chars().next().unwrap();
            index += ch.len_utf8();
            width = width.saturating_add(ch.width().unwrap_or(0));
        }
    }
    width
}

pub(crate) const RESET: &str = "\x1b[0m";
// GitHub Dark Dimmed: use explicit RGB so iTerm's ANSI palette cannot remap these roles.
pub(crate) const GIT_HEADER_COLOR: &str = "\x1b[1;38;2;234;197;95m";
pub(crate) const DIFF_HEADER_COLOR: &str = "\x1b[1;38;2;141;219;140m";
pub(crate) const DATE_COLOR: &str = "\x1b[38;2;246;157;80m";
pub(crate) const LINES_COLOR: &str = "\x1b[38;2;176;131;240m";
pub(crate) const DISK_COLOR: &str = "\x1b[38;2;218;170;63m";
pub(crate) const TREE_COLOR: &str = "\x1b[38;2;99;110;123m";
pub(crate) const MUTED_COLOR: &str = "\x1b[38;2;145;152;161m";
pub(crate) const DIRECTORY_COLOR: &str = "\x1b[1;38;2;108;182;255m";
pub(crate) const FILE_COLOR: &str = "\x1b[38;2;173;186;199m";
// Gitignored names: the regular roles blended about a third toward the background.
pub(crate) const IGNORED_DIRECTORY_COLOR: &str = "\x1b[1;38;2;82;132;182m";
pub(crate) const IGNORED_FILE_COLOR: &str = "\x1b[38;2;124;134;145m";
pub(crate) const ACTIVE_CHECKOUT_COLOR: &str = "\x1b[48;2;37;59;87m\x1b[38;2;211;230;255m";
pub(crate) const OCCUPIED_CHECKOUT_COLOR: &str = "\x1b[48;2;35;65;73m\x1b[38;2;205;232;240m";
pub(crate) const GIT_MODIFIED_COLOR: &str = "\x1b[38;2;218;170;63m";
pub(crate) const GIT_STAGED_COLOR: &str = "\x1b[38;2;107;196;109m";
pub(crate) const GIT_BOTH_COLOR: &str = "\x1b[38;2;176;131;240m";
pub(crate) const GIT_UNTRACKED_COLOR: &str = "\x1b[38;2;150;208;255m";
pub(crate) const GIT_DELETED_COLOR: &str = "\x1b[38;2;244;112;103m";
pub(crate) const GIT_RENAMED_COLOR: &str = "\x1b[38;2;83;155;245m";
pub(crate) const GIT_CONFLICT_COLOR: &str = "\x1b[1;38;2;220;189;251m";
pub(crate) const GIT_STATUS_WIDTH: usize = 10;
pub(crate) const GIT_DIFF_WIDTH: usize = 17;

pub(crate) const SEARCH_MATCH_START: &str = "\x1b[7m";
pub(crate) const SEARCH_MATCH_END: &str = "\x1b[27m";
pub(crate) const SEARCH_CURRENT_START: &str = "\x1b[4;7m";
pub(crate) const SEARCH_CURRENT_END: &str = "\x1b[24;27m";

/// False in unit tests, whose expectations must not depend on where `cargo test` prints.
pub(crate) fn stdout_is_terminal() -> bool {
    !cfg!(test) && io::stdout().is_terminal()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColorMode {
    Never,
    /// The nearest xterm 256-color entries, for terminals that misread `38;2;r;g;b`.
    Indexed,
    Truecolor,
}

/// Resolved once per process, so a frame pays one cached load.
fn color_mode() -> ColorMode {
    static MODE: LazyLock<ColorMode> = LazyLock::new(|| {
        // Unit tests compare plain text, whatever terminal or environment runs them.
        if cfg!(test) { return ColorMode::Never; }
        detect_color(|name| env::var_os(name).and_then(|value| value.into_string().ok()), stdout_is_terminal(), crate::settings::color)
    });
    *MODE
}

/// `setting` is read only when the environment leaves the choice open.
fn detect_color(variable: impl Fn(&str) -> Option<String>, terminal: bool, setting: impl Fn() -> &'static str) -> ColorMode {
    // no-color.org: only a non-empty NO_COLOR disables color.
    if variable("NO_COLOR").is_some_and(|value| !value.is_empty()) || variable("TERM").as_deref() == Some("dumb")
        || !(terminal || variable("CLICOLOR_FORCE").is_some()) {
        return ColorMode::Never;
    }
    match setting() {
        "truecolor" => ColorMode::Truecolor,
        "256" => ColorMode::Indexed,
        "never" => ColorMode::Never,
        // GNU screen passes on the outer terminal's COLORTERM but cannot draw 24-bit color. tmux
        // can, and may use a screen-* TERM.
        _ if variable("STY").is_some() || (variable("TMUX").is_none() && variable("TERM").is_some_and(|term| term.starts_with("screen"))) => ColorMode::Indexed,
        _ if matches!(variable("COLORTERM").as_deref(), Some("truecolor" | "24bit")) => ColorMode::Truecolor,
        _ => ColorMode::Indexed,
    }
}

pub(crate) fn colors_enabled() -> bool {
    color_mode() != ColorMode::Never
}

/// A palette sequence as this terminal understands it: the same bytes, or their 256-color form.
pub(crate) fn terminal_color(color: &str) -> Cow<'_, str> {
    if color_mode() == ColorMode::Indexed { Cow::Owned(indexed_color(color)) } else { Cow::Borrowed(color) }
}

/// Every `38;2;r;g;b` / `48;2;r;g;b` that ends its sequence becomes `38;5;n` / `48;5;n`.
fn indexed_color(color: &str) -> String {
    let mut output = String::with_capacity(color.len());
    let mut rest = color;
    while let Some((head, tail)) = rest.split_once("8;2;") {
        let end = tail.find('m').unwrap_or(tail.len());
        let mut channels = tail[..end].split(';').map(|value| value.parse().unwrap_or(0));
        let rgb = std::array::from_fn(|_| channels.next().unwrap_or(0));
        output.push_str(head);
        output.push_str("8;5;");
        let index = match rgb {
            // Both checkout backgrounds are nearest to the same gray; keep slate and teal apart.
            [37, 59, 87] => 24,
            [35, 65, 73] => 23,
            rgb => nearest_index(rgb),
        };
        output.push_str(&index.to_string());
        rest = &tail[end..];
    }
    output.push_str(rest);
    output
}

/// Nearest entry of the fixed part of the xterm palette: the 6×6×6 cube (16-231) or the gray
/// ramp (232-255). Entries 0-15 are user-themed, so they are never used.
fn nearest_index(rgb: [u8; 3]) -> u8 {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let distance = |other: [u8; 3]| -> u32 {
        rgb.iter().zip(other).map(|(&a, b)| u32::from(a.abs_diff(b)).pow(2)).sum()
    };
    let steps = rgb.map(|value| (0..6).min_by_key(|&step| LEVELS[step].abs_diff(value)).unwrap());
    let cube = 16 + 36 * steps[0] + 6 * steps[1] + steps[2];
    let gray = (0..24u8).min_by_key(|step| distance([8 + 10 * step; 3])).unwrap();
    if distance([8 + 10 * gray; 3]) < distance(steps.map(|step| LEVELS[step])) { 232 + gray } else { cube as u8 }
}

pub(crate) fn paint(value: &str, color: &str) -> String {
    if colors_enabled() {
        format!("{}{value}{RESET}", terminal_color(color))
    } else {
        value.to_owned()
    }
}

pub(crate) fn terminal_escape_end(value: &[u8], start: usize) -> usize {
    let Some(kind) = value.get(start + 1).copied() else {
        return value.len();
    };
    match kind {
        b'[' => {
            let mut index = start + 2;
            while index < value.len() {
                if (b'@'..=b'~').contains(&value[index]) {
                    return index + 1;
                }
                index += 1;
            }
            value.len()
        }
        b']' => {
            let mut index = start + 2;
            while index < value.len() {
                if value[index] == b'\x07' {
                    return index + 1;
                }
                if value[index] == 0x1b && value.get(index + 1) == Some(&b'\\') {
                    return index + 2;
                }
                index += 1;
            }
            value.len()
        }
        _ => (start + 2).min(value.len()),
    }
}

pub(crate) fn truncate_label(label: &str, width: usize) -> String {
    let full_width = terminal_width(label);
    if full_width <= width {
        return label.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let suffix = (width - 1) / 2;
    let mut truncated = String::new();
    append_clipped(&mut truncated, label, width - 1 - suffix);
    truncated.push('…');
    append_window(&mut truncated, label, full_width - suffix, suffix);
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visible_text(text: &str) -> String {
        let mut plain = String::new();
        let mut index = 0;
        while index < text.len() {
            if text.as_bytes()[index] == 0x1b {
                index = terminal_escape_end(text.as_bytes(), index);
            } else {
                let ch = text[index..].chars().next().unwrap();
                plain.push(ch);
                index += ch.len_utf8();
            }
        }
        plain
    }

    fn visible_width(text: &str) -> usize {
        unicode_width::UnicodeWidthStr::width(visible_text(text).as_str())
    }

    #[test]
    fn palette_maps_to_the_nearest_fixed_256_color_entry() {
        for (rgb, index) in [
            ([0, 0, 0], 16), ([255, 255, 255], 231), ([95, 135, 175], 67), ([255, 0, 0], 196), // cube
            ([8, 8, 8], 232), ([128, 128, 128], 244), ([238, 238, 238], 255), ([60, 59, 61], 237), // gray
            ([108, 182, 255], 75), ([72, 78, 104], 240),
        ] {
            assert_eq!(nearest_index(rgb), index, "{rgb:?}");
        }
        // Exhaustive check against the definition of the palette.
        let palette: Vec<(u8, [u8; 3])> = (16..=255u8).map(|index| (index, if index >= 232 { [8 + 10 * (index - 232); 3] } else {
            [36, 6, 1].map(|unit| [0, 95, 135, 175, 215, 255][usize::from((index - 16) / unit % 6)])
        })).collect();
        let distance = |a: [u8; 3], b: [u8; 3]| (0..3).map(|at| u32::from(a[at].abs_diff(b[at])).pow(2)).sum::<u32>();
        for rgb in (0..=255u8).step_by(15).flat_map(|r| (0..=255u8).step_by(15).flat_map(move |g| (0..=255u8).step_by(15).map(move |b| [r, g, b]))) {
            let best = palette.iter().map(|(_, entry)| distance(rgb, *entry)).min().unwrap();
            let chosen = palette[usize::from(nearest_index(rgb)) - 16].1;
            assert_eq!(distance(rgb, chosen), best, "{rgb:?}");
        }
    }

    #[test]
    fn indexed_sequences_keep_their_other_attributes() {
        assert_eq!(indexed_color(DIRECTORY_COLOR), "\x1b[1;38;5;75m");
        assert_eq!(indexed_color("\x1b[48;2;255;0;0m\x1b[38;2;255;255;255m"), "\x1b[48;5;196m\x1b[38;5;231m");
        assert_eq!(indexed_color("\x1b[4;7m"), "\x1b[4;7m");
        assert_ne!(indexed_color(ACTIVE_CHECKOUT_COLOR), indexed_color(OCCUPIED_CHECKOUT_COLOR));
    }

    #[test]
    fn color_mode_follows_the_terminal_environment() {
        let configured = |variables: &[(&str, &str)], terminal, setting| detect_color(
            |name| variables.iter().find(|(known, _)| *known == name).map(|(_, value)| value.to_string()), terminal, || setting);
        let detect = |variables, terminal| configured(variables, terminal, "auto");
        assert_eq!(configured(&[], true, "truecolor"), ColorMode::Truecolor);
        assert_eq!(configured(&[("STY", "1.x"), ("TERM", "screen")], true, "truecolor"), ColorMode::Truecolor);
        assert_eq!(configured(&[("COLORTERM", "truecolor")], true, "256"), ColorMode::Indexed);
        assert_eq!(configured(&[("COLORTERM", "truecolor")], true, "never"), ColorMode::Never);
        assert_eq!(configured(&[("NO_COLOR", "1")], true, "truecolor"), ColorMode::Never);
        assert_eq!(configured(&[("TERM", "dumb")], true, "truecolor"), ColorMode::Never);
        assert_eq!(configured(&[], false, "truecolor"), ColorMode::Never, "a setting never colors a pipe");
        for (variables, terminal, expected) in [
            (&[("COLORTERM", "truecolor")][..], true, ColorMode::Truecolor),
            (&[("COLORTERM", "24bit")], true, ColorMode::Truecolor),
            (&[("TERM", "xterm-256color")], true, ColorMode::Indexed),
            (&[("COLORTERM", "truecolor"), ("STY", "1.x"), ("TERM", "xterm-256color")], true, ColorMode::Indexed),
            (&[("COLORTERM", "truecolor"), ("TERM", "screen.xterm-256color")], true, ColorMode::Indexed),
            (&[("COLORTERM", "truecolor"), ("TMUX", "/tmp/t"), ("TERM", "screen-256color")], true, ColorMode::Truecolor),
            (&[("COLORTERM", "truecolor"), ("TMUX", "/tmp/t"), ("TERM", "tmux-256color")], true, ColorMode::Truecolor),
            (&[("TMUX", "/tmp/t"), ("TERM", "screen-256color")], true, ColorMode::Indexed),
            (&[("COLORTERM", "truecolor"), ("TMUX", "/tmp/t"), ("STY", "1.x"), ("TERM", "screen")], true, ColorMode::Indexed),
            (&[("COLORTERM", "truecolor")], false, ColorMode::Never),
            (&[("COLORTERM", "truecolor"), ("CLICOLOR_FORCE", "1")], false, ColorMode::Truecolor),
            (&[("COLORTERM", "truecolor"), ("NO_COLOR", "1")], true, ColorMode::Never),
            (&[("COLORTERM", "truecolor"), ("NO_COLOR", "")], true, ColorMode::Truecolor),
            (&[("COLORTERM", "truecolor"), ("CLICOLOR_FORCE", "1"), ("TERM", "dumb")], true, ColorMode::Never),
        ] {
            assert_eq!(detect(variables, terminal), expected, "{variables:?}");
        }
    }

    #[test]
    fn horizontal_windows_preserve_wide_characters_combining_marks_and_links() {
        let text = "\x1b]8;;file:///tmp/界\x1b\\\x1b[31m界e\u{301}abc\x1b[0m\x1b]8;;\x1b\\";
        for (offset, expected) in [(1, " e\u{301}a"), (2, "e\u{301}ab"), (3, "abc")] {
            let mut window = String::new();
            append_window(&mut window, text, offset, 3);
            assert_eq!(visible_text(&window), expected);
            assert_eq!(visible_width(&window), 3);
            assert!(window.starts_with("\x1b]8;;file:///tmp/界\x1b\\"));
            assert!(window.ends_with("\x1b[0m\x1b]8;;\x1b\\"));
        }
    }

    #[test]
    fn live_clipping_preserves_links_and_cell_bounds() {
        let text = "\x1b]8;;file:///tmp/界\x1b\\\x1b[31m界e\u{301}abc\x1b[0m\x1b]8;;\x1b\\";
        let mut clipped = String::new();
        append_clipped(&mut clipped, text, 3);
        assert_eq!(visible_width(&clipped), 3);
        assert!(clipped.contains("界e\u{301}"));
        assert!(!clipped.contains("abc"));
        assert!(clipped.ends_with("\x1b[0m\x1b]8;;\x1b\\"));
        for columns in 0..6 {
            clipped.clear();
            append_clipped(&mut clipped, text, columns);
            assert!(visible_width(&clipped) <= columns);
        }
    }
}
