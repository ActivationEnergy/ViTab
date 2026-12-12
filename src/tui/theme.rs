//! Color themes, `NO_COLOR`/`CLICOLOR=0` monochrome support, and terminal palette detection.

use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Borders};

use crate::command::StatusLevel;
use crate::tui::widgets::sanitize_single_line;

// 10-color 256-color palettes (immune to Solarized 16-color ANSI bright-gray remapping).
pub(crate) const RAINBOW_PALETTE: [Color; 10] = [
    Color::Indexed(81),  // sky cyan
    Color::Indexed(114), // mint green
    Color::Indexed(221), // golden yellow
    Color::Indexed(210), // coral salmon
    Color::Indexed(183), // lavender
    Color::Indexed(75),  // azure blue
    Color::Indexed(215), // tangerine
    Color::Indexed(212), // orchid pink
    Color::Indexed(86),  // turquoise
    Color::Indexed(150), // sage lime
];

// Vivid, crisp 10-color palette tuned for light / Solarized Light backgrounds (inspired by rainbow_csv).
pub(crate) const LIGHT_RAINBOW_PALETTE: [Color; 10] = [
    Color::Indexed(238), // charcoal slate
    Color::Indexed(160), // crimson red
    Color::Indexed(162), // magenta rose
    Color::Indexed(28),  // forest green
    Color::Indexed(55),  // deep violet
    Color::Indexed(30),  // deep teal
    Color::Indexed(25),  // steel blue
    Color::Indexed(164), // bright fuchsia
    Color::Indexed(27),  // cobalt blue
    Color::Indexed(130), // warm ochre
];

const MONO_PALETTE: [Color; 10] = [Color::Reset; 10];
const ANSI_LIGHT_PALETTE: [Color; 10] = [
    Color::Black, Color::Red, Color::Magenta, Color::Green, Color::Blue,
    Color::Cyan, Color::Yellow, Color::Magenta, Color::Blue, Color::Red,
];

const BG_CURSORLINE: Color = Color::Indexed(236);
const BG_CURSORCOL: Color = Color::Indexed(235);
pub(crate) const BG_VISUAL: Color = Color::Indexed(24);
const BG_MODAL_SELECTED: Color = Color::Indexed(237);
const BG_BAR: Color = Color::Indexed(234);

/// Active TUI color theme mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    /// Monochrome / `NO_COLOR` accessible mode using only bold/reverse/dim attributes.
    Mono,
}

/// Returns `true` when color is disabled or the terminal is monochrome.
pub fn detect_no_color_env() -> bool {
    if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    if std::env::var("CLICOLOR").ok().as_deref() == Some("0") {
        return true;
    }
    std::env::var("TERM").is_ok_and(|term| {
        matches!(term.to_ascii_lowercase().as_str(), "dumb" | "vt100" | "vt220")
    })
}

/// Returns `true` when the terminal likely only supports 16 ANSI colors (not 256-color/truecolor).
pub fn is_basic_16color_term() -> bool {
    if std::env::var("COLORTERM")
        .ok()
        .is_some_and(|v| v.eq_ignore_ascii_case("truecolor") || v.eq_ignore_ascii_case("24bit"))
    {
        return false;
    }
    match std::env::var("TERM").ok() {
        Some(t) => {
            let lower = t.to_ascii_lowercase();
            !(lower.contains("256color")
                || lower.contains("kitty")
                || lower.contains("ghostty")
                || lower.contains("wezterm")
                || lower.contains("alacritty")
                || lower.contains("foot")
                || lower.contains("direct"))
                && matches!(lower.as_str(), "ansi" | "linux" | "xterm")
        }
        None => false,
    }
}

/// Crossterm encodes even its ANSI colors as `38;5;n` / `48;5;n`. Convert
/// the first 16 colors to standard SGR on terminals without indexed color.
pub(super) fn encode_basic_palette(input: &[u8], output: &mut Vec<u8>) {
    use std::io::Write as _;

    output.clear();
    let mut copied = 0;
    for start in memchr::memchr_iter(b'\x1b', input) {
        let tail = &input[start..];
        let base = if tail.starts_with(b"\x1b[38;5;") {
            30
        } else if tail.starts_with(b"\x1b[48;5;") {
            40
        } else {
            continue;
        };
        let (code, digits) = match &tail[7..] {
            [digit @ b'0'..=b'9', b'm', ..] => (digit - b'0', 1),
            [b'1', digit @ b'0'..=b'5', b'm', ..] => (10 + digit - b'0', 2),
            _ => continue,
        };
        let code = base + if code < 8 { code } else { 60 + code - 8 };
        output.extend_from_slice(&input[copied..start]);
        write!(output, "\x1b[{code}m").expect("writing into a Vec cannot fail");
        copied = start + 8 + digits;
    }
    output.extend_from_slice(&input[copied..]);
}

#[derive(Clone, Copy)]
pub(crate) struct Theme {
    pub light: bool,
    pub mono: bool,
    pub bg_cursorline: Color,
    pub bg_cursorcol: Color,
    pub bg_visual: Color,
    pub bg_modal_selected: Color,
    pub bg_bar: Color,
    pub bg_status: Color,
    pub bg_search: Color,
    pub bg_diff_row: Color,
    fg_diff_axis: Color,
    bg_diff_field: [Color; 2],
    fg_diff_field: [Color; 2],
    pub fg_primary: Color,
    pub fg_muted: Color,
    pub fg_secondary: Color,
    pub accent_cyan: Color,
    pub accent_yellow: Color,
    pub accent_green: Color,
    pub accent_red: Color,
    pub accent_magenta: Color,
    pub accent_blue: Color,
    pub rainbow: [Color; 10],
}

#[cfg(test)]
pub(crate) fn theme_for(light: bool) -> Theme {
    theme_for_terminal(if light { ThemeMode::Light } else { ThemeMode::Dark }, false)
}

pub(crate) fn theme_for_mode(mode: ThemeMode) -> Theme {
    theme_for_terminal(mode, is_basic_16color_term())
}

fn theme_for_terminal(mode: ThemeMode, basic: bool) -> Theme {
    let indexed = |index, basic_color| if basic { basic_color } else { Color::Indexed(index) };
    match mode {
        ThemeMode::Mono => Theme {
            light: false,
            mono: true,
            bg_cursorline: Color::Reset,
            bg_cursorcol: Color::Reset,
            bg_visual: Color::Reset,
            bg_modal_selected: Color::Reset,
            bg_bar: Color::Reset,
            bg_status: Color::Reset,
            bg_search: Color::Reset,
            bg_diff_row: Color::Reset,
            fg_diff_axis: Color::Reset,
            bg_diff_field: [Color::Reset; 2],
            fg_diff_field: [Color::Reset; 2],
            fg_primary: Color::Reset,
            fg_muted: Color::Reset,
            fg_secondary: Color::Reset,
            accent_cyan: Color::Reset,
            accent_yellow: Color::Reset,
            accent_green: Color::Reset,
            accent_red: Color::Reset,
            accent_magenta: Color::Reset,
            accent_blue: Color::Reset,
            rainbow: MONO_PALETTE,
        },
        ThemeMode::Light => Theme {
            light: true,
            mono: false,
            bg_cursorline: indexed(254, Color::Gray),
            bg_cursorcol: indexed(255, Color::Reset),
            bg_visual: indexed(153, Color::LightCyan),
            bg_modal_selected: indexed(254, Color::Gray),
            bg_bar: indexed(255, Color::Reset),
            bg_status: indexed(254, Color::Gray),
            bg_search: indexed(229, Color::LightYellow),
            bg_diff_row: indexed(189, Color::Reset),
            fg_diff_axis: indexed(24, Color::Blue),
            bg_diff_field: [indexed(217, Color::Reset), indexed(151, Color::Reset)],
            fg_diff_field: [indexed(88, Color::Red), indexed(22, Color::Green)],
            fg_primary: Color::Black,
            fg_muted: indexed(244, Color::DarkGray),
            fg_secondary: indexed(239, Color::DarkGray),
            accent_cyan: indexed(30, Color::Cyan),
            accent_yellow: indexed(130, Color::Yellow),
            accent_green: indexed(28, Color::Green),
            accent_red: indexed(160, Color::Red),
            accent_magenta: indexed(125, Color::Magenta),
            accent_blue: indexed(25, Color::Blue),
            rainbow: if basic { ANSI_LIGHT_PALETTE } else { LIGHT_RAINBOW_PALETTE },
        },
        ThemeMode::Dark => {
            if basic {
                Theme {
                    light: false,
                    mono: false,
                    bg_cursorline: Color::DarkGray,
                    bg_cursorcol: Color::Reset,
                    bg_visual: Color::Blue,
                    bg_modal_selected: Color::DarkGray,
                    bg_bar: Color::Reset,
                    bg_status: Color::DarkGray,
                    bg_search: Color::DarkGray,
                    bg_diff_row: Color::Reset,
                    fg_diff_axis: Color::LightCyan,
                    bg_diff_field: [Color::Reset; 2],
                    fg_diff_field: [Color::LightRed, Color::LightGreen],
                    fg_primary: Color::White,
                    fg_muted: Color::DarkGray,
                    fg_secondary: Color::Gray,
                    accent_cyan: Color::Cyan,
                    accent_yellow: Color::Yellow,
                    accent_green: Color::Green,
                    accent_red: Color::Red,
                    accent_magenta: Color::Magenta,
                    accent_blue: Color::Blue,
                    rainbow: [
                        Color::Cyan,
                        Color::Green,
                        Color::Yellow,
                        Color::LightRed,
                        Color::Magenta,
                        Color::Blue,
                        Color::LightYellow,
                        Color::LightMagenta,
                        Color::LightCyan,
                        Color::LightGreen,
                    ],
                }
            } else {
                Theme {
                    light: false,
                    mono: false,
                    bg_cursorline: BG_CURSORLINE,
                    bg_cursorcol: BG_CURSORCOL,
                    bg_visual: BG_VISUAL,
                    bg_modal_selected: BG_MODAL_SELECTED,
                    bg_bar: BG_BAR,
                    bg_status: Color::Indexed(235),
                    bg_search: Color::Indexed(58),
                    bg_diff_row: Color::Indexed(238),
                    fg_diff_axis: Color::Indexed(153),
                    bg_diff_field: [Color::Indexed(88), Color::Indexed(22)],
                    fg_diff_field: [Color::Indexed(217), Color::Indexed(157)],
                    fg_primary: Color::White,
                    fg_muted: Color::DarkGray,
                    fg_secondary: Color::Gray,
                    accent_cyan: Color::Cyan,
                    accent_yellow: Color::Yellow,
                    accent_green: Color::Green,
                    accent_red: Color::Red,
                    accent_magenta: Color::LightMagenta,
                    accent_blue: Color::LightBlue,
                    rainbow: RAINBOW_PALETTE,
                }
            }
        }
    }
}

impl Theme {
    pub(crate) fn diff_axis_style(self, style: Style) -> Style {
        style
            .fg(self.fg_diff_axis)
            .bg(self.bg_diff_row)
            .add_modifier(Modifier::BOLD)
    }

    pub(crate) fn diff_field_style(self, style: Style, right: bool) -> Style {
        let side = usize::from(right);
        style
            .fg(self.fg_diff_field[side])
            .bg(self.bg_diff_field[side])
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    }

    pub(crate) fn col_color(self, idx: usize) -> Color {
        self.rainbow[idx % self.rainbow.len()]
    }

    pub(crate) fn modal_block(self, title: impl Into<String>, border_fg: Color) -> Block<'static> {
        let raw_title: String = title.into();
        let title_str = sanitize_single_line(&raw_title).into_owned();
        let mut block = Block::default()
            .borders(Borders::ALL)
            .title(title_str)
            .border_style(Style::default().fg(border_fg));
        if self.light {
            block = block.style(Style::default().bg(Color::Reset).fg(self.fg_primary));
        }
        block
    }

    pub(crate) fn base_style(self) -> Style {
        if self.light {
            Style::default().bg(Color::Reset).fg(self.fg_primary)
        } else {
            Style::default()
        }
    }

    pub(crate) fn status_style(self, level: StatusLevel) -> (&'static str, Style) {
        if self.mono {
            return match level {
                StatusLevel::Success => ("✓ ", Style::default().add_modifier(Modifier::BOLD)),
                StatusLevel::Info => ("", Style::default()),
                StatusLevel::Warn => ("! ", Style::default().add_modifier(Modifier::BOLD)),
                StatusLevel::Error => (
                    "✗ ",
                    Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED),
                ),
            };
        }
        match level {
            StatusLevel::Success => (
                "✓ ",
                Style::default()
                    .fg(self.accent_green)
                    .add_modifier(Modifier::BOLD),
            ),
            StatusLevel::Info => ("", Style::default().fg(self.fg_primary)),
            StatusLevel::Warn => (
                "! ",
                Style::default()
                    .fg(self.accent_yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            StatusLevel::Error => (
                "✗ ",
                Style::default()
                    .fg(self.accent_red)
                    .add_modifier(Modifier::BOLD),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_terminal_search_and_column_colors_use_the_ansi_palette() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let basic = theme_for_terminal(mode, true);
            for color in basic.rainbow.into_iter().chain([basic.bg_search, basic.bg_visual]) {
                assert!(!matches!(color, Color::Indexed(_) | Color::Rgb(..)));
            }
            assert!(matches!(theme_for_terminal(mode, false).bg_search, Color::Indexed(_)));
        }
        assert_eq!(theme_for_terminal(ThemeMode::Mono, true).bg_search, Color::Reset);
    }

    #[test]
    fn ansi_palette_encoder_only_replaces_indexed_foreground_and_background_codes() {
        let mut out = vec![b'x'];
        encode_basic_palette(b"\x1b[?25l\x1b[38;5;1ma\x1b[48;5;15mb\x1b[38;5;8mc\x1b[48;5;7m\x1b[0m", &mut out);
        assert_eq!(out, b"\x1b[?25l\x1b[31ma\x1b[107mb\x1b[90mc\x1b[47m\x1b[0m");
        encode_basic_palette(b"\x1b[38;5;81m\x1b[48;2;1;2;3m\x1b[38;5;", &mut out);
        assert_eq!(out, b"\x1b[38;5;81m\x1b[48;2;1;2;3m\x1b[38;5;");
    }
}
