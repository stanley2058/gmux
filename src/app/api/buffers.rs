//! Requests about paste buffers.

use bytes::Bytes;

use crate::api::schema::{
    BufferInfo, BufferPasteParams, BufferSetParams, BufferTarget, ResponseResult,
};
use crate::app::paste_buffers::PasteBuffer;
use crate::app::App;

use super::panes::pane_not_found;
use super::responses::{encode_error, encode_success};

impl App {
    pub(super) fn handle_buffer_list(&mut self, id: String) -> String {
        let buffers = self.state.paste_buffers.iter().map(buffer_info).collect();
        encode_success(id, ResponseResult::BufferList { buffers })
    }

    pub(super) fn handle_buffer_show(&mut self, id: String, params: BufferTarget) -> String {
        match self.state.paste_buffers.get(params.name.as_deref()) {
            Some(buffer) => encode_success(
                id,
                ResponseResult::BufferText {
                    buffer: buffer_info(buffer),
                    text: buffer.text.clone(),
                },
            ),
            None => buffer_not_found(id, params.name),
        }
    }

    pub(super) fn handle_buffer_set(&mut self, id: String, params: BufferSetParams) -> String {
        match self.state.paste_buffers.set(params.name, params.text) {
            Ok(buffer) => encode_success(
                id,
                ResponseResult::BufferInfo {
                    buffer: buffer_info(buffer),
                },
            ),
            Err(err) => encode_error(id, "invalid_buffer", err.to_string()),
        }
    }

    pub(super) fn handle_buffer_delete(&mut self, id: String, params: BufferTarget) -> String {
        let name = self
            .state
            .paste_buffers
            .get(params.name.as_deref())
            .map(|buffer| buffer.name.clone());
        match name {
            Some(name) => {
                self.state.delete_paste_buffer(&name);
                encode_success(id, ResponseResult::Ok {})
            }
            None => buffer_not_found(id, params.name),
        }
    }

    pub(super) fn handle_buffer_paste(&mut self, id: String, params: BufferPasteParams) -> String {
        let (tab_idx, pane_id) = match self.pane_or_focused(params.pane_id.as_deref()) {
            Ok(target) => target,
            Err(missing) => return pane_not_found(id, &missing),
        };
        let Some(buffer) = self.state.paste_buffers.get(params.name.as_deref()) else {
            return buffer_not_found(id, params.name);
        };
        let runtime = self
            .state
            .session()
            .and_then(|session| session.tabs.get(tab_idx)?.terminal_id(pane_id))
            .and_then(|terminal_id| self.terminal_runtimes.get(terminal_id));
        let Some(runtime) = runtime else {
            return encode_error(id, "pane_not_found", "the pane has no terminal");
        };
        match runtime.try_send_bytes(Bytes::from(runtime.paste_payload(&buffer.text))) {
            Ok(()) => encode_success(id, ResponseResult::Ok {}),
            Err(err) => encode_error(id, "pane_send_failed", err.to_string()),
        }
    }
}

fn buffer_info(buffer: &PasteBuffer) -> BufferInfo {
    BufferInfo {
        name: buffer.name.clone(),
        bytes: buffer.text.len(),
        preview: buffer.preview(),
    }
}

fn buffer_not_found(id: String, name: Option<String>) -> String {
    let message = match name {
        Some(name) => format!("buffer {name} not found"),
        None => "there are no buffers".to_string(),
    };
    encode_error(id, "buffer_not_found", message)
}
