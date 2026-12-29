//! Paste buffer commands. As in `arrange`, native and tmux-style names share
//! their options.

use std::io::Read;

use crate::api::schema::{
    BufferPasteParams, BufferSetParams, BufferTarget, EmptyParams, Method, Request,
};
use crate::app::MAX_PASTE_BUFFER_BYTES;

use super::args::Args;
use super::{normalize_pane_id, spec, usage_error};

pub(super) fn run_buffer_command(args: &[String]) -> std::io::Result<i32> {
    let (subcommand, rest) = args
        .split_first()
        .map_or(("", args), |(subcommand, rest)| (subcommand.as_str(), rest));
    match subcommand {
        "list" => list(),
        "show" => show(rest),
        "set" => set(rest),
        "delete" => delete(rest),
        "paste" => paste(rest),
        _ => Ok(super::print_group_help("buffer")),
    }
}

pub(super) fn list() -> std::io::Result<i32> {
    super::print_response(&send(Method::BufferList(EmptyParams::default()))?)
}

pub(super) fn show(args: &[String]) -> std::io::Result<i32> {
    let response = send(Method::BufferShow(target(args)))?;
    match response["result"]["text"].as_str() {
        Some(text) => super::print_text(text),
        None => super::print_response(&response),
    }
}

pub(super) fn set(args: &[String]) -> std::io::Result<i32> {
    let args = Args::parse_before_text(spec::BUFFER_OPTIONS, args);
    let text = match args.positionals.as_slice() {
        [] => return Err(usage_error("missing text; pass - to read it from stdin")),
        [stdin] if stdin == "-" => read_stdin()?,
        words => words.join(" "),
    };
    super::print_response(&send(Method::BufferSet(BufferSetParams {
        name: args.value("--buffer").map(str::to_string),
        text,
    }))?)
}

pub(super) fn delete(args: &[String]) -> std::io::Result<i32> {
    super::send_ok_request(Method::BufferDelete(target(args)))
}

pub(super) fn paste(args: &[String]) -> std::io::Result<i32> {
    let args = Args::parse(spec::PASTE_BUFFER_OPTIONS, args);
    super::send_ok_request(Method::BufferPaste(BufferPasteParams {
        name: args.value("--buffer").map(str::to_string),
        pane_id: args.value("--target").map(normalize_pane_id),
    }))
}

fn target(args: &[String]) -> BufferTarget {
    BufferTarget {
        name: Args::parse(spec::BUFFER_OPTIONS, args)
            .value("--buffer")
            .map(str::to_string),
    }
}

fn read_stdin() -> std::io::Result<String> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .lock()
        .take(MAX_PASTE_BUFFER_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_PASTE_BUFFER_BYTES {
        return Err(std::io::Error::other(format!(
            "the text is larger than {MAX_PASTE_BUFFER_BYTES} bytes"
        )));
    }
    String::from_utf8(bytes).map_err(|_| std::io::Error::other("the text is not valid UTF-8"))
}

fn send(method: Method) -> std::io::Result<serde_json::Value> {
    super::send_request(&Request {
        id: "cli:buffer".into(),
        method,
    })
}
