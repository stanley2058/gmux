use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::Span,
    Frame,
};

mod dialogs;
mod keybind_help;
mod markdown_overlay;
mod menus;
mod mobile;
mod navigator;
mod onboarding;
mod panes;
mod paste_buffers;
mod scrollbar;
mod settings;
mod sidebar;
mod status;
mod tabs;
mod widgets;

use self::dialogs::{
    render_confirm_close_overlay, render_rename_overlay, render_update_confirm_overlay,
    render_update_message_overlay,
};
use self::keybind_help::render_keybind_help_overlay;
pub(crate) use self::markdown_overlay::overlay_close_button_rect;
use self::menus::{
    render_context_menu, render_copy_mode_overlay, render_global_launcher_menu,
    render_navigate_overlay, render_prefix_overlay, render_resize_overlay,
};
use self::mobile::{
    compute_mobile_header_hit_areas, is_mobile_width, mobile_switcher_max_scroll_for_height,
    mobile_toast_banner_rect, render_mobile_header, render_mobile_panel,
    render_mobile_toast_banner,
};
use self::navigator::render_navigator_overlay;
pub(crate) use self::onboarding::onboarding_welcome_continue_rect;
use self::onboarding::render_onboarding_overlay;
use self::panes::{compute_pane_infos, render_panes, resize_tab_panes};
pub(crate) use self::paste_buffers::paste_buffer_picker_layout;
pub(crate) use self::scrollbar::{
    markdown_scrollbar_rect, pane_scrollbar_rect, scrollbar_offset_from_drag_row,
    scrollbar_offset_from_row, scrollbar_thumb_grab_offset, should_show_scrollbar,
};
use self::settings::render_settings_overlay;
use self::status::{
    render_config_diagnostic, render_copy_feedback, render_toast_notification,
    toast_notification_rect,
};
use self::tabs::render_tab_bar;
pub(crate) use self::{
    dialogs::{
        confirm_close_button_rects, confirm_close_popup_rect, rename_button_rects,
        update_confirm_button_rects, update_message_button_rect,
    },
    settings::{settings_button_rects, settings_show_primary_action},
    sidebar::{
        collapsed_sidebar_sections, collapsed_sidebar_toggle_rect, expanded_pane_panel_rect,
        expanded_sidebar_footer_rect, expanded_sidebar_toggle_rect, pane_panel_body_rect,
        pane_panel_entries, pane_panel_scroll_metrics, pane_panel_scrollbar_rect,
        pane_panel_toggle_rect,
    },
};
pub(crate) use self::{
    keybind_help::keybind_help_lines,
    mobile::{
        mobile_switcher_areas, mobile_switcher_max_scroll, mobile_switcher_target_at,
        MobileSwitcherTarget,
    },
    panes::pane_is_scrolled_back,
    tabs::{compute_tab_bar_view, top_bar_menu_width, top_bar_tab_area},
    widgets::{centered_popup_rect, modal_stack_areas},
};
use crate::app::state::ViewLayout;
use crate::app::{AppState, Mode};
use crate::terminal::TerminalRuntimeRegistry;

/// Compute view geometry and reconcile pane sizes.
/// Called before render to separate mutation from drawing.
#[cfg_attr(not(test), allow(dead_code))]
pub fn compute_view(app: &mut AppState, area: Rect) {
    let terminal_runtimes = TerminalRuntimeRegistry::new();
    compute_view_with_runtime_registry(app, &terminal_runtimes, area);
}

pub fn compute_view_with_runtime_registry(
    app: &mut AppState,
    terminal_runtimes: &TerminalRuntimeRegistry,
    area: Rect,
) {
    compute_view_internal(
        app,
        terminal_runtimes,
        area,
        true,
        crate::kitty_graphics::HostCellSize::default(),
    );
}

pub fn compute_view_with_cell_size(
    app: &mut AppState,
    terminal_runtimes: &TerminalRuntimeRegistry,
    area: Rect,
    cell_size: crate::kitty_graphics::HostCellSize,
) {
    compute_view_internal(app, terminal_runtimes, area, true, cell_size);
}

/// Compute view geometry for a client-sized render without resizing pane runtimes.
///
/// This is used by the headless server when a non-foreground client needs its
/// own frame size while the shared pane runtimes stay pinned to the foreground
/// client.
pub(crate) fn compute_view_without_resizing_panes(
    app: &mut AppState,
    terminal_runtimes: &TerminalRuntimeRegistry,
    area: Rect,
) {
    compute_view_internal(
        app,
        terminal_runtimes,
        area,
        false,
        crate::kitty_graphics::HostCellSize::default(),
    );
}

/// Recompute only the terminal pane geometry needed by retained PTY updates.
///
/// The latency path does not redraw chrome, so avoid desktop tab-bar work such
/// as foreground-process lookup while still keeping pane rectangles/scrollbars
/// in sync with terminal output.
pub(crate) fn compute_pane_geometry_with_runtime_registry(
    app: &mut AppState,
    terminal_runtimes: &TerminalRuntimeRegistry,
    area: Rect,
    cell_size: crate::kitty_graphics::HostCellSize,
) {
    let (layout, terminal_area, mobile_header_rect, mobile_menu_hit_area) =
        if is_mobile_width(area, app.mobile_width_threshold) {
            let header_h = area.height.min(2);
            let (header_rect, terminal_area) = if area.height > header_h {
                let [header_rect, terminal_area] =
                    Layout::vertical([Constraint::Length(header_h), Constraint::Min(1)])
                        .areas(area);
                (header_rect, terminal_area)
            } else {
                (area, Rect::default())
            };
            let header_hits = compute_mobile_header_hit_areas(app, header_rect);
            (
                ViewLayout::Mobile,
                terminal_area,
                header_rect,
                header_hits.menu,
            )
        } else if app.session().is_some() && area.height > 2 {
            let [_, _, terminal_area] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
            .areas(area);
            (
                ViewLayout::Desktop,
                terminal_area,
                Rect::default(),
                Rect::default(),
            )
        } else if app.session().is_some() && area.height > 1 {
            let [_, terminal_area] =
                Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
            (
                ViewLayout::Desktop,
                terminal_area,
                Rect::default(),
                Rect::default(),
            )
        } else {
            (ViewLayout::Desktop, area, Rect::default(), Rect::default())
        };

    let split_borders = app
        .session()
        .and_then(|ws| (!ws.zoomed).then(|| ws.layout.splits(terminal_area)))
        .unwrap_or_default();
    let pane_infos = compute_pane_infos(app, terminal_runtimes, terminal_area, true, cell_size);
    app.apply_selection_viewport_pin(terminal_runtimes, &pane_infos);
    resize_background_tab_panes_to_terminal_area(app, terminal_runtimes, terminal_area, cell_size);

    app.view.layout = layout;
    app.view.terminal_area = terminal_area;
    app.view.mobile_header_rect = mobile_header_rect;
    app.view.mobile_menu_hit_area = mobile_menu_hit_area;
    app.view.pane_infos = pane_infos;
    app.view.split_borders = split_borders;
}

fn resize_background_tab_panes_to_terminal_area(
    app: &AppState,
    terminal_runtimes: &TerminalRuntimeRegistry,
    terminal_area: Rect,
    cell_size: crate::kitty_graphics::HostCellSize,
) {
    let active_session_idx = app.session_index();
    for (ws_idx, ws) in app.sessions().iter().enumerate() {
        for (tab_idx, tab) in ws.tabs.iter().enumerate() {
            if active_session_idx == Some(ws_idx) && tab_idx == ws.active_tab_index() {
                continue;
            }
            resize_tab_panes(app, terminal_runtimes, tab, terminal_area, cell_size);
        }
    }
}

fn compute_view_internal(
    app: &mut AppState,
    terminal_runtimes: &TerminalRuntimeRegistry,
    area: Rect,
    resize_panes: bool,
    cell_size: crate::kitty_graphics::HostCellSize,
) {
    if is_mobile_width(area, app.mobile_width_threshold) {
        compute_mobile_view(app, terminal_runtimes, area, resize_panes, cell_size);
        return;
    }

    let has_tabs = app.session().is_some();
    let (tab_bar_rect, terminal_area) = if has_tabs && area.height > 2 {
        let [tab_bar_rect, _, terminal_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .areas(area);
        (tab_bar_rect, terminal_area)
    } else if has_tabs && area.height > 1 {
        let [tab_bar_rect, terminal_area] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
        (tab_bar_rect, terminal_area)
    } else {
        (Rect::default(), area)
    };

    app.pane_panel_scroll = 0;

    let tab_bar_view_started = crate::render_prof::timer();
    let tab_bar_view = app
        .session()
        .map(|ws| {
            compute_tab_bar_view(
                ws,
                top_bar_tab_area(app, terminal_runtimes, tab_bar_rect),
                app.tab_scroll,
                app.tab_scroll_follow_active,
                app.mouse_capture,
            )
        })
        .unwrap_or_default();
    crate::render_prof::duration_since("ui.compute_view.tab_bar_view", tab_bar_view_started);
    app.tab_scroll = tab_bar_view.scroll;

    let split_borders_started = crate::render_prof::timer();
    let split_borders = app
        .session()
        .and_then(|ws| (!ws.zoomed).then(|| ws.layout.splits(terminal_area)))
        .unwrap_or_default();
    crate::render_prof::duration_since("ui.compute_view.split_borders", split_borders_started);

    let pane_infos_started = crate::render_prof::timer();
    let pane_infos = compute_pane_infos(
        app,
        terminal_runtimes,
        terminal_area,
        resize_panes,
        cell_size,
    );
    crate::render_prof::duration_since("ui.compute_view.pane_infos", pane_infos_started);
    let selection_pin_started = crate::render_prof::timer();
    app.apply_selection_viewport_pin(terminal_runtimes, &pane_infos);
    crate::render_prof::duration_since("ui.compute_view.selection_pin", selection_pin_started);
    if resize_panes {
        let resize_bg_started = crate::render_prof::timer();
        resize_background_tab_panes_to_terminal_area(
            app,
            terminal_runtimes,
            terminal_area,
            cell_size,
        );
        crate::render_prof::duration_since("ui.compute_view.resize_background", resize_bg_started);
    }

    let assign_started = crate::render_prof::timer();
    let toast_hit_area = app
        .toast
        .as_ref()
        .map(|toast| toast_notification_rect(terminal_area, toast, app.config_diagnostic.is_some()))
        .unwrap_or_default();

    app.view = crate::app::ViewState {
        layout: ViewLayout::Desktop,
        sidebar_rect: Rect::default(),
        tab_bar_rect,
        tab_hit_areas: tab_bar_view.tab_hit_areas,
        tab_scroll_left_hit_area: tab_bar_view.scroll_left_hit_area,
        tab_scroll_right_hit_area: tab_bar_view.scroll_right_hit_area,
        new_tab_hit_area: tab_bar_view.new_tab_hit_area,
        terminal_area,
        mobile_header_rect: Rect::default(),
        mobile_menu_hit_area: Rect::default(),
        toast_hit_area,
        pane_infos,
        split_borders,
    };
    crate::render_prof::duration_since("ui.compute_view.assign", assign_started);
}

fn compute_mobile_view(
    app: &mut AppState,
    terminal_runtimes: &TerminalRuntimeRegistry,
    area: Rect,
    resize_panes: bool,
    cell_size: crate::kitty_graphics::HostCellSize,
) {
    let header_h = area.height.min(2);
    let (header_rect, terminal_area) = if area.height > header_h {
        let [header_rect, terminal_area] =
            Layout::vertical([Constraint::Length(header_h), Constraint::Min(1)]).areas(area);
        (header_rect, terminal_area)
    } else {
        (area, Rect::default())
    };

    if app.mode == Mode::Navigate {
        let switcher_viewport_h = area.height.saturating_sub(header_h + 1);
        let max_scroll = mobile_switcher_max_scroll_for_height(app, switcher_viewport_h);
        app.mobile_switcher_scroll = app.mobile_switcher_scroll.min(max_scroll);
    }

    let split_borders = app
        .session()
        .and_then(|ws| (!ws.zoomed).then(|| ws.layout.splits(terminal_area)))
        .unwrap_or_default();

    let pane_infos = compute_pane_infos(
        app,
        terminal_runtimes,
        terminal_area,
        resize_panes,
        cell_size,
    );
    app.apply_selection_viewport_pin(terminal_runtimes, &pane_infos);
    if resize_panes {
        resize_background_tab_panes_to_terminal_area(
            app,
            terminal_runtimes,
            terminal_area,
            cell_size,
        );
    }
    let header_hits = compute_mobile_header_hit_areas(app, header_rect);

    let toast_hit_area = app
        .toast
        .as_ref()
        .map(|_| mobile_toast_banner_rect(area, app.config_diagnostic.is_some()))
        .unwrap_or_default();

    app.view = crate::app::ViewState {
        layout: ViewLayout::Mobile,
        sidebar_rect: Rect::default(),
        tab_bar_rect: Rect::default(),
        tab_hit_areas: Vec::new(),
        tab_scroll_left_hit_area: Rect::default(),
        tab_scroll_right_hit_area: Rect::default(),
        new_tab_hit_area: Rect::default(),
        terminal_area,
        mobile_header_rect: header_rect,
        mobile_menu_hit_area: header_hits.menu,
        toast_hit_area,
        pane_infos,
        split_borders,
    };
}

/// Render the UI — reads AppState but does not mutate it.
#[cfg_attr(not(test), allow(dead_code))]
pub fn render(app: &AppState, frame: &mut Frame) {
    let terminal_runtimes = TerminalRuntimeRegistry::new();
    render_with_runtime_registry(app, &terminal_runtimes, frame);
}

pub fn render_with_runtime_registry(
    app: &AppState,
    terminal_runtimes: &TerminalRuntimeRegistry,
    frame: &mut Frame,
) {
    let total_started = crate::render_prof::timer();
    let tab_bar_area = app.view.tab_bar_rect;
    let terminal_area = app.view.terminal_area;

    if app.view.layout == ViewLayout::Mobile {
        let mobile_header_started = crate::render_prof::timer();
        render_mobile_header(app, terminal_runtimes, frame, app.view.mobile_header_rect);
        crate::render_prof::duration_since("ui.render.mobile_header", mobile_header_started);
    }
    if app.view.layout != ViewLayout::Mobile {
        let tab_bar_started = crate::render_prof::timer();
        render_tab_bar(app, terminal_runtimes, frame, tab_bar_area);
        crate::render_prof::duration_since("ui.render.tab_bar", tab_bar_started);
    }
    let panes_started = crate::render_prof::timer();
    render_panes(app, terminal_runtimes, frame, terminal_area);
    crate::render_prof::duration_since("ui.render.panes", panes_started);

    // Ambient notifications sit above panes, but below interactive overlays.
    let notifications_started = crate::render_prof::timer();
    render_notifications(app, frame, terminal_area);
    crate::render_prof::duration_since("ui.render.notifications", notifications_started);

    let overlay_started = crate::render_prof::timer();
    match app.mode {
        Mode::Onboarding => render_onboarding_overlay(app, frame, frame.area()),
        Mode::Navigate if app.view.layout == ViewLayout::Mobile => {
            render_mobile_panel(app, terminal_runtimes, frame, frame.area())
        }
        Mode::Navigate => render_navigate_overlay(app, frame, terminal_area),
        Mode::Prefix => render_prefix_overlay(app, frame, terminal_area),
        Mode::Copy => render_copy_mode_overlay(app, frame, terminal_area),
        Mode::Resize => render_resize_overlay(app, frame, terminal_area),
        Mode::ConfirmClose => render_confirm_close_overlay(app, frame, terminal_area),
        Mode::ContextMenu => {
            render_context_menu(app, frame);
        }
        Mode::Settings => render_settings_overlay(app, frame, frame.area()),
        Mode::RenameTab | Mode::RenamePane => render_rename_overlay(app, frame, frame.area()),
        Mode::GlobalMenu => render_global_launcher_menu(app, frame),
        Mode::KeybindHelp => render_keybind_help_overlay(app, frame),
        Mode::Navigator => render_navigator_overlay(app, terminal_runtimes, frame),
        Mode::PasteBuffers => paste_buffers::render_paste_buffer_picker(app, frame, frame.area()),
        Mode::UpdateConfirm => render_update_confirm_overlay(app, frame, frame.area()),
        Mode::UpdateMessage => render_update_message_overlay(app, frame, frame.area()),
        Mode::Terminal => {}
    }
    crate::render_prof::duration_since("ui.render.overlay", overlay_started);
    crate::render_prof::duration_since("ui.render.total", total_started);
}

fn render_notifications(app: &AppState, frame: &mut Frame, terminal_area: Rect) {
    let has_config_diagnostic = app.config_diagnostic.is_some();
    if let Some(message) = &app.config_diagnostic {
        render_config_diagnostic(frame, terminal_area, message, &app.palette);
    }
    let mut copy_feedback_offset = u16::from(has_config_diagnostic);
    if let Some(toast) = &app.toast {
        if app.view.layout == ViewLayout::Mobile {
            render_mobile_toast_banner(
                frame,
                frame.area(),
                toast,
                has_config_diagnostic,
                &app.palette,
            );
        } else {
            render_toast_notification(
                frame,
                terminal_area,
                toast,
                has_config_diagnostic,
                &app.palette,
            );
        }
        copy_feedback_offset =
            copy_feedback_offset.saturating_add(if app.view.layout == ViewLayout::Mobile {
                1
            } else {
                toast_notification_rect(terminal_area, toast, has_config_diagnostic).height
            });
    }
    if let Some(feedback) = &app.copy_feedback {
        let area = if app.view.layout == ViewLayout::Mobile {
            frame.area()
        } else {
            terminal_area
        };
        render_copy_feedback(frame, area, feedback, copy_feedback_offset, &app.palette);
    }
}

fn dim_background(frame: &mut Frame, area: Rect) {
    let buf = frame.buffer_mut();
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            let cell = &mut buf[(x, y)];
            cell.set_style(cell.style().add_modifier(Modifier::DIM));
        }
    }
}

/// Floating overlay for navigate mode — appears at bottom of terminal area.
fn _build_hints(items: &[(&str, &str)], key_style: Style, dim_style: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    spans.push(Span::raw(" "));
    for (i, (k, desc)) in items.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("  ", dim_style));
        }
        spans.push(Span::styled(k.to_string(), key_style));
        spans.push(Span::styled(format!(" {desc}"), dim_style));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::keybind_help::keybind_help_groups;
    use super::scrollbar::scrollbar_thumb;
    use super::*;
    use crate::{app::state::ViewLayout, layout::PaneInfo, workspace::Workspace};
    use ratatui::style::Color;
    use ratatui::{backend::TestBackend, Terminal};

    #[tokio::test]
    async fn focused_pane_cursor_wins_during_terminal_render() {
        let mut app = crate::app::state::AppState::test_new();
        let mut ws = Workspace::test_new("test");
        let first_pane = ws.tabs[0].root_pane;
        let second_pane = ws.test_split(ratatui::layout::Direction::Horizontal);

        ws.insert_test_runtime(
            first_pane,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(20, 5, b"left"),
        );
        ws.insert_test_runtime(
            second_pane,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(20, 5, b"r\r\nb"),
        );
        ws.tabs[0].layout.focus_pane(first_pane);

        app.sessions = vec![ws];
        app.active_session = Some(0);
        app.selected_session = 0;
        app.mode = Mode::Terminal;

        compute_view(&mut app, Rect::new(0, 0, 80, 20));
        let focused = app
            .view
            .pane_infos
            .iter()
            .find(|info| info.id == first_pane)
            .expect("focused pane info");

        let backend = TestBackend::new(100, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(&app, frame)).unwrap();

        terminal
            .backend_mut()
            .assert_cursor_position((focused.inner_rect.x + 4, focused.inner_rect.y));
    }

    #[test]
    fn mobile_width_uses_header_and_full_width_terminal() {
        let mut app = crate::app::state::AppState::test_new();
        app.sessions = vec![Workspace::test_new("one")];
        app.active_session = Some(0);
        app.selected_session = 0;
        app.mode = Mode::Terminal;

        compute_view(&mut app, Rect::new(0, 0, 44, 20));

        assert_eq!(app.view.layout, ViewLayout::Mobile);
        assert_eq!(app.view.sidebar_rect, Rect::default());
        assert_eq!(app.view.tab_bar_rect, Rect::default());
        assert_eq!(app.view.mobile_header_rect, Rect::new(0, 0, 44, 2));
        assert_eq!(app.view.terminal_area, Rect::new(0, 2, 44, 18));
        assert_eq!(app.view.mobile_menu_hit_area.height, 2);
        assert_eq!(
            app.view.mobile_menu_hit_area.x + app.view.mobile_menu_hit_area.width,
            44
        );
    }

    #[test]
    fn configured_mobile_width_threshold_controls_layout_switch() {
        let mut app = crate::app::state::AppState::test_new();
        app.sessions = vec![Workspace::test_new("one")];
        app.active_session = Some(0);
        app.selected_session = 0;
        app.mode = Mode::Terminal;

        compute_view(&mut app, Rect::new(0, 0, 80, 20));
        assert_eq!(app.view.layout, ViewLayout::Desktop);

        app.mobile_width_threshold = 90;
        compute_view(&mut app, Rect::new(0, 0, 80, 20));
        assert_eq!(app.view.layout, ViewLayout::Mobile);
        assert_eq!(app.view.mobile_header_rect, Rect::new(0, 0, 80, 2));
        assert_eq!(app.view.terminal_area, Rect::new(0, 2, 80, 18));
    }

    #[test]
    fn desktop_view_uses_full_width_top_bar_and_terminal_area() {
        let mut app = crate::app::state::AppState::test_new();
        app.sessions = vec![Workspace::test_new("one")];
        app.active_session = Some(0);
        app.selected_session = 0;
        app.mode = Mode::Terminal;

        compute_view(&mut app, Rect::new(0, 0, 100, 20));

        assert_eq!(app.view.sidebar_rect, Rect::default());
        assert_eq!(app.view.tab_bar_rect, Rect::new(0, 0, 100, 1));
        assert_eq!(app.view.terminal_area, Rect::new(0, 2, 100, 18));
    }

    #[test]
    fn zoomed_view_hides_split_borders() {
        let mut app = crate::app::state::AppState::test_new();
        let mut ws = Workspace::test_new("test");
        let focused_pane = ws.test_split(ratatui::layout::Direction::Horizontal);
        ws.zoomed = true;

        app.sessions = vec![ws];
        app.active_session = Some(0);
        app.selected_session = 0;
        app.mode = Mode::Terminal;

        compute_view(&mut app, Rect::new(0, 0, 100, 20));

        assert!(app.view.split_borders.is_empty());
        assert_eq!(app.view.pane_infos.len(), 1);
        assert_eq!(app.view.pane_infos[0].id, focused_pane);
        assert_eq!(app.view.pane_infos[0].rect, app.view.terminal_area);
    }

    #[test]
    fn top_bar_renders_menu_button_at_top_right() {
        let mut app = crate::app::state::AppState::test_new();
        app.sessions = vec![Workspace::test_new("one")];
        app.active_session = Some(0);
        app.selected_session = 0;
        app.mode = Mode::Terminal;

        compute_view(&mut app, Rect::new(0, 0, 100, 20));

        let backend = TestBackend::new(100, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(&app, frame)).unwrap();
        let buffer = terminal.backend().buffer();

        let menu = app.global_launcher_rect();
        let row = buffer_row_text(buffer, menu, menu.y);

        assert_eq!(menu, Rect::new(94, 0, 6, 1));
        assert_eq!(buffer[(0, 0)].symbol(), " ");
        assert_eq!(buffer[(menu.x, menu.y)].symbol(), " ");
        assert_eq!(buffer[(menu.x + 1, menu.y)].symbol(), "m");
        assert_eq!(buffer[(menu.x + menu.width - 1, menu.y)].symbol(), " ");
        assert_eq!(row, " menu");
    }

    #[test]
    fn tab_bar_dims_auto_named_tabs_and_emphasizes_custom_tabs() {
        let mut app = crate::app::state::AppState::test_new();
        let mut ws = Workspace::test_new("test");
        let custom_tab = ws.test_add_tab(Some("logs"));
        ws.switch_tab(custom_tab);

        app.sessions = vec![ws];
        app.active_session = Some(0);
        app.selected_session = 0;
        app.mode = Mode::Terminal;

        compute_view(&mut app, Rect::new(0, 0, 80, 20));

        let backend = TestBackend::new(80, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(&app, frame)).unwrap();
        let buffer = terminal.backend().buffer();

        let auto_rect = app.view.tab_hit_areas[0];
        let custom_rect = app.view.tab_hit_areas[1];
        let auto_style = buffer[(auto_rect.x + 1, auto_rect.y)].style();
        let custom_style = buffer[(custom_rect.x + 1, custom_rect.y)].style();

        assert_eq!(auto_style.fg, Some(app.palette.overlay0));
        assert!(auto_style.add_modifier.contains(Modifier::DIM));
        assert_eq!(custom_style.fg, Some(app.palette.panel_bg));
        assert!(custom_style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn tab_bar_uses_surface_dim_when_panel_background_resets() {
        let mut app = crate::app::state::AppState::test_new();
        let mut ws = Workspace::test_new("test");
        let custom_tab = ws.test_add_tab(Some("logs"));
        ws.switch_tab(custom_tab);

        app.palette.panel_bg = Color::Reset;
        app.sessions = vec![ws];
        app.active_session = Some(0);
        app.selected_session = 0;
        app.mode = Mode::Terminal;

        compute_view(&mut app, Rect::new(0, 0, 80, 20));

        let backend = TestBackend::new(80, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(&app, frame)).unwrap();
        let buffer = terminal.backend().buffer();

        let custom_rect = app.view.tab_hit_areas[1];
        let custom_style = buffer[(custom_rect.x + 1, custom_rect.y)].style();

        assert_eq!(custom_style.bg, Some(app.palette.accent));
        assert_eq!(custom_style.fg, Some(app.palette.surface_dim));
        assert!(custom_style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn new_tab_button_tracks_rightmost_tab_when_tabs_fit() {
        let mut app = crate::app::state::AppState::test_new();
        let mut ws = Workspace::test_new("test");
        ws.test_add_tab(Some("logs"));

        app.sessions = vec![ws];
        app.active_session = Some(0);
        app.selected_session = 0;
        app.mode = Mode::Terminal;

        compute_view(&mut app, Rect::new(0, 0, 80, 20));

        let last_visible = app
            .view
            .tab_hit_areas
            .iter()
            .rev()
            .find(|rect| rect.width > 0)
            .copied()
            .expect("last visible tab");

        assert_eq!(
            app.view.new_tab_hit_area.x,
            last_visible.x + last_visible.width
        );
    }

    #[test]
    fn tab_bar_shows_scroll_controls_when_tabs_overflow() {
        let mut app = crate::app::state::AppState::test_new();
        let mut ws = Workspace::test_new("test");
        for name in ["alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta"] {
            ws.test_add_tab(Some(name));
        }

        app.sessions = vec![ws];
        app.active_session = Some(0);
        app.selected_session = 0;
        app.mode = Mode::Terminal;
        app.tab_scroll_follow_active = false;
        app.tab_scroll = 2;

        compute_view(&mut app, Rect::new(0, 0, 65, 20));

        assert!(app.view.tab_scroll_left_hit_area.width > 0);
        assert!(app.view.tab_scroll_right_hit_area.width > 0);
        assert_eq!(app.view.tab_hit_areas[0].width, 0);
        assert_eq!(app.view.tab_hit_areas[1].width, 0);
        assert!(app.view.tab_hit_areas[2].width > 0);
        assert!(app.view.new_tab_hit_area.width > 0);

        let last_visible = app
            .view
            .tab_hit_areas
            .iter()
            .rev()
            .find(|rect| rect.width > 0)
            .copied()
            .expect("last visible tab");

        assert_eq!(
            app.view.tab_scroll_right_hit_area.x,
            last_visible.x + last_visible.width
        );
        assert_eq!(
            app.view.new_tab_hit_area.x,
            app.view.tab_scroll_right_hit_area.x + app.view.tab_scroll_right_hit_area.width
        );
    }

    #[test]
    fn tab_bar_clamps_manual_scroll_at_last_visible_tab() {
        let mut app = crate::app::state::AppState::test_new();
        let mut ws = Workspace::test_new("test");
        for name in [
            "one", "two", "three", "four", "five", "six", "seven", "eight",
        ] {
            ws.test_add_tab(Some(name));
        }

        app.sessions = vec![ws];
        app.active_session = Some(0);
        app.selected_session = 0;
        app.mode = Mode::Terminal;
        app.tab_scroll_follow_active = false;
        app.tab_scroll = usize::MAX;

        compute_view(&mut app, Rect::new(0, 0, 65, 20));

        let last_idx = app.sessions[0].tabs.len() - 1;
        assert!(app.view.tab_hit_areas[last_idx].width > 0);
        let clamped_scroll = app.tab_scroll;

        app.scroll_tabs_right();

        assert_eq!(app.tab_scroll, clamped_scroll);
        assert!(app.view.tab_hit_areas[last_idx].width > 0);
    }

    #[test]
    fn pane_scrollbar_rect_uses_reserved_rightmost_column() {
        let info = PaneInfo {
            id: crate::layout::PaneId::from_raw(1),
            rect: Rect::new(0, 0, 12, 8),
            inner_rect: Rect::new(1, 1, 9, 6),
            scrollbar_rect: Some(Rect::new(10, 1, 1, 6)),
            is_focused: true,
        };

        assert_eq!(pane_scrollbar_rect(&info), Some(Rect::new(10, 1, 1, 6)));
    }

    #[tokio::test]
    async fn compute_view_reserves_terminal_column_when_pane_scrollbar_is_visible() {
        let mut app = crate::app::state::AppState::test_new();
        let mut ws = Workspace::test_new("test");
        let pane_id = ws.tabs[0].root_pane;
        ws.insert_test_runtime(
            pane_id,
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                12,
                4,
                4096,
                b"000000000000\r\n111111111111\r\n222222222222\r\n333333333333\r\n444444444444\r\n",
            ),
        );

        app.sessions = vec![ws];
        app.active_session = Some(0);
        app.selected_session = 0;

        compute_view(&mut app, Rect::new(0, 0, 40, 12));

        let info = app.view.pane_infos.first().expect("pane info");
        assert_eq!(info.inner_rect.width + 1, app.view.terminal_area.width);
        assert_eq!(
            info.scrollbar_rect,
            Some(Rect::new(
                info.inner_rect.x + info.inner_rect.width,
                info.inner_rect.y,
                1,
                info.inner_rect.height,
            ))
        );
    }

    #[test]
    fn scrollbar_stays_hidden_without_scrollback() {
        let metrics = crate::pane::ScrollMetrics {
            offset_from_bottom: 0,
            max_offset_from_bottom: 0,
            viewport_rows: 5,
        };

        assert!(!should_show_scrollbar(metrics));
    }

    #[test]
    fn scrollbar_shows_with_scrollback() {
        let metrics = crate::pane::ScrollMetrics {
            offset_from_bottom: 0,
            max_offset_from_bottom: 20,
            viewport_rows: 5,
        };

        assert!(should_show_scrollbar(metrics));
    }

    #[test]
    fn scrollbar_thumb_reaches_bottom_when_scrolled_to_bottom() {
        let metrics = crate::pane::ScrollMetrics {
            offset_from_bottom: 0,
            max_offset_from_bottom: 20,
            viewport_rows: 5,
        };
        let track = Rect::new(9, 4, 1, 5);

        let thumb = scrollbar_thumb(metrics, track).expect("thumb");
        assert_eq!(thumb.top + thumb.len, track.y + track.height);
    }

    #[test]
    fn scrollbar_offset_mapping_hits_top_middle_and_bottom() {
        let metrics = crate::pane::ScrollMetrics {
            offset_from_bottom: 0,
            max_offset_from_bottom: 20,
            viewport_rows: 5,
        };
        let track = Rect::new(9, 4, 1, 5);

        assert_eq!(scrollbar_offset_from_row(metrics, track, 4), 20);
        assert_eq!(scrollbar_offset_from_row(metrics, track, 6), 10);
        assert_eq!(scrollbar_offset_from_row(metrics, track, 8), 0);
    }

    #[test]
    fn dragging_from_current_thumb_row_preserves_offset() {
        let metrics = crate::pane::ScrollMetrics {
            offset_from_bottom: 7,
            max_offset_from_bottom: 20,
            viewport_rows: 5,
        };
        let track = Rect::new(9, 4, 1, 8);
        let thumb = scrollbar_thumb(metrics, track).expect("thumb");
        let row = thumb.top + thumb.len / 2;
        let grab = scrollbar_thumb_grab_offset(metrics, track, row).expect("grab");

        assert_eq!(scrollbar_offset_from_drag_row(metrics, track, row, grab), 7);
    }

    fn buffer_row_text(buffer: &ratatui::buffer::Buffer, area: Rect, row: u16) -> String {
        (area.x..area.x + area.width)
            .map(|x| buffer[(x, row)].symbol())
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    #[test]
    fn prefix_mode_renders_prefix_indicator() {
        let mut app = crate::app::state::AppState::test_new();
        app.mode = Mode::Prefix;
        app.view.terminal_area = ratatui::layout::Rect::new(0, 0, 60, 4);
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 4))
            .expect("test terminal");

        terminal
            .draw(|frame| render_prefix_overlay(&app, frame, app.view.terminal_area))
            .expect("draw prefix overlay");

        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("PREFIX"));
        assert!(rendered.contains("g"));
        assert!(rendered.contains("session nav"));
        assert!(!rendered.contains("unset"));
    }

    #[test]
    fn navigate_mode_hides_unset_workspace_navigation_hint() {
        let mut app = crate::app::state::AppState::test_new();
        app.mode = Mode::Navigate;
        app.view.terminal_area = ratatui::layout::Rect::new(0, 0, 80, 4);
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 4))
            .expect("test terminal");

        terminal
            .draw(|frame| render_navigate_overlay(&app, frame, app.view.terminal_area))
            .expect("draw navigate overlay");

        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("NAVIGATE"));
        assert!(rendered.contains("navigator"));
        assert!(!rendered.contains("unset"));
        assert!(!rendered.contains("unset / unset"));
    }

    #[test]
    fn keybind_help_hides_workspace_and_agent_actions_by_default() {
        let app = crate::app::state::AppState::test_new();
        let groups = keybind_help_groups(&app);

        let tabs = groups
            .iter()
            .find(|(name, _)| *name == "tabs")
            .expect("tabs group")
            .1
            .clone();
        let panes = groups
            .iter()
            .find(|(name, _)| *name == "panes")
            .expect("panes group")
            .1
            .clone();

        assert!(tabs
            .iter()
            .any(|(key, label)| key == "prefix+g" && label.as_ref() == "session navigator"));
        let navigation = groups
            .iter()
            .find(|(name, _)| *name == "navigation")
            .expect("navigation group")
            .1
            .clone();
        assert!(!navigation
            .iter()
            .any(|(key, label)| key.contains("unset") || label.as_ref() == "list"));
        assert!(!groups
            .iter()
            .flat_map(|(_, entries)| entries)
            .any(|(_, label)| label.as_ref().contains("workspace")
                || label.as_ref().contains("agent")));
        assert!(panes
            .iter()
            .any(|(key, label)| key == "prefix+h / prefix+left"
                && label.as_ref() == "focus pane left"));
        assert!(panes
            .iter()
            .any(|(key, label)| key == "prefix+j / prefix+down"
                && label.as_ref() == "focus pane down"));
        assert!(
            panes
                .iter()
                .any(|(key, label)| key == "prefix+k / prefix+up"
                    && label.as_ref() == "focus pane up")
        );
        assert!(panes
            .iter()
            .any(|(key, label)| key == "prefix+l / prefix+right"
                && label.as_ref() == "focus pane right"));
    }

    #[test]
    fn keybind_help_shows_custom_command_descriptions() {
        let mut app = crate::app::state::AppState::test_new();
        app.keybinds.custom_commands = vec![
            crate::config::CustomCommandKeybind {
                bindings: crate::config::ActionKeybinds::prefix("alt+g"),
                label: "prefix+alt+g".to_string(),
                command: "lazygit".to_string(),
                action: crate::config::CustomCommandAction::Pane,
                description: Some("open lazygit".to_string()),
            },
            crate::config::CustomCommandKeybind {
                bindings: crate::config::ActionKeybinds::prefix("alt+h"),
                label: "prefix+alt+h".to_string(),
                command: "echo hello".to_string(),
                action: crate::config::CustomCommandAction::Shell,
                description: None,
            },
        ];

        let groups = keybind_help_groups(&app);
        let custom = groups
            .iter()
            .find(|(name, _)| *name == "custom")
            .expect("custom group")
            .1
            .clone();
        assert!(custom
            .iter()
            .any(|(key, label)| key == "prefix+alt+g" && label.as_ref() == "open lazygit"));
        assert!(custom
            .iter()
            .any(|(key, label)| key == "prefix+alt+h" && label.as_ref() == "custom command"));

        let rendered_help = keybind_help_lines(&app)
            .into_iter()
            .flat_map(|(_, line)| line.spans)
            .map(|span| span.content.into_owned())
            .collect::<Vec<_>>()
            .join("");
        assert!(rendered_help.contains("open lazygit"));
        assert!(rendered_help.contains("custom command"));
    }
}
