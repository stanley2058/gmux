use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
    Frame,
};

use super::widgets::{
    action_button_row_rects, centered_popup_rect, modal_stack_areas, panel_contrast_fg,
    render_action_button, render_modal_header, render_panel_shell, ActionButtonSpec,
};
use crate::app::AppState;

const BUTTONS: [ActionButtonSpec<'static>; 3] = [
    ActionButtonSpec {
        hint: Some("↵"),
        label: "paste",
    },
    ActionButtonSpec {
        hint: Some("d"),
        label: "delete",
    },
    ActionButtonSpec {
        hint: Some("esc"),
        label: "close",
    },
];

/// Where the picker's parts are, for drawing and for the mouse.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PasteBufferPickerLayout {
    pub popup: Rect,
    header: Rect,
    pub list: Rect,
    pub paste: Rect,
    pub delete: Rect,
    pub close: Rect,
}

pub(crate) fn paste_buffer_picker_layout(area: Rect) -> Option<PasteBufferPickerLayout> {
    let popup = centered_popup_rect(area, 76, 18)?;
    let inner = Block::default().borders(Borders::ALL).inner(popup);
    if inner.height < 5 || inner.width < 10 {
        return None;
    }
    let stack = modal_stack_areas(inner, 1, 0, 1, 1);
    let buttons = action_button_row_rects(stack.actions?, &BUTTONS, 2, 0);
    let button = |index: usize| buttons[index].intersection(inner);
    Some(PasteBufferPickerLayout {
        popup,
        header: stack.header,
        list: stack.content,
        paste: button(0),
        delete: button(1),
        close: button(2),
    })
}

pub(super) fn render_paste_buffer_picker(app: &AppState, frame: &mut Frame, area: Rect) {
    let p = &app.palette;
    super::dim_background(frame, area);
    let Some(layout) = paste_buffer_picker_layout(area) else {
        return;
    };
    render_panel_shell(frame, layout.popup, p.accent, p.panel_bg);
    render_modal_header(frame, layout.header, " paste buffers", p);

    if app.paste_buffers.len() == 0 {
        frame.render_widget(
            Paragraph::new("   nothing was copied yet").style(Style::default().fg(p.overlay1)),
            layout.list,
        );
    }
    let picker = &app.paste_buffer_picker;
    for (index, buffer) in app
        .paste_buffers
        .iter()
        .enumerate()
        .skip(picker.scroll)
        .take(usize::from(layout.list.height))
    {
        let selected = index == picker.selected;
        let row = Rect::new(
            layout.list.x,
            layout.list.y + (index - picker.scroll) as u16,
            layout.list.width,
            1,
        );
        let base = if selected {
            Style::default().bg(p.surface0).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw(if selected { " ▸ " } else { "   " }),
                Span::styled(
                    format!("{:<9} ", buffer.name),
                    Style::default().fg(p.overlay1),
                ),
                Span::styled(
                    format!("{:>7} B  ", buffer.text.len()),
                    Style::default().fg(p.overlay0),
                ),
                Span::styled(buffer.preview(), Style::default().fg(p.text)),
            ]))
            .style(base),
            row,
        );
    }

    let primary = Style::default()
        .fg(panel_contrast_fg(p))
        .bg(p.accent)
        .add_modifier(Modifier::BOLD);
    let secondary = Style::default()
        .fg(p.text)
        .bg(p.surface0)
        .add_modifier(Modifier::BOLD);
    for (rect, spec, style) in [
        (layout.paste, &BUTTONS[0], primary),
        (layout.delete, &BUTTONS[1], secondary),
        (layout.close, &BUTTONS[2], secondary),
    ] {
        render_action_button(frame, rect, spec.hint, spec.label, style);
    }
}
