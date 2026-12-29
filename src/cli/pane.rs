use std::io::Write;

use crate::api::schema::{
    Method, PaneListParams, PanePopupParams, PaneReadParams, PaneRenameParams, PaneSendInputParams,
    PaneSendKeysParams, PaneSendTextParams, PaneSplitParams, PaneTarget, ReadFormat, ReadSource,
    Request,
};

pub(super) fn run_pane_command(args: &[String]) -> std::io::Result<i32> {
    let Some(subcommand) = args.first().map(|arg| arg.as_str()) else {
        return Ok(super::print_group_help("pane"));
    };

    match subcommand {
        "list" => pane_list(&args[1..]),
        "get" => pane_get(&args[1..]),
        "read" => pane_read(&args[1..]),
        "rename" => pane_rename(&args[1..]),
        "split" => pane_split(&args[1..]),
        "popup" => pane_popup(&args[1..]),
        "close" => pane_close(&args[1..]),
        "send-text" => pane_send_text(&args[1..]),
        "send-keys" => pane_send_keys(&args[1..]),
        "run" => pane_run(&args[1..]),
        "last" => super::arrange::last_pane(),
        "zoom" => super::arrange::zoom_pane(&args[1..]),
        "swap" => super::arrange::swap_pane(&args[1..]),
        "join" => super::arrange::join_pane(&args[1..]),
        "break" => super::arrange::break_pane(&args[1..]),
        _ => Ok(super::print_group_help("pane")),
    }
}

fn pane_list(args: &[String]) -> std::io::Result<i32> {
    if let Some(other) = args.first() {
        eprintln!("unknown option: {other}");
        return Ok(2);
    }

    super::print_response(&super::send_request(&Request {
        id: "cli:pane:list".into(),
        method: Method::PaneList(PaneListParams::default()),
    })?)
}

fn pane_get(args: &[String]) -> std::io::Result<i32> {
    let Some(raw_pane_id) = args.first() else {
        super::print_usage("pane get");
        return Ok(2);
    };
    if args.len() != 1 {
        super::print_usage("pane get");
        return Ok(2);
    }

    super::print_response(&super::send_request(&Request {
        id: "cli:pane:get".into(),
        method: Method::PaneGet(PaneTarget {
            pane_id: super::normalize_pane_id(raw_pane_id),
        }),
    })?)
}

fn pane_rename(args: &[String]) -> std::io::Result<i32> {
    let Some(raw_pane_id) = args.first() else {
        super::print_usage("pane rename");
        return Ok(2);
    };
    if args.len() < 2 {
        super::print_usage("pane rename");
        return Ok(2);
    }
    let label = if args.len() == 2 && args[1] == "--clear" {
        None
    } else {
        Some(args[1..].join(" "))
    };

    super::print_response(&super::send_request(&Request {
        id: "cli:pane:rename".into(),
        method: Method::PaneRename(PaneRenameParams {
            pane_id: super::normalize_pane_id(raw_pane_id),
            label,
        }),
    })?)
}

fn pane_read(args: &[String]) -> std::io::Result<i32> {
    let Some(raw_pane_id) = args.first() else {
        super::print_usage("pane read");
        return Ok(2);
    };

    let pane_id = super::normalize_pane_id(raw_pane_id);
    let mut source = ReadSource::Recent;
    let mut lines = None;
    let mut format = ReadFormat::Text;
    let mut strip_ansi = true;

    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--source" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --source");
                    return Ok(2);
                };
                source = super::parse_read_source(value)?;
                index += 2;
            }
            "--lines" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --lines");
                    return Ok(2);
                };
                lines = Some(match value.as_str() {
                    "-" => u32::MAX,
                    _ => super::parse_u32_flag("--lines", value)?,
                });
                index += 2;
            }
            "--format" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --format");
                    return Ok(2);
                };
                format = super::parse_read_format(value)?;
                index += 2;
            }
            "--ansi" => {
                format = ReadFormat::Ansi;
                index += 1;
            }
            "--raw" => {
                format = ReadFormat::Ansi;
                strip_ansi = false;
                index += 1;
            }
            other => {
                eprintln!("unknown option: {other}");
                return Ok(2);
            }
        }
    }

    let response = super::send_request(&Request {
        id: "cli:pane:read".into(),
        method: Method::PaneRead(PaneReadParams {
            pane_id,
            source,
            lines,
            format,
            strip_ansi,
        }),
    })?;

    if let Some(error) = response.get("error") {
        eprintln!("{}", serde_json::to_string(error).unwrap());
        return Ok(1);
    }

    if let Some(text) = response["result"]["read"]["text"].as_str() {
        // `gmux capture-pane | head` closes the pipe early.
        if let Err(err) = std::io::stdout().lock().write_all(text.as_bytes()) {
            if err.kind() != std::io::ErrorKind::BrokenPipe {
                return Err(err);
            }
        }
    }
    Ok(0)
}

fn pane_split(args: &[String]) -> std::io::Result<i32> {
    let Some(raw_pane_id) = args.first() else {
        super::print_usage("pane split");
        return Ok(2);
    };

    let pane_id = super::normalize_pane_id(raw_pane_id);
    let mut direction = None;
    let mut cwd = None;
    let mut focus = false;
    let mut command = Vec::new();

    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--direction" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --direction");
                    return Ok(2);
                };
                direction = Some(super::parse_split_direction(value)?);
                index += 2;
            }
            "--cwd" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --cwd");
                    return Ok(2);
                };
                cwd = Some(value.clone());
                index += 2;
            }
            "--focus" => {
                focus = true;
                index += 1;
            }
            "--no-focus" => {
                focus = false;
                index += 1;
            }
            "--" => {
                command.extend(args[index + 1..].iter().cloned());
                break;
            }
            other if other.starts_with('-') => {
                eprintln!("unknown option: {other}");
                return Ok(2);
            }
            _ => {
                command.extend(args[index..].iter().cloned());
                break;
            }
        }
    }

    let Some(direction) = direction else {
        eprintln!("missing required --direction");
        return Ok(2);
    };

    super::print_response(&super::send_request(&Request {
        id: "cli:pane:split".into(),
        method: Method::PaneSplit(PaneSplitParams {
            target_pane_id: pane_id,
            direction,
            cwd,
            focus,
            command: (!command.is_empty()).then(|| command.join(" ")),
        }),
    })?)
}

fn pane_popup(args: &[String]) -> std::io::Result<i32> {
    let Some(raw_pane_id) = args.first() else {
        super::print_usage("pane popup");
        return Ok(2);
    };

    let pane_id = super::normalize_pane_id(raw_pane_id);
    let mut cwd = None;
    let mut focus = true;
    let mut width = None;
    let mut height = None;
    let mut x = None;
    let mut y = None;
    let mut command = Vec::new();

    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--cwd" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --cwd");
                    return Ok(2);
                };
                cwd = Some(value.clone());
                index += 2;
            }
            "--width" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --width");
                    return Ok(2);
                };
                width = Some(value.clone());
                index += 2;
            }
            "--height" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --height");
                    return Ok(2);
                };
                height = Some(value.clone());
                index += 2;
            }
            "--x" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --x");
                    return Ok(2);
                };
                x = Some(value.clone());
                index += 2;
            }
            "--y" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --y");
                    return Ok(2);
                };
                y = Some(value.clone());
                index += 2;
            }
            "--focus" => {
                focus = true;
                index += 1;
            }
            "--no-focus" => {
                focus = false;
                index += 1;
            }
            "--" => {
                command.extend(args[index + 1..].iter().cloned());
                break;
            }
            other if other.starts_with('-') => {
                eprintln!("unknown option: {other}");
                return Ok(2);
            }
            _ => {
                command.extend(args[index..].iter().cloned());
                break;
            }
        }
    }

    super::print_response(&super::send_request(&Request {
        id: "cli:pane:popup".into(),
        method: Method::PanePopup(PanePopupParams {
            target_pane_id: pane_id,
            cwd,
            focus,
            command: (!command.is_empty()).then(|| command.join(" ")),
            width,
            height,
            x,
            y,
        }),
    })?)
}

fn pane_close(args: &[String]) -> std::io::Result<i32> {
    let Some(raw_pane_id) = args.first() else {
        super::print_usage("pane close");
        return Ok(2);
    };
    if args.len() != 1 {
        super::print_usage("pane close");
        return Ok(2);
    }

    super::print_response(&super::send_request(&Request {
        id: "cli:pane:close".into(),
        method: Method::PaneClose(PaneTarget {
            pane_id: super::normalize_pane_id(raw_pane_id),
        }),
    })?)
}

fn pane_send_text(args: &[String]) -> std::io::Result<i32> {
    if args.len() < 2 {
        super::print_usage("pane send-text");
        return Ok(2);
    }

    let pane_id = super::normalize_pane_id(&args[0]);
    let text = args[1..].join(" ");
    super::send_ok_request(Method::PaneSendText(PaneSendTextParams { pane_id, text }))
}

fn pane_send_keys(args: &[String]) -> std::io::Result<i32> {
    if args.len() < 2 {
        super::print_usage("pane send-keys");
        return Ok(2);
    }

    let pane_id = super::normalize_pane_id(&args[0]);
    let keys = args[1..].to_vec();
    super::send_ok_request(Method::PaneSendKeys(PaneSendKeysParams { pane_id, keys }))
}

fn pane_run(args: &[String]) -> std::io::Result<i32> {
    if args.len() < 2 {
        super::print_usage("pane run");
        return Ok(2);
    }

    let pane_id = super::normalize_pane_id(&args[0]);
    let text = args[1..].join(" ");
    super::send_ok_request(Method::PaneSendInput(PaneSendInputParams {
        pane_id,
        text,
        keys: vec!["Enter".into()],
    }))
}
