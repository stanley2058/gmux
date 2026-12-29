use std::num::NonZeroUsize;

use crossterm::event::KeyModifiers;
use serde::{de, Deserialize, Deserializer, Serialize};

use super::{
    BindingConfig, CommandKeybindConfig, ThemeConfig, DEFAULT_MOBILE_WIDTH_THRESHOLD,
    DEFAULT_MOUSE_SCROLL_LINES, DEFAULT_SCROLLBACK_LIMIT_BYTES,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ToastDelivery {
    #[default]
    Off,
    Gmux,
    Terminal,
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PanePanelScopeConfig {
    Current,
    #[default]
    All,
}

impl PanePanelScopeConfig {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::All => "all",
        }
    }
}

/// Which attached client decides how large the session is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum WindowSizeConfig {
    /// The client used last.
    #[default]
    Latest,
    Largest,
    Smallest,
}

impl WindowSizeConfig {
    pub const ALL: [Self; 3] = [Self::Latest, Self::Largest, Self::Smallest];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Latest => "latest",
            Self::Largest => "largest",
            Self::Smallest => "smallest",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RightClickPassthroughModifierConfig(Option<KeyModifiers>);

impl RightClickPassthroughModifierConfig {
    pub fn modifiers(self) -> Option<KeyModifiers> {
        self.0
    }
}

impl<'de> Deserialize<'de> for RightClickPassthroughModifierConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        parse_right_click_passthrough_modifier(&value)
            .map(Self)
            .ok_or_else(|| {
                de::Error::custom(
                    "right_click_passthrough_modifier must be empty, off, none, disabled, ctrl/control, alt/option, cmd/command/super, meta, hyper, or a + separated combination without shift",
                )
            })
    }
}

fn parse_right_click_passthrough_modifier(value: &str) -> Option<Option<KeyModifiers>> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("disabled")
    {
        return Some(None);
    }

    let mut modifiers = KeyModifiers::empty();
    for token in trimmed.split('+') {
        let token = token.trim().to_ascii_lowercase();
        let modifier = match token.as_str() {
            "ctrl" | "control" => KeyModifiers::CONTROL,
            "alt" | "option" => KeyModifiers::ALT,
            "cmd" | "command" | "super" => KeyModifiers::SUPER,
            "meta" => KeyModifiers::META,
            "hyper" => KeyModifiers::HYPER,
            "shift" => return None,
            _ => return None,
        };
        modifiers |= modifier;
    }

    (!modifiers.is_empty()).then_some(Some(modifiers))
}

#[derive(Debug, Clone)]
pub struct ToastConfig {
    pub delivery: ToastDelivery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct BellConfig {
    /// Mark the tab until it is seen.
    pub visual: bool,
    /// Pass the bell on to the outer terminal.
    pub host: bool,
}

impl Default for BellConfig {
    fn default() -> Self {
        Self {
            visual: true,
            host: true,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum NewTerminalCwdConfig {
    #[default]
    Follow,
    Home,
    Current,
    Path(String),
}

impl<'de> Deserialize<'de> for NewTerminalCwdConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        match value.trim() {
            "" | "follow" => Ok(Self::Follow),
            "home" => Ok(Self::Home),
            "current" => Ok(Self::Current),
            _ => Ok(Self::Path(value)),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellModeConfig {
    #[default]
    Auto,
    Login,
    NonLogin,
}

pub const DEFAULT_TERMINAL_TERM: &str = "xterm-ghostty";

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct TerminalConfig {
    /// TERM advertised to pane applications. Empty means "xterm-ghostty", or
    /// "xterm-256color" where that terminfo entry is missing.
    pub term: String,
    /// Command used to edit scrollback snapshots. Empty means EDITOR, then vi.
    pub editor: String,
    /// Command used to page scrollback snapshots. Empty means PAGER, then less -R.
    pub pager: String,
    /// Executable used for new interactive panes. Empty means SHELL, then /bin/sh.
    pub default_shell: String,
    /// Startup mode for new interactive pane shells.
    pub shell_mode: ShellModeConfig,
    /// CWD policy for new interactive panes and tabs.
    pub new_cwd: NewTerminalCwdConfig,
    /// Best-effort relaunch of foreground pane processes on session restore. Default: true.
    pub restore_processes: bool,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            term: String::new(),
            editor: String::new(),
            pager: String::new(),
            default_shell: String::new(),
            shell_mode: ShellModeConfig::Auto,
            new_cwd: NewTerminalCwdConfig::Follow,
            restore_processes: true,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct SessionConfig {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigReloadStatus {
    Applied,
    Partial,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ConfigReloadReport {
    pub status: ConfigReloadStatus,
    pub diagnostics: Vec<String>,
}

/// Validate `[ui]` sidebar bound configuration.
///
/// Returns `Some((min, max))` when `min <= max`, `None` otherwise. The two
/// values are funneled through this helper before they reach any
/// `u16::clamp(min, max)` call site (`u16::clamp` panics when `min > max`).
pub fn validated_sidebar_bounds(min: u16, max: u16) -> Option<(u16, u16)> {
    if min <= max {
        Some((min, max))
    } else {
        None
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub onboarding: Option<bool>,
    pub theme: ThemeConfig,
    pub terminal: TerminalConfig,
    pub session: SessionConfig,
    pub keys: KeysConfig,
    pub ui: UiConfig,
    pub advanced: AdvancedConfig,
    pub experimental: ExperimentalConfig,
    pub remote: RemoteConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ConfigFieldPath {
    TopLevel(&'static str),
    Section {
        section: &'static str,
        key: &'static str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigUiPage {
    Theme,
    ThemePicker,
    ThemeCustom,
    ToastDelivery,
    Notifications,
    Terminal,
    ShellMode,
    NewTerminalCwd,
    Interface,
    PanePanelScope,
    WindowSize,
    Mouse,
    RightClickPassthroughModifier,
    Remote,
    Advanced,
    Experiments,
    CjkImeCursorShape,
    Main,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigFieldEditor {
    Bool,
    Text,
    Subpage(ConfigUiPage),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigFieldUi {
    Editable(ConfigFieldEditor),
    Readonly {
        value: &'static str,
        reason: &'static str,
    },
    Hidden {
        reason: &'static str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConfigFieldSpec {
    pub path: ConfigFieldPath,
    pub page: ConfigUiPage,
    pub label: &'static str,
    pub hint: &'static str,
    pub context: &'static str,
    pub ui: ConfigFieldUi,
}

macro_rules! field {
    (top $key:literal, $page:ident, $label:literal, $hint:literal, $context:literal, $ui:expr) => {
        ConfigFieldSpec {
            path: ConfigFieldPath::TopLevel($key),
            page: ConfigUiPage::$page,
            label: $label,
            hint: $hint,
            context: $context,
            ui: $ui,
        }
    };
    ($section:literal.$key:literal, $page:ident, $label:literal, $hint:literal, $context:literal, $ui:expr) => {
        ConfigFieldSpec {
            path: ConfigFieldPath::Section {
                section: $section,
                key: $key,
            },
            page: ConfigUiPage::$page,
            label: $label,
            hint: $hint,
            context: $context,
            ui: $ui,
        }
    };
}

macro_rules! text_field {
    ($section:literal.$key:literal, $page:ident, $label:literal, $hint:literal) => {
        field!(
            $section.$key,
            $page,
            $label,
            $hint,
            $label,
            ConfigFieldUi::Editable(ConfigFieldEditor::Text)
        )
    };
}

macro_rules! bool_field {
    ($section:literal.$key:literal, $page:ident, $label:literal, $hint:literal, $context:literal) => {
        field!(
            $section.$key,
            $page,
            $label,
            $hint,
            $context,
            ConfigFieldUi::Editable(ConfigFieldEditor::Bool)
        )
    };
}

macro_rules! subpage_field {
    ($section:literal.$key:literal, $page:ident, $label:literal, $hint:literal, $subpage:ident) => {
        field!(
            $section.$key,
            $page,
            $label,
            $hint,
            $label,
            ConfigFieldUi::Editable(ConfigFieldEditor::Subpage(ConfigUiPage::$subpage))
        )
    };
}

macro_rules! readonly_field {
    ($section:literal.$key:literal, $page:ident, $label:literal, $value:literal, $hint:literal, $reason:literal) => {
        field!(
            $section.$key,
            $page,
            $label,
            $hint,
            $label,
            ConfigFieldUi::Readonly {
                value: $value,
                reason: $reason,
            }
        )
    };
}

macro_rules! hidden_field {
    ($section:literal.$key:literal, $reason:literal) => {
        field!(
            $section.$key,
            Main,
            $key,
            "",
            $key,
            ConfigFieldUi::Hidden { reason: $reason }
        )
    };
    (top $key:literal, $reason:literal) => {
        field!(
            top $key,
            Main,
            $key,
            "",
            $key,
            ConfigFieldUi::Hidden { reason: $reason }
        )
    };
}

pub(crate) const CONFIG_FIELD_SPECS: &[ConfigFieldSpec] = &[
    field!(
        top "onboarding",
        Interface,
        "show onboarding on next launch",
        "next launch",
        "onboarding setting",
        ConfigFieldUi::Editable(ConfigFieldEditor::Bool)
    ),
    subpage_field!("theme"."name", Theme, "theme", "live", ThemePicker),
    subpage_field!(
        "theme"."custom",
        Theme,
        "custom colors",
        "edit config.toml",
        ThemeCustom
    ),
    readonly_field!("theme.custom"."accent", ThemeCustom, "accent", "readonly", "edit config.toml", "structured color override"),
    readonly_field!("theme.custom"."panel_bg", ThemeCustom, "panel_bg", "readonly", "edit config.toml", "structured color override"),
    readonly_field!("theme.custom"."surface0", ThemeCustom, "surface0", "readonly", "edit config.toml", "structured color override"),
    readonly_field!("theme.custom"."surface1", ThemeCustom, "surface1", "readonly", "edit config.toml", "structured color override"),
    readonly_field!("theme.custom"."surface_dim", ThemeCustom, "surface_dim", "readonly", "edit config.toml", "structured color override"),
    readonly_field!("theme.custom"."overlay0", ThemeCustom, "overlay0", "readonly", "edit config.toml", "structured color override"),
    readonly_field!("theme.custom"."overlay1", ThemeCustom, "overlay1", "readonly", "edit config.toml", "structured color override"),
    readonly_field!("theme.custom"."text", ThemeCustom, "text", "readonly", "edit config.toml", "structured color override"),
    readonly_field!("theme.custom"."subtext0", ThemeCustom, "subtext0", "readonly", "edit config.toml", "structured color override"),
    readonly_field!("theme.custom"."mauve", ThemeCustom, "mauve", "readonly", "edit config.toml", "structured color override"),
    readonly_field!("theme.custom"."green", ThemeCustom, "green", "readonly", "edit config.toml", "structured color override"),
    readonly_field!("theme.custom"."yellow", ThemeCustom, "yellow", "readonly", "edit config.toml", "structured color override"),
    readonly_field!("theme.custom"."red", ThemeCustom, "red", "readonly", "edit config.toml", "structured color override"),
    readonly_field!("theme.custom"."blue", ThemeCustom, "blue", "readonly", "edit config.toml", "structured color override"),
    readonly_field!("theme.custom"."teal", ThemeCustom, "teal", "readonly", "edit config.toml", "structured color override"),
    readonly_field!("theme.custom"."peach", ThemeCustom, "peach", "readonly", "edit config.toml", "structured color override"),
    subpage_field!("ui.toast"."delivery", Notifications, "notification popups", "live", ToastDelivery),
    bool_field!("ui.bell"."visual", Notifications, "mark tabs that ring", "live", "tab bell mark setting"),
    bool_field!("ui.bell"."host", Notifications, "ring the outer terminal", "live", "outer terminal bell setting"),
    hidden_field!("ui.toast"."enabled", "legacy toast setting normalized to ui.toast.delivery"),
    text_field!("terminal"."term", Terminal, "pane TERM", "new panes"),
    text_field!("terminal"."editor", Terminal, "editor", "scrollback"),
    text_field!("terminal"."pager", Terminal, "pager", "scrollback"),
    text_field!("terminal"."default_shell", Terminal, "default shell", "new panes"),
    subpage_field!("terminal"."shell_mode", Terminal, "shell mode", "new panes", ShellMode),
    subpage_field!("terminal"."new_cwd", Terminal, "new terminal cwd", "new panes", NewTerminalCwd),
    bool_field!("terminal"."restore_processes", Terminal, "restore running processes", "next restore", "process restore setting"),
    text_field!("ui"."sidebar_width", Interface, "sidebar width", "live"),
    text_field!("ui"."sidebar_min_width", Interface, "sidebar min width", "live"),
    text_field!("ui"."sidebar_max_width", Interface, "sidebar max width", "live"),
    text_field!("ui"."mobile_width_threshold", Interface, "mobile width threshold", "live"),
    subpage_field!("ui"."pane_panel_scope", Interface, "pane panel scope", "live", PanePanelScope),
    subpage_field!("ui"."window_size", Interface, "window size", "with several clients", WindowSize),
    bool_field!("ui"."confirm_close", Interface, "confirm close", "live", "confirm close setting"),
    bool_field!("ui"."prompt_new_tab_name", Interface, "prompt new tab name", "live", "new tab prompt setting"),
    bool_field!("ui"."redraw_on_focus_gained", Interface, "redraw on focus gained", "live", "focus redraw setting"),
    bool_field!("ui"."copy_search_smart_case", Interface, "copy search smart case", "lowercase ignores case", "copy search setting"),
    readonly_field!("ui"."accent", Interface, "legacy accent", "readonly", "edit config.toml", "legacy compatibility setting"),
    bool_field!("ui"."mouse_capture", Mouse, "mouse capture", "live", "mouse capture setting"),
    subpage_field!("ui"."right_click_passthrough_modifier", Mouse, "right-click passthrough modifier", "live", RightClickPassthroughModifier),
    text_field!("ui"."mouse_scroll_lines", Mouse, "mouse scroll lines", "live"),
    bool_field!("remote"."manage_ssh_config", Remote, "manage ssh config", "remote only", "remote ssh config setting"),
    text_field!("advanced"."scrollback_limit_bytes", Advanced, "scrollback limit bytes", "new panes"),
    bool_field!("advanced"."systemd_scopes", Advanced, "separate systemd scopes (Linux)", "next server start", "systemd scopes setting"),
    hidden_field!("advanced"."scrollback_lines", "legacy alias for advanced.scrollback_limit_bytes"),
    bool_field!("experimental"."allow_nested", Experiments, "allow nested gmux", "next launch", "nested gmux setting"),
    bool_field!("experimental"."kitty_graphics", Experiments, "kitty graphics", "live", "kitty graphics setting"),
    bool_field!("experimental"."pane_history", Experiments, "pane screen history", "live", "pane screen history"),
    bool_field!("experimental"."reveal_hidden_cursor_for_cjk_ime", Experiments, "reveal hidden cursor for CJK IME", "live", "CJK IME cursor setting"),
    subpage_field!("experimental"."cjk_ime_cursor_shape", Experiments, "CJK IME cursor shape", "live", CjkImeCursorShape),
    bool_field!("experimental"."switch_ascii_input_source_in_prefix", Experiments, "switch to ascii input source in prefix (macOS)", "live", "prefix ascii input source"),
    hidden_field!("session"."*", "reserved structured section"),
    hidden_field!(top "keys", "inline keys table is structured"),
    hidden_field!("keys"."prefix", "keybindings are managed in the keybinding help/config flow"),
    hidden_field!("keys"."command", "custom commands are structured arrays"),
    hidden_field!("keys.indexed"."tabs", "legacy indexed keybinding config"),
];

#[derive(Debug)]
pub struct LoadedConfig {
    pub config: Config,
    pub diagnostics: Vec<String>,
    pub invalid_sections: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct KeysConfig {
    /// Prefix key to enter prefix mode (e.g. "ctrl+b", "f12", "esc").
    pub prefix: String,
    /// Open keybinding help. Default: "prefix+?"
    pub help: BindingConfig,
    /// Open settings. Default: "prefix+s"
    pub settings: BindingConfig,
    /// Open the session navigator. Default: "prefix+g"
    pub goto: BindingConfig,
    /// Focus the pane to the left in navigate mode. Default: "h". Left arrow is always an alias.
    pub navigate_pane_left: BindingConfig,
    /// Focus the pane below in navigate mode. Default: "j".
    pub navigate_pane_down: BindingConfig,
    /// Focus the pane above in navigate mode. Default: "k".
    pub navigate_pane_up: BindingConfig,
    /// Focus the pane to the right in navigate mode. Default: "l". Right arrow is always an alias.
    pub navigate_pane_right: BindingConfig,
    /// Detach from server/client mode, or exit --no-session mode. Default: "prefix+d" with "prefix+q" as a legacy alias.
    pub detach: BindingConfig,
    /// Reload config.toml in the running app/server. Default: "prefix+shift+r".
    pub reload_config: BindingConfig,
    /// Focus the currently visible notification target. Unset by default.
    pub open_notification_target: BindingConfig,
    /// Focus the previous pane shown in the pane panel. Unset by default.
    pub previous_pane_panel_entry: BindingConfig,
    /// Focus the next pane shown in the pane panel. Unset by default.
    pub next_pane_panel_entry: BindingConfig,
    /// Focus a pane-panel entry by index 1-9. Unset by default.
    pub focus_pane_panel_entry: BindingConfig,
    /// Create a new tab in the active session. Default: "prefix+c"
    pub new_tab: BindingConfig,
    /// Rename the active tab. Default: "prefix+comma" with "prefix+shift+t" as a legacy alias.
    pub rename_tab: BindingConfig,
    /// Select the previous tab. Default: "prefix+p".
    pub previous_tab: BindingConfig,
    /// Select the next tab. Default: "prefix+n".
    pub next_tab: BindingConfig,
    /// Select the rightmost tab. Unset by default.
    pub last_tab: BindingConfig,
    /// Switch to tab 1-9. Default: "prefix+1..9".
    pub switch_tab: BindingConfig,
    /// Close the active tab. Default: "prefix+ampersand" with "prefix+shift+x" as a legacy alias.
    pub close_tab: BindingConfig,
    /// Rename the focused pane. Default: "prefix+shift+p".
    pub rename_pane: BindingConfig,
    /// Open the focused pane scrollback in a pager. Default: "prefix+o".
    pub view_scrollback: BindingConfig,
    /// Open the focused pane scrollback in an editor. Default: "prefix+shift+o".
    pub edit_scrollback: BindingConfig,
    /// Enter keyboard copy mode for the focused pane. Default: "prefix+[".
    pub copy_mode: BindingConfig,
    /// Focus the pane to the left. Default: "prefix+h" and "prefix+left".
    pub focus_pane_left: BindingConfig,
    /// Focus the pane below. Default: "prefix+j" and "prefix+down".
    pub focus_pane_down: BindingConfig,
    /// Focus the pane above. Default: "prefix+k" and "prefix+up".
    pub focus_pane_up: BindingConfig,
    /// Focus the pane to the right. Default: "prefix+l" and "prefix+right".
    pub focus_pane_right: BindingConfig,
    /// Cycle to the next pane. Default: "prefix+tab".
    pub cycle_pane_next: BindingConfig,
    /// Cycle to the previous pane. Default: "prefix+shift+tab".
    pub cycle_pane_previous: BindingConfig,
    /// Swap the focused pane with the previous pane. Default: "prefix+{".
    pub swap_pane_previous: BindingConfig,
    /// Swap the focused pane with the next pane. Default: "prefix+}".
    pub swap_pane_next: BindingConfig,
    /// Focus the last focused pane across tabs. Unset by default.
    pub last_pane: BindingConfig,
    /// Pick recently copied text to paste. Default: "prefix+=".
    pub paste_buffers: BindingConfig,
    /// Move the focused pane to a new tab. Default: unset.
    pub break_pane: BindingConfig,
    /// Send keyboard input to every pane of the tab. Default: unset.
    pub synchronize_panes: BindingConfig,
    /// Split pane vertically (side by side). Default: "prefix+percent" with "prefix+v" as a legacy alias.
    pub split_vertical: BindingConfig,
    /// Split pane horizontally (stacked). Default: "prefix+double_quote" with "prefix+minus" as a legacy alias.
    pub split_horizontal: BindingConfig,
    /// Close the focused pane. Default: "prefix+x"
    pub close_pane: BindingConfig,
    /// Toggle zoom for the focused pane. Default: "prefix+z"
    #[serde(alias = "fullscreen")]
    pub zoom: BindingConfig,
    /// Enter resize mode. Default: "prefix+r"
    pub resize_mode: BindingConfig,
    /// Open the global menu. Legacy key name from the removed sidebar. Default: "prefix+b".
    pub toggle_sidebar: BindingConfig,
    /// Optional indexed shortcuts expanded over number keys 1-9.
    pub indexed: IndexedKeysConfig,
    /// Prefix-mode custom command bindings.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<CommandKeybindConfig>,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct IndexedKeysConfig {
    /// Modifier combo for tab shortcuts 1-9. Unset by default.
    pub tabs: String,
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub sidebar_width: u16,
    /// Minimum sidebar width (columns) when expanded. Default: 18.
    pub sidebar_min_width: u16,
    /// Maximum sidebar width (columns) when expanded. Default: 36.
    pub sidebar_max_width: u16,
    /// Terminal width at or below which Gmux uses the mobile single-column layout. Default: 64.
    pub mobile_width_threshold: u16,
    /// Capture mouse input for Gmux's mouse UI. Default: true.
    pub mouse_capture: bool,
    /// Modifier that lets right-click gestures pass through to pane apps. Empty disables it.
    pub right_click_passthrough_modifier: RightClickPassthroughModifierConfig,
    /// Force a full host-terminal redraw when the outer terminal regains focus. Default: true.
    pub redraw_on_focus_gained: bool,
    /// Ignore case in copy mode searches without uppercase letters. Default: false.
    pub copy_search_smart_case: bool,
    /// Lines to scroll per mouse wheel notch. Default: 3.
    pub mouse_scroll_lines: Option<NonZeroUsize>,
    /// Ask for confirmation before closing a session item. Default: true.
    pub confirm_close: bool,
    /// Ask for a tab name before creating a new tab. Default: true.
    pub prompt_new_tab_name: bool,
    /// Pane detail panel scope. Saved values are "current" or "all". Default: "all".
    pub pane_panel_scope: PanePanelScopeConfig,
    /// Which attached client sets the session size. Default: "latest".
    pub window_size: WindowSizeConfig,
    /// Accent color for highlights, borders, and navigation UI.
    /// Accepts hex (#89b4fa), named colors (cyan, blue), or RGB (rgb(137,180,250)).
    pub accent: String,
    /// Optional visual toast notifications for background session events.
    pub toast: ToastConfig,
    /// What a bell or notification from a program in a pane does.
    pub bell: BellConfig,
}

/// Cursor shape (DECSCUSR) used for the forced IME anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImeCursorShape {
    Block,
    #[default]
    SteadyBlock,
    Underline,
    SteadyUnderline,
    Bar,
    SteadyBar,
}

impl ImeCursorShape {
    /// Convert to DECSCUSR parameter (1–6).
    pub fn to_decscusr(self) -> u8 {
        match self {
            Self::Block => 1,
            Self::SteadyBlock => 2,
            Self::Underline => 3,
            Self::SteadyUnderline => 4,
            Self::Bar => 5,
            Self::SteadyBar => 6,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct AdvancedConfig {
    /// Maximum scrollback buffer size in bytes retained per pane terminal. Default: 10000000.
    #[serde(alias = "scrollback_lines")]
    pub scrollback_limit_bytes: usize,
    /// Run the server and each pane in their own systemd user scope, so that
    /// one of them running out of memory does not end the others. Linux only,
    /// ignored without a systemd user manager. Default: true.
    pub systemd_scopes: bool,
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct RemoteConfig {
    /// Add a keepalive fallback under the user's ssh config for the `--remote`
    /// bridge. Set false to run plain ssh unchanged. Default: true.
    pub manage_ssh_config: bool,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            manage_ssh_config: true,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ExperimentalConfig {
    /// Allow launching gmux inside an existing gmux pane. Default: false.
    pub allow_nested: bool,
    /// Experimental local Kitty graphics rendering for attached clients. Default: false.
    pub kitty_graphics: bool,
    /// Persist pane screen history to session-history.json. Default: false.
    pub pane_history: bool,
    /// Expose the focused pane's cursor anchor to the outer terminal even when
    /// the pane requested `?25l`, so macOS native input methods keep tracking
    /// the candidate window when TUIs paint their own cursor. Default: false.
    ///
    /// When the pane reports no cursor position, falls back to the pane's
    /// top-left so a stable IME anchor is always available.
    ///
    /// Trade-off when enabled: an extra hardware cursor will be visible in the
    /// outer terminal for apps that hide the cursor without painting a
    /// replacement (vim normal mode, etc.). See #149.
    pub reveal_hidden_cursor_for_cjk_ime: bool,
    /// Cursor shape rendered for the IME anchor when
    /// `reveal_hidden_cursor_for_cjk_ime` is enabled. Default: "steady_block".
    pub cjk_ime_cursor_shape: ImeCursorShape,
    /// While prefix mode is active, temporarily switch the macOS host input
    /// source to an ASCII-capable keyboard layout so prefix commands are read
    /// as ASCII even when a CJK IME is active, then restore the previous input
    /// source when prefix mode exits. macOS only; a no-op elsewhere and a
    /// best-effort no-op if the switch fails. Default: false.
    pub switch_ascii_input_source_in_prefix: bool,
}

impl Default for KeysConfig {
    fn default() -> Self {
        Self {
            prefix: "ctrl+b".into(),
            help: BindingConfig::one("prefix+?"),
            settings: BindingConfig::one("prefix+s"),
            goto: BindingConfig::one("prefix+g"),
            navigate_pane_left: BindingConfig::one("h"),
            navigate_pane_down: BindingConfig::one("j"),
            navigate_pane_up: BindingConfig::one("k"),
            navigate_pane_right: BindingConfig::one("l"),
            detach: BindingConfig::Many(vec!["prefix+d".into(), "prefix+q".into()]),
            reload_config: BindingConfig::one("prefix+shift+r"),
            open_notification_target: BindingConfig::empty(),
            previous_pane_panel_entry: BindingConfig::empty(),
            next_pane_panel_entry: BindingConfig::empty(),
            focus_pane_panel_entry: BindingConfig::empty(),
            new_tab: BindingConfig::one("prefix+c"),
            rename_tab: BindingConfig::Many(vec!["prefix+comma".into(), "prefix+shift+t".into()]),
            previous_tab: BindingConfig::one("prefix+p"),
            next_tab: BindingConfig::one("prefix+n"),
            last_tab: BindingConfig::empty(),
            switch_tab: BindingConfig::one("prefix+1..9"),
            close_tab: BindingConfig::Many(vec![
                "prefix+ampersand".into(),
                "prefix+shift+x".into(),
            ]),
            rename_pane: BindingConfig::one("prefix+shift+p"),
            view_scrollback: BindingConfig::one("prefix+o"),
            edit_scrollback: BindingConfig::one("prefix+shift+o"),
            copy_mode: BindingConfig::one("prefix+["),
            focus_pane_left: BindingConfig::Many(vec!["prefix+h".into(), "prefix+left".into()]),
            focus_pane_down: BindingConfig::Many(vec!["prefix+j".into(), "prefix+down".into()]),
            focus_pane_up: BindingConfig::Many(vec!["prefix+k".into(), "prefix+up".into()]),
            focus_pane_right: BindingConfig::Many(vec!["prefix+l".into(), "prefix+right".into()]),
            cycle_pane_next: BindingConfig::one("prefix+tab"),
            cycle_pane_previous: BindingConfig::one("prefix+shift+tab"),
            swap_pane_previous: BindingConfig::one("prefix+{"),
            swap_pane_next: BindingConfig::one("prefix+}"),
            last_pane: BindingConfig::empty(),
            break_pane: BindingConfig::empty(),
            paste_buffers: BindingConfig::one("prefix+="),
            synchronize_panes: BindingConfig::empty(),
            split_vertical: BindingConfig::Many(vec!["prefix+percent".into(), "prefix+v".into()]),
            split_horizontal: BindingConfig::Many(vec![
                "prefix+double_quote".into(),
                "prefix+minus".into(),
            ]),
            close_pane: BindingConfig::one("prefix+x"),
            zoom: BindingConfig::one("prefix+z"),
            resize_mode: BindingConfig::one("prefix+r"),
            toggle_sidebar: BindingConfig::one("prefix+b"),
            indexed: IndexedKeysConfig::default(),
            command: Vec::new(),
        }
    }
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            sidebar_width: 26,
            sidebar_min_width: 18,
            sidebar_max_width: 36,
            mobile_width_threshold: DEFAULT_MOBILE_WIDTH_THRESHOLD,
            mouse_capture: true,
            right_click_passthrough_modifier: RightClickPassthroughModifierConfig::default(),
            redraw_on_focus_gained: true,
            copy_search_smart_case: false,
            mouse_scroll_lines: None,
            confirm_close: true,
            prompt_new_tab_name: true,
            pane_panel_scope: PanePanelScopeConfig::All,
            window_size: WindowSizeConfig::Latest,
            accent: "cyan".into(),
            toast: ToastConfig::default(),
            bell: BellConfig::default(),
        }
    }
}

impl UiConfig {
    pub fn mouse_scroll_lines(&self) -> usize {
        self.mouse_scroll_lines
            .map(NonZeroUsize::get)
            .unwrap_or(DEFAULT_MOUSE_SCROLL_LINES)
    }

    pub fn right_click_passthrough_modifiers(&self) -> Option<KeyModifiers> {
        self.right_click_passthrough_modifier.modifiers()
    }
}

impl Default for ToastConfig {
    fn default() -> Self {
        Self {
            delivery: ToastDelivery::Off,
        }
    }
}

impl<'de> Deserialize<'de> for ToastConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct RawToastConfig {
            delivery: Option<ToastDelivery>,
            enabled: Option<bool>,
        }

        let raw = RawToastConfig::deserialize(deserializer)?;
        let legacy_delivery = match raw.enabled {
            Some(true) => ToastDelivery::Gmux,
            Some(false) | None => ToastDelivery::Off,
        };
        let delivery = raw.delivery.unwrap_or(legacy_delivery);
        Ok(Self { delivery })
    }
}

impl Default for AdvancedConfig {
    fn default() -> Self {
        Self {
            scrollback_limit_bytes: DEFAULT_SCROLLBACK_LIMIT_BYTES,
            systemd_scopes: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_default_shell_defaults_empty_and_parses() {
        let default_config = Config::default();
        assert!(default_config.terminal.term.is_empty());
        assert!(default_config.terminal.default_shell.is_empty());
        assert_eq!(default_config.terminal.shell_mode, ShellModeConfig::Auto);

        let toml = r#"
[terminal]
default_shell = "nu"
shell_mode = "non_login"
term = "xterm-256color"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.terminal.term, "xterm-256color");
        assert_eq!(config.terminal.default_shell, "nu");
        assert_eq!(config.terminal.shell_mode, ShellModeConfig::NonLogin);
    }

    #[test]
    fn terminal_new_cwd_defaults_follow_and_parses() {
        let default_config = Config::default();
        assert_eq!(
            default_config.terminal.new_cwd,
            NewTerminalCwdConfig::Follow
        );

        let config: Config = toml::from_str(
            r#"
[terminal]
new_cwd = "home"
"#,
        )
        .unwrap();
        assert_eq!(config.terminal.new_cwd, NewTerminalCwdConfig::Home);

        let config: Config = toml::from_str(
            r#"
[terminal]
new_cwd = "~/Projects"
"#,
        )
        .unwrap();
        assert_eq!(
            config.terminal.new_cwd,
            NewTerminalCwdConfig::Path("~/Projects".into())
        );
    }

    #[test]
    fn pane_panel_scope_config_parses() {
        let toml = r#"
[ui]
pane_panel_scope = "all"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.ui.pane_panel_scope, PanePanelScopeConfig::All);
    }

    #[test]
    fn pane_panel_entry_key_config_parses() {
        let toml = r#"
[keys]
previous_pane_panel_entry = "prefix+shift+p"
next_pane_panel_entry = "prefix+shift+n"
focus_pane_panel_entry = "prefix+alt+1..9"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(
            config.keys.previous_pane_panel_entry,
            BindingConfig::one("prefix+shift+p")
        );
        assert_eq!(
            config.keys.next_pane_panel_entry,
            BindingConfig::one("prefix+shift+n")
        );
        assert_eq!(
            config.keys.focus_pane_panel_entry,
            BindingConfig::one("prefix+alt+1..9")
        );
    }

    #[test]
    fn prompt_new_tab_name_defaults_on_and_parses() {
        let default_config = Config::default();
        assert!(default_config.ui.prompt_new_tab_name);

        let toml = r#"
[ui]
prompt_new_tab_name = false
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert!(!config.ui.prompt_new_tab_name);
    }

    #[test]
    fn reveal_hidden_cursor_for_cjk_ime_default_off_and_parse() {
        let default_config = Config::default();
        assert!(!default_config.experimental.reveal_hidden_cursor_for_cjk_ime);

        let toml = r#"
[experimental]
reveal_hidden_cursor_for_cjk_ime = true
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert!(config.experimental.reveal_hidden_cursor_for_cjk_ime);
    }

    #[test]
    fn switch_ascii_input_source_in_prefix_default_off_and_parse() {
        let default_config = Config::default();
        assert!(
            !default_config
                .experimental
                .switch_ascii_input_source_in_prefix
        );

        let toml = r#"
[experimental]
switch_ascii_input_source_in_prefix = true
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert!(config.experimental.switch_ascii_input_source_in_prefix);
    }

    #[test]
    fn cjk_ime_cursor_shape_default_steady_block_and_parse() {
        let default_config = Config::default();
        assert_eq!(
            default_config.experimental.cjk_ime_cursor_shape,
            ImeCursorShape::SteadyBlock
        );

        let toml = r#"
[experimental]
cjk_ime_cursor_shape = "bar"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(
            config.experimental.cjk_ime_cursor_shape,
            ImeCursorShape::Bar
        );
    }

    #[test]
    fn sidebar_bounds_default_and_parse() {
        let default_config = Config::default();
        assert_eq!(default_config.ui.sidebar_min_width, 18);
        assert_eq!(default_config.ui.sidebar_max_width, 36);
        assert_eq!(
            default_config.ui.mobile_width_threshold,
            DEFAULT_MOBILE_WIDTH_THRESHOLD
        );

        let toml = r#"
[ui]
sidebar_min_width = 12
sidebar_max_width = 80
mobile_width_threshold = 96
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.ui.sidebar_min_width, 12);
        assert_eq!(config.ui.sidebar_max_width, 80);
        assert_eq!(config.ui.mobile_width_threshold, 96);
    }

    #[test]
    fn validated_sidebar_bounds_rejects_inverted() {
        assert_eq!(validated_sidebar_bounds(18, 36), Some((18, 36)));
        assert_eq!(validated_sidebar_bounds(20, 20), Some((20, 20)));
        assert_eq!(validated_sidebar_bounds(0, u16::MAX), Some((0, u16::MAX)));
        assert_eq!(validated_sidebar_bounds(50, 30), None);
        assert_eq!(validated_sidebar_bounds(u16::MAX, 0), None);
    }

    #[test]
    fn mouse_capture_default_on_and_parse() {
        let default_config = Config::default();
        assert!(default_config.ui.mouse_capture);

        let toml = r#"
[ui]
mouse_capture = false
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert!(!config.ui.mouse_capture);
    }

    #[test]
    fn right_click_passthrough_modifier_defaults_off_and_parses() {
        let default_config = Config::default();
        assert_eq!(default_config.ui.right_click_passthrough_modifiers(), None);

        for value in ["", "off", "none", "disabled"] {
            let toml = format!(
                r#"
[ui]
right_click_passthrough_modifier = "{value}"
"#
            );
            let config: Config = toml::from_str(&toml).unwrap();
            assert_eq!(
                config.ui.right_click_passthrough_modifiers(),
                None,
                "value {value:?} should disable passthrough"
            );
        }

        for (value, expected) in [
            ("ctrl", KeyModifiers::CONTROL),
            ("control", KeyModifiers::CONTROL),
            ("alt", KeyModifiers::ALT),
            ("option", KeyModifiers::ALT),
            ("cmd", KeyModifiers::SUPER),
            ("command", KeyModifiers::SUPER),
            ("super", KeyModifiers::SUPER),
            ("meta", KeyModifiers::META),
            ("hyper", KeyModifiers::HYPER),
        ] {
            let toml = format!(
                r#"
[ui]
right_click_passthrough_modifier = "{value}"
"#
            );
            let config: Config = toml::from_str(&toml).unwrap();
            assert_eq!(
                config.ui.right_click_passthrough_modifiers(),
                Some(expected),
                "value {value:?} should parse"
            );
        }

        let toml = r#"
[ui]
right_click_passthrough_modifier = "cmd+alt"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(
            config.ui.right_click_passthrough_modifiers(),
            Some(KeyModifiers::SUPER | KeyModifiers::ALT)
        );
    }

    #[test]
    fn right_click_passthrough_modifier_rejects_shift() {
        for value in ["shift", "shift+ctrl", "ctrl+", "ctrl++alt", "banana"] {
            let toml = format!(
                r#"
[ui]
right_click_passthrough_modifier = "{value}"
"#
            );
            assert!(
                toml::from_str::<Config>(&toml).is_err(),
                "value {value:?} should be rejected"
            );
        }
    }

    #[test]
    fn redraw_on_focus_gained_default_on_and_parse() {
        let default_config = Config::default();
        assert!(default_config.ui.redraw_on_focus_gained);

        let toml = r#"
[ui]
redraw_on_focus_gained = false
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert!(!config.ui.redraw_on_focus_gained);
    }

    #[test]
    fn mouse_scroll_lines_defaults_to_three_and_parses() {
        let default_config = Config::default();
        assert_eq!(
            default_config.ui.mouse_scroll_lines(),
            DEFAULT_MOUSE_SCROLL_LINES
        );

        let toml = r#"
[ui]
mouse_scroll_lines = 1
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.ui.mouse_scroll_lines(), 1);
    }

    #[test]
    fn mouse_scroll_lines_rejects_zero() {
        let toml = r#"
[ui]
mouse_scroll_lines = 0
"#;
        assert!(toml::from_str::<Config>(toml).is_err());
    }

    #[test]
    fn toast_config_parses() {
        let toml = r#"
[ui.toast]
delivery = "terminal"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.ui.toast.delivery, ToastDelivery::Terminal);
    }

    #[test]
    fn toast_config_parses_system_delivery() {
        let toml = r#"
[ui.toast]
delivery = "system"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.ui.toast.delivery, ToastDelivery::System);
    }

    #[test]
    fn toast_config_legacy_enabled_true_maps_to_gmux() {
        let toml = r#"
[ui.toast]
enabled = true
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.ui.toast.delivery, ToastDelivery::Gmux);
    }

    #[test]
    fn toast_config_legacy_enabled_false_maps_to_off() {
        let toml = r#"
[ui.toast]
enabled = false
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.ui.toast.delivery, ToastDelivery::Off);
    }

    #[test]
    fn toast_config_delivery_wins_over_legacy_enabled() {
        let toml = r#"
[ui.toast]
enabled = true
delivery = "terminal"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.ui.toast.delivery, ToastDelivery::Terminal);
    }

    #[test]
    fn missing_onboarding_skips_setup() {
        let config = Config::default();
        assert!(!config.should_show_onboarding());
    }

    #[test]
    fn onboarding_false_skips_setup() {
        let config: Config = toml::from_str("onboarding = false").unwrap();
        assert!(!config.should_show_onboarding());
    }

    #[test]
    fn advanced_defaults_include_scrollback_limit_bytes() {
        let config = Config::default();
        assert_eq!(
            config.advanced.scrollback_limit_bytes,
            DEFAULT_SCROLLBACK_LIMIT_BYTES
        );
    }

    #[test]
    fn pane_history_persistence_is_opt_in() {
        assert!(!Config::default().experimental.pane_history);

        let toml = r#"
[experimental]
pane_history = true
"#;
        let config: Config = toml::from_str(toml).unwrap();

        assert!(config.experimental.pane_history);
    }

    #[test]
    fn kitty_graphics_default_off_and_parse() {
        let config = Config::default();
        assert!(!config.experimental.kitty_graphics);

        let toml = r#"
[experimental]
kitty_graphics = true
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert!(config.experimental.kitty_graphics);
    }

    #[test]
    fn experimental_config_parses() {
        let toml = r#"
[experimental]
allow_nested = true
kitty_graphics = true
pane_history = true
switch_ascii_input_source_in_prefix = true
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert!(config.experimental.allow_nested);
        assert!(config.experimental.kitty_graphics);
        assert!(config.experimental.pane_history);
        assert!(config.experimental.switch_ascii_input_source_in_prefix);
    }

    #[test]
    fn advanced_config_parses() {
        let toml = r#"
[advanced]
scrollback_limit_bytes = 12345
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.advanced.scrollback_limit_bytes, 12345);
    }

    #[test]
    fn advanced_legacy_scrollback_lines_alias_parses() {
        let toml = r#"
[advanced]
scrollback_lines = 12345
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.advanced.scrollback_limit_bytes, 12345);
    }
}
