//! The screen shown instead of the list when the config is invalid.

use std::io::{self, Write};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use smelt_term::grid::{Color, GridSlice, Style};
use smelt_term::{LayoutTree, Surface};

use super::PREVIEW;
use super::runtime::reveal;

pub(super) fn run_config_error<W: Write>(
    surface: &mut Surface,
    writer: &mut W,
    error: &str,
) -> io::Result<()> {
    surface.set_layout(LayoutTree::leaf(PREVIEW));
    let mut scroll = 0usize;
    let mut revealed = false;
    loop {
        surface.render(writer, |_, slice| {
            render_config_error(slice, error, &mut scroll);
        })?;
        if !revealed {
            writer.flush()?;
            reveal();
            revealed = true;
        }
        match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
                KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(());
                }
                KeyCode::Down | KeyCode::Char('j') => scroll = scroll.saturating_add(1),
                KeyCode::Up | KeyCode::Char('k') => scroll = scroll.saturating_sub(1),
                _ => {}
            },
            Event::Resize(width, height) => surface.set_terminal_size(width, height),
            _ => {}
        }
    }
}

pub(super) fn config_error_lines(error: &str, width: u16) -> Vec<String> {
    let mut lines = Vec::new();
    for mut remaining in error.lines() {
        if remaining.is_empty() {
            lines.push(String::new());
        }
        while !remaining.is_empty() {
            let line = smelt_term::grid::truncate_width(remaining, width.max(2));
            remaining = &remaining[line.len()..];
            lines.push(line);
        }
    }
    lines
}

pub(super) fn render_config_error(slice: &mut GridSlice<'_>, error: &str, scroll: &mut usize) {
    let lines = config_error_lines(error, slice.width().saturating_sub(4));
    let height = slice.height().saturating_sub(6) as usize;
    *scroll = (*scroll).min(lines.len().saturating_sub(height));
    slice.put_str(
        2,
        1,
        "Configuration error",
        Style::new().fg(Color::Red).bold(),
    );
    for (row, line) in lines.iter().skip(*scroll).take(height).enumerate() {
        slice.put_str(2, row as u16 + 3, line, Style::new().fg(Color::White));
    }
    slice.put_str(
        2,
        slice.height().saturating_sub(2),
        "q / Esc: quit    j / k: scroll",
        Style::new().fg(Color::DarkGrey),
    );
}
