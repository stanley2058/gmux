use super::App;

impl App {
    pub(super) fn update_config_file<F>(&mut self, error_context: &str, update: F) -> bool
    where
        F: FnOnce(&str) -> String,
    {
        #[cfg(test)]
        let Some(path) = crate::test_support::config_path() else {
            return false;
        };
        #[cfg(not(test))]
        let path = crate::config::config_path();
        if let Some(parent) = path.parent() {
            if let Err(err) = std::fs::create_dir_all(parent) {
                crate::logging::config_write_failed(&path, error_context, &err.to_string());
                self.state.config_diagnostic =
                    Some(format!("failed to save {error_context}: {err}"));
                self.config_diagnostic_deadline =
                    Some(std::time::Instant::now() + std::time::Duration::from_secs(5));
                return false;
            }
        }

        let content = std::fs::read_to_string(&path).unwrap_or_default();
        let new_content = update(&content);
        if let Err(err) = std::fs::write(&path, new_content) {
            crate::logging::config_write_failed(&path, error_context, &err.to_string());
            self.state.config_diagnostic = Some(format!("failed to save {error_context}: {err}"));
            self.config_diagnostic_deadline =
                Some(std::time::Instant::now() + std::time::Duration::from_secs(5));
            return false;
        }

        true
    }

    pub(super) fn mark_onboarding_complete(&mut self) {
        self.update_config_file("onboarding setting", |content| {
            crate::config::upsert_top_level_bool(content, "onboarding", false)
        });
    }

    pub(super) fn save_top_level_bool(&mut self, context: &str, key: &str, value: bool) {
        if self.update_config_file(context, |content| {
            crate::config::upsert_top_level_bool(content, key, value)
        }) {
            self.apply_config_from_disk(false);
        }
    }

    pub(super) fn save_section_bool(
        &mut self,
        context: &str,
        section: &str,
        key: &str,
        value: bool,
    ) {
        if self.update_config_file(context, |content| {
            crate::config::upsert_section_bool(content, section, key, value)
        }) {
            self.apply_config_from_disk(false);
        }
    }

    pub(super) fn save_section_value(
        &mut self,
        context: &str,
        section: &str,
        key: &str,
        value: &str,
    ) {
        if self.update_config_file(context, |content| {
            crate::config::upsert_section_value(content, section, key, value)
        }) {
            self.apply_config_from_disk(false);
        }
    }

    pub(super) fn save_theme(&mut self, name: &str) {
        if self.update_config_file("theme", |content| {
            crate::config::upsert_section_value(content, "theme", "name", &format!("\"{name}\""))
        }) {
            self.apply_config_from_disk(false);
        }
    }

    pub(super) fn save_toast_delivery(&mut self, delivery: crate::config::ToastDelivery) {
        let value = match delivery {
            crate::config::ToastDelivery::Off => "\"off\"",
            crate::config::ToastDelivery::Gmux => "\"gmux\"",
            crate::config::ToastDelivery::Terminal => "\"terminal\"",
            crate::config::ToastDelivery::System => "\"system\"",
        };
        if self.update_config_file("toast setting", |content| {
            let content =
                crate::config::upsert_section_value(content, "ui.toast", "delivery", value);
            crate::config::remove_section_key(&content, "ui.toast", "enabled")
        }) {
            self.apply_config_from_disk(false);
        }
    }

    #[cfg(test)]
    pub(super) fn save_pane_history_persistence(&mut self, enabled: bool) {
        if self.update_config_file("pane screen history", |content| {
            crate::config::upsert_section_bool(content, "experimental", "pane_history", enabled)
        }) {
            self.apply_config_from_disk(false);
        }
    }

    pub(super) fn save_pane_panel_scope(&mut self, scope: crate::app::state::PanePanelScope) {
        let value = match scope {
            crate::app::state::PanePanelScope::Current => {
                crate::config::PanePanelScopeConfig::Current.as_str()
            }
            crate::app::state::PanePanelScope::All => {
                crate::config::PanePanelScopeConfig::All.as_str()
            }
        };
        if self.update_config_file("pane panel scope", |content| {
            crate::config::upsert_section_value(
                content,
                "ui",
                "pane_panel_scope",
                &format!("\"{value}\""),
            )
        }) {
            self.apply_config_from_disk(false);
        }
    }
}
