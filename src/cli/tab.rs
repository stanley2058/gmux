use crate::api::schema::{
    Method, Request, TabCreateParams, TabListParams, TabRenameParams, TabTarget,
};

pub(super) fn run_tab_command(args: &[String]) -> std::io::Result<i32> {
    let Some(subcommand) = args.first().map(|arg| arg.as_str()) else {
        return Ok(super::print_group_help("tab"));
    };

    match subcommand {
        "list" => tab_list(&args[1..]),
        "create" => tab_create(&args[1..]),
        "get" => tab_get(&args[1..]),
        "focus" => tab_focus(&args[1..]),
        "rename" => tab_rename(&args[1..]),
        "close" => tab_close(&args[1..]),
        "last" => super::arrange::last_tab(),
        "move" => super::arrange::move_tab(&args[1..]),
        "layout" => super::arrange::select_layout(&args[1..]),
        "synchronize" => super::arrange::synchronize_panes(&args[1..]),
        _ => Ok(super::print_group_help("tab")),
    }
}

fn tab_list(args: &[String]) -> std::io::Result<i32> {
    if let Some(other) = args.first() {
        eprintln!("unknown option: {other}");
        return Ok(2);
    }

    super::print_response(&super::send_request(&Request {
        id: "cli:tab:list".into(),
        method: Method::TabList(TabListParams::default()),
    })?)
}

fn tab_create(args: &[String]) -> std::io::Result<i32> {
    let mut cwd = None;
    let mut focus = false;
    let mut label = None;
    let mut command = Vec::new();

    let mut index = 0;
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
            "--label" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("missing value for --label");
                    return Ok(2);
                };
                label = Some(value.clone());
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
        id: "cli:tab:create".into(),
        method: Method::TabCreate(TabCreateParams {
            cwd,
            focus,
            label,
            command: (!command.is_empty()).then(|| command.join(" ")),
        }),
    })?)
}

fn tab_get(args: &[String]) -> std::io::Result<i32> {
    let Some(raw_tab_id) = args.first() else {
        super::print_usage("tab get");
        return Ok(2);
    };
    if args.len() != 1 {
        super::print_usage("tab get");
        return Ok(2);
    }

    super::print_response(&super::send_request(&Request {
        id: "cli:tab:get".into(),
        method: Method::TabGet(TabTarget {
            tab_id: super::normalize_tab_id(raw_tab_id),
        }),
    })?)
}

fn tab_focus(args: &[String]) -> std::io::Result<i32> {
    let Some(raw_tab_id) = args.first() else {
        super::print_usage("tab focus");
        return Ok(2);
    };
    if args.len() != 1 {
        super::print_usage("tab focus");
        return Ok(2);
    }

    super::print_response(&super::send_request(&Request {
        id: "cli:tab:focus".into(),
        method: Method::TabFocus(TabTarget {
            tab_id: super::normalize_tab_id(raw_tab_id),
        }),
    })?)
}

fn tab_rename(args: &[String]) -> std::io::Result<i32> {
    if args.len() < 2 {
        super::print_usage("tab rename");
        return Ok(2);
    }

    super::print_response(&super::send_request(&Request {
        id: "cli:tab:rename".into(),
        method: Method::TabRename(TabRenameParams {
            tab_id: super::normalize_tab_id(&args[0]),
            label: args[1..].join(" "),
        }),
    })?)
}

fn tab_close(args: &[String]) -> std::io::Result<i32> {
    let Some(raw_tab_id) = args.first() else {
        super::print_usage("tab close");
        return Ok(2);
    };
    if args.len() != 1 {
        super::print_usage("tab close");
        return Ok(2);
    }

    super::print_response(&super::send_request(&Request {
        id: "cli:tab:close".into(),
        method: Method::TabClose(TabTarget {
            tab_id: super::normalize_tab_id(raw_tab_id),
        }),
    })?)
}
