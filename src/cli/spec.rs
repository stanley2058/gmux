#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ValueKind {
    Session,
    Pane,
    Tab,
    ReadSource,
    ReadFormat,
    SplitDirection,
    PaneDirection,
    RemoteKeybindings,
    Terminal,
    Buffer,
    Shell,
    Key,
    Layout,
    OnOff,
    /// Words the command passes on as they are, even when they look like options.
    Text,
    Opaque,
}

impl ValueKind {
    pub(crate) const fn placeholder(self) -> &'static str {
        match self {
            Self::Session => "<session>",
            Self::Pane => "<pane>",
            Self::Tab => "<tab>",
            Self::Terminal => "<terminal>",
            Self::Buffer => "<buffer>",
            _ => "<value>",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OptionSpec {
    pub(crate) names: &'static [&'static str],
    pub(crate) description: &'static str,
    pub(crate) value: Option<ValueKind>,
}

impl OptionSpec {
    pub(crate) const fn flag(names: &'static [&'static str], description: &'static str) -> Self {
        Self {
            names,
            description,
            value: None,
        }
    }

    pub(crate) const fn value(
        names: &'static [&'static str],
        description: &'static str,
        value: ValueKind,
    ) -> Self {
        Self {
            names,
            description,
            value: Some(value),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CommandSpec {
    pub(crate) name: &'static str,
    pub(crate) description: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PublicCommandSpec {
    pub(crate) path: &'static [&'static str],
    pub(crate) usage: &'static str,
    pub(crate) options: &'static [OptionSpec],
    pub(crate) args: &'static [ValueKind],
    /// What may repeat after `args`, such as the words of a command. Options
    /// end where it starts.
    pub(crate) rest: Option<ValueKind>,
    /// Extra lines in the help of a command group.
    pub(crate) notes: &'static [&'static str],
}

pub(crate) const GLOBAL_SESSION_OPTION: OptionSpec = OptionSpec::value(
    &["--session"],
    "Use or create a named session",
    ValueKind::Session,
);

pub(crate) const HELP_OPTION: OptionSpec = OptionSpec::flag(&["--help"], "Show help");

pub(crate) const TOP_LEVEL_COMMANDS: &[CommandSpec] = &[
    CommandSpec::new("new", "Create or attach to a named session"),
    CommandSpec::new("attach", "Attach to a named session"),
    CommandSpec::new("ls", "List sessions"),
    CommandSpec::new("kill-session", "Stop a session"),
    CommandSpec::new("detach", "Show detach keybinding"),
    CommandSpec::new("status", "Show client/server status"),
    CommandSpec::new("server", "Manage the gmux server"),
    CommandSpec::new("session", "Manage sessions"),
    CommandSpec::new("tab", "Manage tabs"),
    CommandSpec::new("pane", "Manage panes"),
    CommandSpec::new("terminal", "Attach to a terminal"),
    CommandSpec::new("wait", "Wait for events"),
    CommandSpec::new("config", "Manage config"),
    CommandSpec::new("list-tabs", "List tabs"),
    CommandSpec::new("new-tab", "Create a tab"),
    CommandSpec::new("select-tab", "Focus a tab"),
    CommandSpec::new("rename-tab", "Rename a tab"),
    CommandSpec::new("kill-tab", "Close a tab"),
    CommandSpec::new("capture-pane", "Print pane output"),
    CommandSpec::new("select-pane", "Focus a pane"),
    CommandSpec::new("resize-pane", "Resize focused pane"),
    CommandSpec::new("send-text", "Send text to a pane"),
    CommandSpec::new("send-keys", "Send key names to a pane"),
    CommandSpec::new("split-pane", "Split a pane"),
    CommandSpec::new("kill-pane", "Close a pane"),
    CommandSpec::new("last-pane", "Focus the previously focused pane"),
    CommandSpec::new("swap-pane", "Swap two panes"),
    CommandSpec::new("join-pane", "Move a pane next to another"),
    CommandSpec::new("break-pane", "Move a pane to a new tab"),
    CommandSpec::new("last-tab", "Focus the previously used tab"),
    CommandSpec::new("move-tab", "Move a tab to another position"),
    CommandSpec::new("select-layout", "Arrange a tab's panes"),
    CommandSpec::new("synchronize-panes", "Type into all panes of a tab"),
    CommandSpec::new("buffer", "Manage paste buffers"),
    CommandSpec::new("list-buffers", "List paste buffers"),
    CommandSpec::new("show-buffer", "Print a paste buffer"),
    CommandSpec::new("set-buffer", "Store text in a paste buffer"),
    CommandSpec::new("delete-buffer", "Delete a paste buffer"),
    CommandSpec::new("paste-buffer", "Paste a buffer into a pane"),
    CommandSpec::new("completions", "Generate shell completions"),
    CommandSpec::new("completion", "Generate shell completions"),
];

pub(crate) const PUBLIC_COMMANDS: &[PublicCommandSpec] = &[
    PublicCommandSpec::new(&["new"], "gmux new [-s name]").options(SESSION_NAME_OPTIONS),
    PublicCommandSpec::new(&["attach"], "gmux attach [-t name] [-r|--read-only] [-d|--detach-others]").options(ATTACH_OPTIONS),
    PublicCommandSpec::new(&["ls"], "gmux ls [--json]").options(JSON_OPTIONS),
    PublicCommandSpec::new(&["kill-session"], "gmux kill-session [-t name] [--json]").options(KILL_SESSION_OPTIONS),
    PublicCommandSpec::new(&["detach"], "gmux detach"),
    PublicCommandSpec::new(&["status"], "gmux status [server|client] [--json]").options(JSON_OPTIONS),
    PublicCommandSpec::new(&["status", "server"], "gmux status server [--json]").options(JSON_OPTIONS),
    PublicCommandSpec::new(&["status", "client"], "gmux status client [--json]").options(JSON_OPTIONS),
    PublicCommandSpec::new(&["server"], "gmux server <subcommand>"),
    PublicCommandSpec::new(&["server", "stop"], "gmux server stop"),
    PublicCommandSpec::new(
        &["server", "live-handoff"],
        "gmux server live-handoff [--all-sessions] [--import-exe PATH] [--expected-protocol N] [--expected-version VERSION]",
    ).options(SERVER_LIVE_HANDOFF_OPTIONS),
    PublicCommandSpec::new(&["server", "reload-config"], "gmux server reload-config"),
    PublicCommandSpec::new(&["session"], "gmux session <subcommand>").notes(&["rename and delete only support stopped sessions","use 'default' as <name> to target the default session"]),
    PublicCommandSpec::new(&["session", "list"], "gmux session list [--json]").options(JSON_OPTIONS),
    PublicCommandSpec::new(&["session", "attach"], "gmux session attach <name> [-r|--read-only] [-d|--detach-others]").options(SESSION_ATTACH_OPTIONS).args(&[ValueKind::Session]),
    PublicCommandSpec::new(&["session", "stop"], "gmux session stop <name> [--json]").options(JSON_OPTIONS).args(&[ValueKind::Session]),
    PublicCommandSpec::new(&["session", "rename"], "gmux session rename <old> <new> [--json]").options(JSON_OPTIONS).args(&[ValueKind::Session, ValueKind::Opaque]),
    PublicCommandSpec::new(&["session", "delete"], "gmux session delete <name> [--json]").options(JSON_OPTIONS).args(&[ValueKind::Session]),
    PublicCommandSpec::new(&["tab"], "gmux tab <subcommand>"),
    PublicCommandSpec::new(&["tab", "list"], "gmux tab list"),
    PublicCommandSpec::new(
        &["tab", "create"],
        "gmux tab create [--cwd PATH] [--label TEXT] [--focus] [--no-focus] [command ...]",
    ).options(TAB_CREATE_OPTIONS).rest(ValueKind::Opaque),
    PublicCommandSpec::new(&["tab", "get"], "gmux tab get <tab_id>").args(&[ValueKind::Tab]),
    PublicCommandSpec::new(&["tab", "focus"], "gmux tab focus <tab_id>").args(&[ValueKind::Tab]),
    PublicCommandSpec::new(&["tab", "rename"], "gmux tab rename <tab_id> <label>").args(&[ValueKind::Tab]).rest(ValueKind::Text),
    PublicCommandSpec::new(&["tab", "close"], "gmux tab close <tab_id>").args(&[ValueKind::Tab]),
    PublicCommandSpec::new(&["tab", "last"], "gmux tab last"),
    PublicCommandSpec::new(&["tab", "move"], "gmux tab move [-s tab] -t number").options(MOVE_TAB_OPTIONS),
    PublicCommandSpec::new(&["tab", "layout"], "gmux tab layout [-t tab] <even-horizontal|even-vertical|main-vertical|tiled>").options(TAB_TARGET_OPTIONS).args(&[ValueKind::Layout]),
    PublicCommandSpec::new(&["tab", "synchronize"], "gmux tab synchronize [-t tab] [on|off]").options(TAB_TARGET_OPTIONS).args(&[ValueKind::OnOff]),
    PublicCommandSpec::new(&["pane"], "gmux pane <subcommand>"),
    PublicCommandSpec::new(&["pane", "list"], "gmux pane list"),
    PublicCommandSpec::new(&["pane", "get"], "gmux pane get <pane_id>").args(&[ValueKind::Pane]),
    PublicCommandSpec::new(
        &["pane", "read"],
        "gmux pane read <pane_id> [--source visible|recent|recent-unwrapped] [--lines N|-] [--format text|ansi] [--ansi] [--raw]",
    ).options(PANE_READ_OPTIONS).args(&[ValueKind::Pane]),
    PublicCommandSpec::new(&["pane", "rename"], "gmux pane rename <pane_id> <label>|--clear").options(PANE_RENAME_OPTIONS).args(&[ValueKind::Pane]).rest(ValueKind::Text),
    PublicCommandSpec::new(
        &["pane", "split"],
        "gmux pane split <pane_id> --direction right|down [--cwd PATH] [--focus] [--no-focus] [command ...]",
    ).options(PANE_SPLIT_OPTIONS).args(&[ValueKind::Pane]).rest(ValueKind::Opaque),
    PublicCommandSpec::new(
        &["pane", "popup"],
        "gmux pane popup <pane_id> [--width N|N%] [--height N|N%] [--x N|N%|C] [--y N|N%|C] [--cwd PATH] [--focus] [--no-focus] [command ...]",
    ).options(PANE_POPUP_OPTIONS).args(&[ValueKind::Pane]).rest(ValueKind::Opaque),
    PublicCommandSpec::new(&["pane", "close"], "gmux pane close <pane_id>").args(&[ValueKind::Pane]),
    PublicCommandSpec::new(&["pane", "send-text"], "gmux pane send-text <pane_id> <text>").args(&[ValueKind::Pane]).rest(ValueKind::Text),
    PublicCommandSpec::new(&["pane", "send-keys"], "gmux pane send-keys <pane_id> <key> [key ...]").args(&[ValueKind::Pane]).rest(ValueKind::Key),
    PublicCommandSpec::new(&["pane", "run"], "gmux pane run <pane_id> <command>").args(&[ValueKind::Pane]).rest(ValueKind::Text),
    PublicCommandSpec::new(&["pane", "last"], "gmux pane last"),
    PublicCommandSpec::new(&["pane", "zoom"], "gmux pane zoom [-t pane] [--on|--off]").options(ZOOM_PANE_OPTIONS),
    PublicCommandSpec::new(&["pane", "swap"], "gmux pane swap [-s pane] [-t pane] [-U|-D]").options(SWAP_PANE_OPTIONS),
    PublicCommandSpec::new(&["pane", "join"], "gmux pane join -s pane [-t pane] [-h|-v] [-d]").options(JOIN_PANE_OPTIONS),
    PublicCommandSpec::new(&["pane", "break"], "gmux pane break [-s pane] [-n name] [-d]").options(BREAK_PANE_OPTIONS),
    PublicCommandSpec::new(&["buffer"], "gmux buffer <subcommand>").notes(&["set takes the text from stdin when it is -"]),
    PublicCommandSpec::new(&["buffer", "list"], "gmux buffer list"),
    PublicCommandSpec::new(&["buffer", "show"], "gmux buffer show [-b buffer]").options(BUFFER_OPTIONS),
    PublicCommandSpec::new(&["buffer", "set"], "gmux buffer set [-b buffer] <text>|-").options(BUFFER_OPTIONS).rest(ValueKind::Opaque),
    PublicCommandSpec::new(&["buffer", "delete"], "gmux buffer delete [-b buffer]").options(BUFFER_OPTIONS),
    PublicCommandSpec::new(&["buffer", "paste"], "gmux buffer paste [-b buffer] [-t pane]").options(PASTE_BUFFER_OPTIONS),
    PublicCommandSpec::new(&["terminal"], "gmux terminal <subcommand>").notes(&["detach from direct attach with ctrl+b d; send literal ctrl+b with ctrl+b ctrl+b"]),
    PublicCommandSpec::new(&["terminal", "attach"], "gmux terminal attach <terminal_id> [--takeover]").options(TERMINAL_ATTACH_OPTIONS).args(&[ValueKind::Terminal]),
    PublicCommandSpec::new(&["wait"], "gmux wait <subcommand>"),
    PublicCommandSpec::new(
        &["wait", "output"],
        "gmux wait output <pane_id> --match <text> [--source visible|recent|recent-unwrapped] [--lines N] [--timeout MS] [--regex] [--raw]",
    ).options(WAIT_OUTPUT_OPTIONS).args(&[ValueKind::Pane]),
    PublicCommandSpec::new(&["config"], "gmux config <subcommand>"),
    PublicCommandSpec::new(&["config", "reset-keys"], "gmux config reset-keys"),
    PublicCommandSpec::new(&["list-tabs"], "gmux list-tabs"),
    PublicCommandSpec::new(
        &["new-tab"],
        "gmux new-tab [-n name] [-c cwd] [--label TEXT] [--focus|--no-focus] [command ...]",
    ).options(NEW_TAB_OPTIONS).rest(ValueKind::Opaque),
    PublicCommandSpec::new(&["select-tab"], "gmux select-tab -t tab").options(TAB_TARGET_OPTIONS).args(&[ValueKind::Tab]),
    PublicCommandSpec::new(&["rename-tab"], "gmux rename-tab -t tab <name>").options(TAB_TARGET_OPTIONS).rest(ValueKind::Text),
    PublicCommandSpec::new(&["kill-tab"], "gmux kill-tab [-t tab]").options(TAB_TARGET_OPTIONS).args(&[ValueKind::Tab]),
    PublicCommandSpec::new(
        &["capture-pane"],
        "gmux capture-pane [-t pane] [-S lines|-] [-e|--ansi] [--raw] [--source visible|recent|recent-unwrapped] [--format text|ansi]",
    ).options(CAPTURE_PANE_OPTIONS),
    PublicCommandSpec::new(&["select-pane"], "gmux select-pane [-L|-R|-U|-D|-t pane]").options(SELECT_PANE_OPTIONS).args(&[ValueKind::Pane]),
    PublicCommandSpec::new(&["resize-pane"], "gmux resize-pane [-L|-R|-U|-D [N]] [--amount N] | -Z [-t pane]").options(RESIZE_PANE_OPTIONS).args(&[ValueKind::Opaque]),
    PublicCommandSpec::new(&["send-text"], "gmux send-text [-t pane] <text>").options(PANE_TARGET_OPTIONS).rest(ValueKind::Text),
    PublicCommandSpec::new(&["send-keys"], "gmux send-keys [-t pane] <key> [key ...]").options(PANE_TARGET_OPTIONS).rest(ValueKind::Key),
    PublicCommandSpec::new(
        &["split-pane"],
        "gmux split-pane [-t pane] [-h|-v|--direction right|down] [-c|--cwd PATH] [--focus|--no-focus] [command ...]",
    ).options(SPLIT_PANE_OPTIONS).rest(ValueKind::Opaque),
    PublicCommandSpec::new(&["kill-pane"], "gmux kill-pane [-t pane]").options(PANE_TARGET_OPTIONS).args(&[ValueKind::Pane]),
    PublicCommandSpec::new(&["last-pane"], "gmux last-pane"),
    PublicCommandSpec::new(&["swap-pane"], "gmux swap-pane [-s pane] [-t pane] [-U|-D]").options(SWAP_PANE_OPTIONS),
    PublicCommandSpec::new(&["join-pane"], "gmux join-pane -s pane [-t pane] [-h|-v] [-d]").options(JOIN_PANE_OPTIONS),
    PublicCommandSpec::new(&["break-pane"], "gmux break-pane [-s pane] [-n name] [-d]").options(BREAK_PANE_OPTIONS),
    PublicCommandSpec::new(&["last-tab"], "gmux last-tab"),
    PublicCommandSpec::new(&["move-tab"], "gmux move-tab [-s tab] -t number").options(MOVE_TAB_OPTIONS),
    PublicCommandSpec::new(&["select-layout"], "gmux select-layout [-t tab] <even-horizontal|even-vertical|main-vertical|tiled>").options(TAB_TARGET_OPTIONS).args(&[ValueKind::Layout]),
    PublicCommandSpec::new(&["synchronize-panes"], "gmux synchronize-panes [-t tab] [on|off]").options(TAB_TARGET_OPTIONS).args(&[ValueKind::OnOff]),
    PublicCommandSpec::new(&["list-buffers"], "gmux list-buffers"),
    PublicCommandSpec::new(&["show-buffer"], "gmux show-buffer [-b buffer]").options(BUFFER_OPTIONS),
    PublicCommandSpec::new(&["set-buffer"], "gmux set-buffer [-b buffer] <text>|-").options(BUFFER_OPTIONS).rest(ValueKind::Opaque),
    PublicCommandSpec::new(&["delete-buffer"], "gmux delete-buffer [-b buffer]").options(BUFFER_OPTIONS),
    PublicCommandSpec::new(&["paste-buffer"], "gmux paste-buffer [-b buffer] [-t pane]").options(PASTE_BUFFER_OPTIONS),
    PublicCommandSpec::new(&["completions"], "gmux completions <bash|zsh|fish>").args(&[ValueKind::Shell]),
    PublicCommandSpec::new(&["completion"], "gmux completion <bash|zsh|fish>").args(&[ValueKind::Shell]),
];

pub(crate) const SESSION_COMMANDS: &[CommandSpec] = &[
    CommandSpec::new("list", "List sessions"),
    CommandSpec::new("attach", "Attach to a session"),
    CommandSpec::new("stop", "Stop a session"),
    CommandSpec::new("rename", "Rename a stopped session"),
    CommandSpec::new("delete", "Delete a stopped session"),
    CommandSpec::new("help", "Show session help"),
];

pub(crate) const SERVER_COMMANDS: &[CommandSpec] = &[
    CommandSpec::new("stop", "Stop the server"),
    CommandSpec::new("live-handoff", "Hand off live panes"),
    CommandSpec::new("reload-config", "Reload config.toml"),
    CommandSpec::new("help", "Show server help"),
];

pub(crate) const TAB_COMMANDS: &[CommandSpec] = &[
    CommandSpec::new("list", "List tabs"),
    CommandSpec::new("create", "Create a tab"),
    CommandSpec::new("get", "Show tab details"),
    CommandSpec::new("focus", "Focus a tab"),
    CommandSpec::new("rename", "Rename a tab"),
    CommandSpec::new("close", "Close a tab"),
    CommandSpec::new("last", "Focus the previously used tab"),
    CommandSpec::new("move", "Move a tab to another position"),
    CommandSpec::new("layout", "Arrange the tab's panes"),
    CommandSpec::new("synchronize", "Type into all panes of the tab"),
    CommandSpec::new("help", "Show tab help"),
];

pub(crate) const PANE_COMMANDS: &[CommandSpec] = &[
    CommandSpec::new("list", "List panes"),
    CommandSpec::new("get", "Show pane details"),
    CommandSpec::new("read", "Read pane output"),
    CommandSpec::new("rename", "Rename a pane"),
    CommandSpec::new("split", "Split a pane"),
    CommandSpec::new("popup", "Open a floating popup pane"),
    CommandSpec::new("close", "Close a pane"),
    CommandSpec::new("send-text", "Send literal text"),
    CommandSpec::new("send-keys", "Send key names"),
    CommandSpec::new("run", "Run command in pane"),
    CommandSpec::new("last", "Focus the previously focused pane"),
    CommandSpec::new("zoom", "Zoom or unzoom a pane"),
    CommandSpec::new("swap", "Swap two panes"),
    CommandSpec::new("join", "Move a pane next to another"),
    CommandSpec::new("break", "Move a pane to a new tab"),
    CommandSpec::new("help", "Show pane help"),
];

pub(crate) const WAIT_COMMANDS: &[CommandSpec] = &[
    CommandSpec::new("output", "Wait for pane output"),
    CommandSpec::new("help", "Show wait help"),
];

pub(crate) const TERMINAL_COMMANDS: &[CommandSpec] = &[
    CommandSpec::new("attach", "Attach directly to terminal"),
    CommandSpec::new("help", "Show terminal help"),
];

pub(crate) const CONFIG_COMMANDS: &[CommandSpec] = &[
    CommandSpec::new("reset-keys", "Remove custom keybindings"),
    CommandSpec::new("help", "Show config help"),
];

pub(crate) const BUFFER_COMMANDS: &[CommandSpec] = &[
    CommandSpec::new("list", "List paste buffers"),
    CommandSpec::new("show", "Print a paste buffer"),
    CommandSpec::new("set", "Store text in a paste buffer"),
    CommandSpec::new("delete", "Delete a paste buffer"),
    CommandSpec::new("paste", "Paste a buffer into a pane"),
    CommandSpec::new("help", "Show buffer help"),
];

pub(crate) const STATUS_COMMANDS: &[CommandSpec] = &[
    CommandSpec::new("server", "Show server status"),
    CommandSpec::new("client", "Show client status"),
];

pub(crate) const SHELL_COMMANDS: &[CommandSpec] = &[
    CommandSpec::new("bash", "Generate bash completions"),
    CommandSpec::new("zsh", "Generate zsh completions"),
    CommandSpec::new("fish", "Generate fish completions"),
];

pub(crate) const GLOBAL_OPTIONS: &[OptionSpec] = &[
    OptionSpec::flag(&["--no-session"], "Run without persistent session"),
    GLOBAL_SESSION_OPTION,
    OptionSpec::value(&["--remote"], "Attach through SSH", ValueKind::Opaque),
    OptionSpec::value(
        &["--remote-keybindings"],
        "Remote keybinding mode",
        ValueKind::RemoteKeybindings,
    ),
    OptionSpec::flag(&["--handoff"], "Opt into live handoff"),
    OptionSpec::flag(&["--default-config"], "Print default config"),
    OptionSpec::flag(&["--version", "-V"], "Print version"),
    OptionSpec::flag(&["--help", "-h"], "Show help"),
];

pub(crate) const JSON_OPTIONS: &[OptionSpec] = &[OptionSpec::flag(&["--json"], "Print JSON")];

pub(crate) const SESSION_NAME_OPTIONS: &[OptionSpec] = &[OptionSpec::value(
    &["-s", "--session"],
    "Name the session",
    ValueKind::Session,
)];

pub(crate) const ATTACH_OPTIONS: &[OptionSpec] = &[
    OptionSpec::value(&["-t", "--target"], "Target session", ValueKind::Session),
    READ_ONLY_OPTION,
    DETACH_OTHERS_OPTION,
];

pub(crate) const SESSION_ATTACH_OPTIONS: &[OptionSpec] = &[READ_ONLY_OPTION, DETACH_OTHERS_OPTION];

const READ_ONLY_OPTION: OptionSpec = OptionSpec::flag(
    &["-r", "--read-only"],
    "Watch without sending input or changing the size",
);

const DETACH_OTHERS_OPTION: OptionSpec =
    OptionSpec::flag(&["-d", "--detach-others"], "Detach the other clients");

pub(crate) const KILL_SESSION_OPTIONS: &[OptionSpec] = &[
    OptionSpec::value(&["-t", "--target"], "Target session", ValueKind::Session),
    OptionSpec::flag(&["--json"], "Print JSON"),
];

pub(crate) const TAB_CREATE_OPTIONS: &[OptionSpec] = &[
    OptionSpec::value(&["--cwd"], "Working directory", ValueKind::Opaque),
    OptionSpec::value(&["--label"], "Tab label", ValueKind::Opaque),
    OptionSpec::flag(&["--focus"], "Focus created tab"),
    OptionSpec::flag(&["--no-focus"], "Leave focus unchanged"),
];

pub(crate) const NEW_TAB_OPTIONS: &[OptionSpec] = &[
    OptionSpec::value(&["-n", "--name"], "Tab name", ValueKind::Opaque),
    OptionSpec::value(&["-c", "--cwd"], "Working directory", ValueKind::Opaque),
    OptionSpec::value(&["--label"], "Tab label", ValueKind::Opaque),
    OptionSpec::flag(&["--focus"], "Focus created tab"),
    OptionSpec::flag(&["--no-focus"], "Leave focus unchanged"),
];

pub(crate) const TAB_TARGET_OPTIONS: &[OptionSpec] = &[OptionSpec::value(
    &["-t", "--target"],
    "Target tab",
    ValueKind::Tab,
)];

pub(crate) const PANE_TARGET_OPTIONS: &[OptionSpec] = &[OptionSpec::value(
    &["-t", "--target"],
    "Target pane",
    ValueKind::Pane,
)];

pub(crate) const PANE_READ_OPTIONS: &[OptionSpec] = &[
    OptionSpec::value(&["--source"], "Read source", ValueKind::ReadSource),
    OptionSpec::value(&["--lines"], "Number of lines", ValueKind::Opaque),
    OptionSpec::value(&["--format"], "Output format", ValueKind::ReadFormat),
    OptionSpec::flag(&["--ansi"], "ANSI format"),
    OptionSpec::flag(&["--raw"], "Raw ANSI output"),
];

pub(crate) const PANE_RENAME_OPTIONS: &[OptionSpec] =
    &[OptionSpec::flag(&["--clear"], "Clear manual label")];

pub(crate) const PANE_SPLIT_OPTIONS: &[OptionSpec] = &[
    OptionSpec::value(
        &["--direction"],
        "Split direction",
        ValueKind::SplitDirection,
    ),
    OptionSpec::value(&["--cwd"], "Working directory", ValueKind::Opaque),
    OptionSpec::flag(&["--focus"], "Focus new pane"),
    OptionSpec::flag(&["--no-focus"], "Leave focus unchanged"),
];

pub(crate) const PANE_POPUP_OPTIONS: &[OptionSpec] = &[
    OptionSpec::value(&["--cwd"], "Working directory", ValueKind::Opaque),
    OptionSpec::value(&["--width"], "Popup width", ValueKind::Opaque),
    OptionSpec::value(&["--height"], "Popup height", ValueKind::Opaque),
    OptionSpec::value(&["--x"], "Popup x position", ValueKind::Opaque),
    OptionSpec::value(&["--y"], "Popup y position", ValueKind::Opaque),
    OptionSpec::flag(&["--focus"], "Focus popup pane"),
    OptionSpec::flag(&["--no-focus"], "Leave focus unchanged"),
];

pub(crate) const CAPTURE_PANE_OPTIONS: &[OptionSpec] = &[
    OptionSpec::value(&["-t", "--target"], "Target pane", ValueKind::Pane),
    OptionSpec::value(&["-S", "--lines"], "Number of lines", ValueKind::Opaque),
    OptionSpec::flag(&["-e", "--ansi"], "Include ANSI escapes"),
    OptionSpec::flag(&["--raw"], "Do not strip ANSI escapes"),
    OptionSpec::value(&["--source"], "Read source", ValueKind::ReadSource),
    OptionSpec::value(&["--format"], "Output format", ValueKind::ReadFormat),
];

pub(crate) const SELECT_PANE_OPTIONS: &[OptionSpec] = &[
    OptionSpec::value(&["-t", "--target"], "Target pane", ValueKind::Pane),
    OptionSpec::flag(&["-L", "--left"], "Left pane"),
    OptionSpec::flag(&["-R", "--right"], "Right pane"),
    OptionSpec::flag(&["-U", "--up"], "Up pane"),
    OptionSpec::flag(&["-D", "--down"], "Down pane"),
];

pub(crate) const RESIZE_PANE_OPTIONS: &[OptionSpec] = &[
    OptionSpec::flag(&["-Z", "--zoom"], "Zoom or unzoom the pane"),
    OptionSpec::value(&["-t", "--target"], "Pane to zoom", ValueKind::Pane),
    OptionSpec::flag(&["-L", "--left"], "Resize left"),
    OptionSpec::flag(&["-R", "--right"], "Resize right"),
    OptionSpec::flag(&["-U", "--up"], "Resize up"),
    OptionSpec::flag(&["-D", "--down"], "Resize down"),
    OptionSpec::value(
        &["--direction"],
        "Resize direction",
        ValueKind::PaneDirection,
    ),
    OptionSpec::value(&["--amount"], "Resize amount", ValueKind::Opaque),
];

pub(crate) const SPLIT_PANE_OPTIONS: &[OptionSpec] = &[
    OptionSpec::value(&["-t", "--target"], "Target pane", ValueKind::Pane),
    OptionSpec::flag(&["-h", "--horizontal"], "Horizontal split"),
    OptionSpec::flag(&["-v", "--vertical"], "Vertical split"),
    OptionSpec::value(
        &["--direction"],
        "Split direction",
        ValueKind::SplitDirection,
    ),
    OptionSpec::value(&["-c", "--cwd"], "Working directory", ValueKind::Opaque),
    OptionSpec::flag(&["--focus"], "Focus new pane"),
    OptionSpec::flag(&["--no-focus"], "Leave focus unchanged"),
];

const BUFFER_OPTION: OptionSpec = OptionSpec::value(
    &["-b", "--buffer"],
    "Buffer name; the newest if missing",
    ValueKind::Buffer,
);

pub(crate) const BUFFER_OPTIONS: &[OptionSpec] = &[BUFFER_OPTION];

pub(crate) const PASTE_BUFFER_OPTIONS: &[OptionSpec] = &[
    BUFFER_OPTION,
    OptionSpec::value(&["-t", "--target"], "Target pane", ValueKind::Pane),
];

pub(crate) const ZOOM_PANE_OPTIONS: &[OptionSpec] = &[
    OptionSpec::value(&["-t", "--target"], "Target pane", ValueKind::Pane),
    OptionSpec::flag(&["--on"], "Zoom even if already zoomed"),
    OptionSpec::flag(&["--off"], "Unzoom"),
];

pub(crate) const SWAP_PANE_OPTIONS: &[OptionSpec] = &[
    OptionSpec::value(&["-s", "--source"], "First pane", ValueKind::Pane),
    OptionSpec::value(&["-t", "--target"], "Second pane", ValueKind::Pane),
    OptionSpec::flag(&["-U", "--previous"], "Swap with the pane before"),
    OptionSpec::flag(&["-D", "--next"], "Swap with the pane after"),
];

pub(crate) const JOIN_PANE_OPTIONS: &[OptionSpec] = &[
    OptionSpec::value(&["-s", "--source"], "Pane to move", ValueKind::Pane),
    OptionSpec::value(&["-t", "--target"], "Pane to split", ValueKind::Pane),
    OptionSpec::flag(&["-h", "--horizontal"], "Place it on the right"),
    OptionSpec::flag(&["-v", "--vertical"], "Place it below"),
    OptionSpec::flag(&["-d", "--no-focus"], "Leave focus unchanged"),
];

pub(crate) const BREAK_PANE_OPTIONS: &[OptionSpec] = &[
    OptionSpec::value(&["-s", "--source"], "Pane to move", ValueKind::Pane),
    OptionSpec::value(&["-n", "--name"], "Tab name", ValueKind::Opaque),
    OptionSpec::flag(&["-d", "--no-focus"], "Leave focus unchanged"),
];

pub(crate) const MOVE_TAB_OPTIONS: &[OptionSpec] = &[
    OptionSpec::value(&["-s", "--source"], "Tab to move", ValueKind::Tab),
    OptionSpec::value(&["-t", "--target"], "New tab number", ValueKind::Opaque),
];

pub(crate) const SERVER_LIVE_HANDOFF_OPTIONS: &[OptionSpec] = &[
    OptionSpec::flag(&["--all-sessions"], "Hand off every running session"),
    OptionSpec::value(&["--import-exe"], "Executable to import", ValueKind::Opaque),
    OptionSpec::value(
        &["--expected-protocol"],
        "Expected protocol",
        ValueKind::Opaque,
    ),
    OptionSpec::value(
        &["--expected-version"],
        "Expected version",
        ValueKind::Opaque,
    ),
];

pub(crate) const WAIT_OUTPUT_OPTIONS: &[OptionSpec] = &[
    OptionSpec::value(&["--match"], "Text to wait for", ValueKind::Opaque),
    OptionSpec::value(&["--source"], "Read source", ValueKind::ReadSource),
    OptionSpec::value(&["--lines"], "Number of lines", ValueKind::Opaque),
    OptionSpec::value(&["--timeout"], "Timeout in ms", ValueKind::Opaque),
    OptionSpec::flag(&["--regex"], "Treat match as regex"),
    OptionSpec::flag(&["--raw"], "Do not strip ANSI escapes"),
];

pub(crate) const TERMINAL_ATTACH_OPTIONS: &[OptionSpec] = &[OptionSpec::flag(
    &["--takeover"],
    "Take over existing client",
)];

pub(crate) const COMMAND_GLOBAL_OPTIONS: &[OptionSpec] = &[GLOBAL_SESSION_OPTION, HELP_OPTION];

impl CommandSpec {
    pub(crate) const fn new(name: &'static str, description: &'static str) -> Self {
        Self { name, description }
    }
}

impl PublicCommandSpec {
    pub(crate) const fn new(path: &'static [&'static str], usage: &'static str) -> Self {
        Self {
            path,
            usage,
            options: &[],
            args: &[],
            rest: None,
            notes: &[],
        }
    }

    const fn options(mut self, options: &'static [OptionSpec]) -> Self {
        self.options = options;
        self
    }

    const fn args(mut self, args: &'static [ValueKind]) -> Self {
        self.args = args;
        self
    }

    const fn rest(mut self, rest: ValueKind) -> Self {
        self.rest = Some(rest);
        self
    }

    const fn notes(mut self, notes: &'static [&'static str]) -> Self {
        self.notes = notes;
        self
    }

    pub(crate) fn option(&self, name: &str) -> Option<&'static OptionSpec> {
        self.options
            .iter()
            .find(|option| option.names.contains(&name))
    }
}

/// The command that `words` starts with, and how many words name it.
pub(crate) fn resolve(words: &[String]) -> Option<(&'static PublicCommandSpec, usize)> {
    PUBLIC_COMMANDS
        .iter()
        .filter(|command| {
            command.path.len() <= words.len()
                && command
                    .path
                    .iter()
                    .zip(words)
                    .all(|(part, word)| part == word)
        })
        .max_by_key(|command| command.path.len())
        .map(|command| (command, command.path.len()))
}

/// Names and descriptions of a group's subcommands.
pub(crate) fn subcommand_list(group: &PublicCommandSpec) -> &'static [CommandSpec] {
    match group.path {
        ["session"] => SESSION_COMMANDS,
        ["server"] => SERVER_COMMANDS,
        ["status"] => STATUS_COMMANDS,
        ["tab"] => TAB_COMMANDS,
        ["pane"] => PANE_COMMANDS,
        ["buffer"] => BUFFER_COMMANDS,
        ["wait"] => WAIT_COMMANDS,
        ["terminal"] => TERMINAL_COMMANDS,
        ["config"] => CONFIG_COMMANDS,
        _ => &[],
    }
}

pub(crate) fn command(path: &str) -> Option<&'static PublicCommandSpec> {
    PUBLIC_COMMANDS
        .iter()
        .find(|command| command.path.iter().copied().eq(path.split(' ')))
}

pub(crate) fn subcommands(
    group: &PublicCommandSpec,
) -> impl Iterator<Item = &'static PublicCommandSpec> {
    let path = group.path;
    PUBLIC_COMMANDS
        .iter()
        .filter(move |command| command.path.len() > path.len() && command.path.starts_with(path))
}

pub(crate) fn is_top_level_command(name: &str) -> bool {
    TOP_LEVEL_COMMANDS
        .iter()
        .any(|command| command.name == name)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn top_level_command_names_are_unique() {
        let mut names = HashSet::new();
        for command in TOP_LEVEL_COMMANDS {
            assert!(
                names.insert(command.name),
                "duplicate command {}",
                command.name
            );
        }
    }

    #[test]
    fn shared_top_level_recognition_includes_terminal() {
        assert!(is_top_level_command("terminal"));
        assert!(!is_top_level_command("remote-client-bridge"));
    }

    #[test]
    fn public_command_metadata_is_complete() {
        let mut paths = HashSet::new();
        for command in PUBLIC_COMMANDS {
            assert!(!command.path.is_empty(), "public command path is empty");
            assert!(
                !command.usage.is_empty(),
                "missing usage for {:?}",
                command.path
            );
            assert!(
                paths.insert(command.path),
                "duplicate public command path {:?}",
                command.path
            );
        }
    }

    #[test]
    fn command_lists_have_public_metadata() {
        for command in TOP_LEVEL_COMMANDS {
            assert_public_path(&[command.name]);
        }
        for group in PUBLIC_COMMANDS {
            let listed: HashSet<_> = subcommand_list(group)
                .iter()
                .map(|command| command.name)
                .filter(|name| *name != "help")
                .collect();
            let public: HashSet<_> = subcommands(group).map(|command| command.path[1]).collect();
            assert_eq!(listed, public, "subcommands of {:?}", group.path);
        }
    }

    fn assert_public_path(path: &[&str]) {
        assert!(
            PUBLIC_COMMANDS.iter().any(|command| command.path == path),
            "missing public command metadata for {path:?}"
        );
    }
}
