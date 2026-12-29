//! Commands that rearrange tabs and panes. Each has a native name, such as
//! `pane swap`, and a tmux-style one, such as `swap-pane`.

use crate::api::schema::{
    EmptyParams, Method, PaneBreakParams, PaneJoinParams, PaneSwapParams, PaneZoomParams, Request,
    SplitDirection, SwapDirection, TabLayoutParams, TabMoveParams, TabSynchronizeParams,
};
use crate::layout::PresetLayout;

use super::args::Args;
use super::{normalize_pane_id, normalize_session_tab_target, spec, usage_error};

pub(super) fn zoom_pane(args: &[String]) -> std::io::Result<i32> {
    let args = Args::parse(spec::ZOOM_PANE_OPTIONS, args);
    let zoomed = match (args.flag("--on"), args.flag("--off")) {
        (true, true) => return Err(usage_error("pass either --on or --off")),
        (on, off) => (on || off).then_some(on),
    };
    zoom(args.value("--target"), zoomed)
}

pub(super) fn zoom(target: Option<&str>, zoomed: Option<bool>) -> std::io::Result<i32> {
    send(Method::PaneZoom(PaneZoomParams {
        pane_id: target.map(normalize_pane_id),
        zoomed,
    }))
}

pub(super) fn swap_pane(args: &[String]) -> std::io::Result<i32> {
    let args = Args::parse(spec::SWAP_PANE_OPTIONS, args);
    let source = args.value("--source").map(normalize_pane_id);
    let target = args.value("--target").map(normalize_pane_id);
    let direction = match (args.flag("--previous"), args.flag("--next")) {
        (true, true) => return Err(usage_error("pass either -U or -D")),
        (true, false) => Some(SwapDirection::Previous),
        (false, true) => Some(SwapDirection::Next),
        (false, false) => None,
    };
    let params = match (direction, source, target) {
        (Some(_), Some(_), Some(_)) => {
            return Err(usage_error("-U and -D take one pane, not two"));
        }
        (Some(_), source, target) => PaneSwapParams {
            pane_id: source.or(target),
            target_pane_id: None,
            direction,
        },
        (None, None, None) => return Err(usage_error("pass -s, -t, -U or -D")),
        // The pane that is not named is the focused one.
        (None, source, Some(target)) => PaneSwapParams {
            pane_id: source,
            target_pane_id: Some(target),
            direction,
        },
        (None, source, None) => PaneSwapParams {
            pane_id: None,
            target_pane_id: source,
            direction,
        },
    };
    send(Method::PaneSwap(params))
}

pub(super) fn join_pane(args: &[String]) -> std::io::Result<i32> {
    let args = Args::parse(spec::JOIN_PANE_OPTIONS, args);
    let Some(source) = args.value("--source") else {
        return Err(usage_error("missing required -s"));
    };
    send(Method::PaneJoin(PaneJoinParams {
        pane_id: normalize_pane_id(source),
        target_pane_id: args.value("--target").map(normalize_pane_id),
        direction: if args.flag("--horizontal") {
            SplitDirection::Right
        } else {
            SplitDirection::Down
        },
        focus: !args.flag("--no-focus"),
    }))
}

pub(super) fn break_pane(args: &[String]) -> std::io::Result<i32> {
    let args = Args::parse(spec::BREAK_PANE_OPTIONS, args);
    send(Method::PaneBreak(PaneBreakParams {
        pane_id: args.value("--source").map(normalize_pane_id),
        label: args.value("--name").map(str::to_string),
        focus: !args.flag("--no-focus"),
    }))
}

pub(super) fn last_pane() -> std::io::Result<i32> {
    send(Method::PaneFocusLast(EmptyParams::default()))
}

pub(super) fn last_tab() -> std::io::Result<i32> {
    send(Method::TabFocusLast(EmptyParams::default()))
}

pub(super) fn move_tab(args: &[String]) -> std::io::Result<i32> {
    let args = Args::parse(spec::MOVE_TAB_OPTIONS, args);
    let Some(position) = args.value("--target") else {
        return Err(usage_error("missing required -t"));
    };
    let position = position
        .parse()
        .map_err(|_| usage_error(format!("invalid value for -t: {position}")))?;
    send(Method::TabMove(TabMoveParams {
        tab_id: args.value("--source").map(normalize_session_tab_target),
        position,
    }))
}

pub(super) fn select_layout(args: &[String]) -> std::io::Result<i32> {
    let args = Args::parse(spec::TAB_TARGET_OPTIONS, args);
    let names = PresetLayout::NAMES.map(|(name, _)| name).join(", ");
    let Some(name) = args.positionals.first() else {
        return Err(usage_error(format!("missing layout: pass one of {names}")));
    };
    let Some(layout) = PresetLayout::from_name(name) else {
        return Err(usage_error(format!(
            "invalid layout: {name}; pass one of {names}"
        )));
    };
    send(Method::TabLayout(TabLayoutParams {
        tab_id: args.value("--target").map(normalize_session_tab_target),
        layout,
    }))
}

pub(super) fn synchronize_panes(args: &[String]) -> std::io::Result<i32> {
    let args = Args::parse(spec::TAB_TARGET_OPTIONS, args);
    let enabled = match args.positionals.first().map(String::as_str) {
        None => None,
        Some("on") => Some(true),
        Some("off") => Some(false),
        Some(other) => {
            return Err(usage_error(format!(
                "invalid value: {other}; pass on or off"
            )))
        }
    };
    send(Method::TabSynchronize(TabSynchronizeParams {
        tab_id: args.value("--target").map(normalize_session_tab_target),
        enabled,
    }))
}

fn send(method: Method) -> std::io::Result<i32> {
    super::print_response(&super::send_request(&Request {
        id: "cli:arrange".into(),
        method,
    })?)
}
