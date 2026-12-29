use super::App;

impl App {
    pub(super) fn query_host_terminal_theme(&self, cursor_color_changed: bool) {
        use std::io::Write;

        let _ = std::io::stdout()
            .write_all(crate::terminal_theme::color_query(cursor_color_changed).as_bytes());
        let _ = std::io::stdout().flush();
    }

    pub(super) fn update_host_terminal_theme(
        &mut self,
        kind: crate::terminal_theme::DefaultColorKind,
        color: crate::terminal_theme::RgbColor,
    ) -> bool {
        let next_theme = self.state.host_terminal_theme.with_color(kind, color);
        self.set_host_terminal_theme(next_theme)
    }

    pub(crate) fn set_host_terminal_theme(
        &mut self,
        theme: crate::terminal_theme::TerminalTheme,
    ) -> bool {
        if theme.is_empty() || theme == self.state.host_terminal_theme {
            return false;
        }
        let previous = std::mem::replace(&mut self.state.host_terminal_theme, theme);
        self.apply_host_terminal_theme_to_panes();
        // Programs ask for the colors when they hear about a change, so they are
        // told only once the panes have the new ones.
        let notable =
            |theme: crate::terminal_theme::TerminalTheme| (theme.background, theme.appearance());
        if notable(theme) != notable(previous) {
            for runtime in self.terminal_runtimes.values() {
                runtime.report_color_scheme();
            }
        }
        true
    }

    fn apply_host_terminal_theme_to_panes(&self) {
        if self.state.host_terminal_theme.is_empty() {
            return;
        }

        for runtime in self.terminal_runtimes.values() {
            runtime.apply_host_terminal_theme(self.state.host_terminal_theme);
        }

        self.render_dirty.request_everything();
        self.render_notify.notify_one();
    }
}
