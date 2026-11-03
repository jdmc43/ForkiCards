// Anki's portable C ABI for Anki rslib.
// SPDX-License-Identifier: AGPL-3.0-or-later

#[cfg(target_os = "android")]
mod android_jni;
mod media_download;
mod session;

use std::{
    any::Any,
    ffi::CStr,
    os::raw::c_char,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr, slice,
};

use anki::backend::{init_backend, Backend};
use anki_proto::backend::BackendInit;
use prost::Message;
use serde_json::{json, Value};

use crate::session::AnkiSession;

pub const ANKI_VERSION: &str = "25.09.2";
const ANKI_COMMIT: &str = "1b6b59f21e9c23e965c360ce00b3fb35a36100fa";
const BRIDGE_VERSION: &str = env!("CARGO_PKG_VERSION");

const STATUS_OK: i32 = 0;
const STATUS_BACKEND_ERROR: i32 = 1;
const STATUS_PANIC: i32 = 2;
const STATUS_INVALID_ARGUMENT: i32 = 3;

#[repr(C)]
pub struct AnkiBuffer {
    pub data: *mut u8,
    pub len: usize,
    pub capacity: usize,
}

impl AnkiBuffer {
    fn empty() -> Self {
        Self {
            data: ptr::null_mut(),
            len: 0,
            capacity: 0,
        }
    }

    fn from_vec(mut bytes: Vec<u8>) -> Self {
        let buffer = Self {
            data: bytes.as_mut_ptr(),
            len: bytes.len(),
            capacity: bytes.capacity(),
        };
        std::mem::forget(bytes);
        buffer
    }

    fn from_message(message: impl Into<String>) -> Self {
        Self::from_vec(message.into().into_bytes())
    }
}

#[repr(C)]
pub struct AnkiResult {
    pub status: i32,
    pub payload: AnkiBuffer,
}

impl AnkiResult {
    fn ok(payload: Vec<u8>) -> Self {
        Self {
            status: STATUS_OK,
            payload: AnkiBuffer::from_vec(payload),
        }
    }

    fn error(status: i32, payload: impl Into<String>) -> Self {
        Self {
            status,
            payload: AnkiBuffer::from_message(payload),
        }
    }
}

#[repr(C)]
pub struct AnkiOpenResult {
    pub status: i32,
    pub handle: *mut Backend,
    pub error: AnkiBuffer,
}

impl AnkiOpenResult {
    fn ok(backend: Backend) -> Self {
        Self {
            status: STATUS_OK,
            handle: Box::into_raw(Box::new(backend)),
            error: AnkiBuffer::empty(),
        }
    }

    fn error(status: i32, error: impl Into<String>) -> Self {
        Self {
            status,
            handle: ptr::null_mut(),
            error: AnkiBuffer::from_message(error),
        }
    }
}

unsafe fn input_bytes<'a>(data: *const u8, len: usize) -> Result<&'a [u8], &'static str> {
    if data.is_null() {
        if len == 0 {
            Ok(&[])
        } else {
            Err("input pointer is null")
        }
    } else {
        Ok(slice::from_raw_parts(data, len))
    }
}

fn panic_message(panic: Box<dyn Any + Send>) -> String {
    if let Some(message) = panic.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = panic.downcast_ref::<String>() {
        message.clone()
    } else {
        "Anki Rust core panicked".to_owned()
    }
}

#[no_mangle]
pub unsafe extern "C" fn anki_backend_open(input: *const u8, input_len: usize) -> AnkiOpenResult {
    let input = match input_bytes(input, input_len) {
        Ok(input) => input,
        Err(error) => return AnkiOpenResult::error(STATUS_INVALID_ARGUMENT, error),
    };

    match catch_unwind(AssertUnwindSafe(|| init_backend(input))) {
        Ok(Ok(backend)) => AnkiOpenResult::ok(backend),
        Ok(Err(error)) => AnkiOpenResult::error(STATUS_BACKEND_ERROR, error),
        Err(panic) => AnkiOpenResult::error(STATUS_PANIC, panic_message(panic)),
    }
}

#[no_mangle]
pub unsafe extern "C" fn anki_backend_run(
    handle: *mut Backend,
    service: u32,
    method: u32,
    input: *const u8,
    input_len: usize,
) -> AnkiResult {
    if handle.is_null() {
        return AnkiResult::error(STATUS_INVALID_ARGUMENT, "backend handle is null");
    }
    let input = match input_bytes(input, input_len) {
        Ok(input) => input,
        Err(error) => return AnkiResult::error(STATUS_INVALID_ARGUMENT, error),
    };

    match catch_unwind(AssertUnwindSafe(|| {
        (*handle).run_service_method(service, method, input)
    })) {
        Ok(Ok(output)) => AnkiResult::ok(output),
        Ok(Err(error)) => AnkiResult {
            status: STATUS_BACKEND_ERROR,
            payload: AnkiBuffer::from_vec(error),
        },
        Err(panic) => AnkiResult::error(STATUS_PANIC, panic_message(panic)),
    }
}

#[no_mangle]
pub unsafe extern "C" fn anki_backend_close(handle: *mut Backend) {
    if !handle.is_null() {
        drop(Box::from_raw(handle));
    }
}

#[no_mangle]
pub unsafe extern "C" fn anki_buffer_free(buffer: AnkiBuffer) {
    if !buffer.data.is_null() {
        drop(Vec::from_raw_parts(
            buffer.data,
            buffer.len,
            buffer.capacity,
        ));
    }
}

#[no_mangle]
pub extern "C" fn anki_core_info() -> AnkiResult {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let init = BackendInit {
            preferred_langs: vec!["en".to_owned()],
            locale_folder_path: String::new(),
            server: false,
        };
        let backend = init_backend(&init.encode_to_vec())?;
        drop(backend);

        Ok::<_, String>(
            json!({
                "ankiVersion": ANKI_VERSION,
                "ankiCommit": ANKI_COMMIT,
                "bridgeVersion": BRIDGE_VERSION,
                "platform": if cfg!(target_os = "android") { "android" } else { "ios" },
            })
            .to_string()
            .into_bytes(),
        )
    }));

    match result {
        Ok(Ok(payload)) => AnkiResult::ok(payload),
        Ok(Err(error)) => AnkiResult::error(STATUS_BACKEND_ERROR, error),
        Err(panic) => AnkiResult::error(STATUS_PANIC, panic_message(panic)),
    }
}

// ---------------------------------------------------------------------------
// High-level collection session (review / schedule / sync).
//
// These operations are coarse on purpose: each crosses the bridge once and is
// fully backed by rslib. The platform layer keeps the returned handle and
// dispatches operations by name with JSON in/out.
// ---------------------------------------------------------------------------

#[repr(C)]
pub struct AnkiSessionResult {
    pub status: i32,
    pub handle: *mut AnkiSession,
    pub error: AnkiBuffer,
}

impl AnkiSessionResult {
    fn ok(session: Box<AnkiSession>) -> Self {
        Self {
            status: STATUS_OK,
            handle: Box::into_raw(session),
            error: AnkiBuffer::empty(),
        }
    }

    fn error(status: i32, error: impl Into<String>) -> Self {
        Self {
            status,
            handle: ptr::null_mut(),
            error: AnkiBuffer::from_message(error),
        }
    }
}

/// Open/create a collection. `input` is the UTF-8 JSON request described by
/// `AnkiSession::open`.
#[no_mangle]
pub unsafe extern "C" fn anki_session_open(
    input: *const u8,
    input_len: usize,
) -> AnkiSessionResult {
    let bytes = match input_bytes(input, input_len) {
        Ok(bytes) => bytes,
        Err(error) => return AnkiSessionResult::error(STATUS_INVALID_ARGUMENT, error),
    };

    let result = catch_unwind(AssertUnwindSafe(|| {
        let request: Value =
            serde_json::from_slice(bytes).map_err(|e| format!("invalid open request JSON: {e}"))?;
        AnkiSession::open(&request)
    }));

    match result {
        Ok(Ok(session)) => AnkiSessionResult::ok(session),
        Ok(Err(error)) => AnkiSessionResult::error(STATUS_BACKEND_ERROR, error),
        Err(panic) => AnkiSessionResult::error(STATUS_PANIC, panic_message(panic)),
    }
}

/// Dispatch a named operation on the session. `op` is a NUL-terminated C
/// string; `input` is UTF-8 JSON. The payload is always UTF-8 JSON on success
/// and a UTF-8 message on error.
#[no_mangle]
pub unsafe extern "C" fn anki_session_run(
    handle: *mut AnkiSession,
    op: *const c_char,
    input: *const u8,
    input_len: usize,
) -> AnkiResult {
    if handle.is_null() {
        return AnkiResult::error(STATUS_INVALID_ARGUMENT, "session handle is null");
    }
    if op.is_null() {
        return AnkiResult::error(STATUS_INVALID_ARGUMENT, "operation name is null");
    }

    let op = match CStr::from_ptr(op).to_str() {
        Ok(op) => op.to_owned(),
        Err(_) => return AnkiResult::error(STATUS_INVALID_ARGUMENT, "operation name is not UTF-8"),
    };
    let bytes = match input_bytes(input, input_len) {
        Ok(bytes) => bytes,
        Err(error) => return AnkiResult::error(STATUS_INVALID_ARGUMENT, error),
    };

    let session = &*handle;
    let result = catch_unwind(AssertUnwindSafe(|| dispatch_session(session, &op, bytes)));

    match result {
        Ok(Ok(json)) => AnkiResult::ok(json.into_bytes()),
        Ok(Err(error)) => AnkiResult::error(STATUS_BACKEND_ERROR, error),
        Err(panic) => AnkiResult::error(STATUS_PANIC, panic_message(panic)),
    }
}

fn dispatch_session(session: &AnkiSession, op: &str, input: &[u8]) -> Result<String, String> {
    let request: Value = if input.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(input).map_err(|e| format!("invalid request JSON: {e}"))?
    };

    let value = match op {
        "deckTree" => session.deck_tree()?,
        "mediaDir" => session.media_dir()?,
        "writeCardHtml" => session.write_card_html(&request)?,
        "setDeck" => session.set_current_deck(&request)?,
        "nextCard" => session.next_card()?,
        "answerCard" => session.answer_card(&request)?,
        "answerAndNext" => session.answer_and_next(&request)?,
        "undoStatus" => session.undo_status()?,
        "undo" => session.undo()?,
        "stats" => session.stats()?,
        "deckStats" => session.deck_stats(&request)?,
        "deckOverview" => session.deck_overview(&request)?,
        "browseDeck" => session.browse_deck(&request)?,
        "cardDetail" => session.card_detail(&request)?,
        "suspendCard" => session.suspend_card(&request)?,
        "unsuspendCard" => session.unsuspend_card(&request)?,
        "buryCard" => session.bury_card(&request)?,
        "resetCard" => session.reset_card(&request)?,
        "setCardFlag" => session.set_card_flag(&request)?,
        "setCardDeck" => session.set_card_deck(&request)?,
        "deleteCard" => session.delete_card(&request)?,
        "toggleCardMark" => session.toggle_card_mark(&request)?,
        "getNoteEdit" => session.get_note_edit(&request)?,
        "updateNote" => session.update_note(&request)?,
        "notetypes" => session.notetypes()?,
        "addNote" => session.add_note(&request)?,
        "checkNoteFields" => session.check_note_fields(&request)?,
        "exportDeck" => session.export_deck(&request)?,
        "importApkg" => session.import_apkg(&request)?,
        "pendingChanges" => session.pending_changes()?,
        "getSyncAuth" => session.get_sync_auth()?,
        "setSyncAuth" => session.set_sync_auth(&request)?,
        "clearSyncAuth" => session.clear_sync_auth()?,
        "getSyncProfileIdentity" => session.get_sync_profile_identity()?,
        "setSyncProfileIdentity" => session.set_sync_profile_identity(&request)?,
        "getSyncProfileRegistry" => session.get_sync_profile_registry()?,
        "setSyncProfileRegistry" => session.set_sync_profile_registry(&request)?,
        "getSchedulingMode" => session.get_scheduling_mode()?,
        "setSchedulingMode" => session.set_scheduling_mode(&request)?,
        "localManifest" => session.local_manifest()?,
        "serverManifest" => session.server_manifest(&request)?,
        "localNoteDetail" => session.local_note_detail(&request)?,
        "serverNoteDetail" => session.server_note_detail(&request)?,
        "writeServerNote" => session.write_server_note(&request)?,
        "acceptServerNote" => session.accept_server_note(&request)?,
        "generateNoteGuid" => session.generate_note_guid(&request)?,
        "syncLogin" => session.sync_login(&request)?,
        "syncCollection" => session.sync_collection(&request)?,
        "syncMedia" => session.sync_media(&request)?,
        "syncMediaStart" => session.sync_media_start(&request)?,
        "syncMediaPoll" => session.sync_media_poll()?,
        "syncStatus" => session.sync_status()?,
        "fullSync" => session.full_sync(&request)?,
        "fullSyncStart" => session.full_sync_start(&request)?,
        "fullSyncPoll" => session.full_sync_poll()?,
        "resetForV2Restore" => session.reset_for_v2_restore()?,
        "resetMedia" => session.reset_media()?,
        other => return Err(format!("unknown session operation '{other}'")),
    };

    Ok(value.to_string())
}

#[no_mangle]
pub unsafe extern "C" fn anki_session_close(handle: *mut AnkiSession) {
    if !handle.is_null() {
        drop(Box::from_raw(handle));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializes_the_real_anki_backend() {
        let result = anki_core_info();
        assert_eq!(result.status, STATUS_OK);

        let payload =
            unsafe { slice::from_raw_parts(result.payload.data, result.payload.len).to_vec() };
        unsafe { anki_buffer_free(result.payload) };
        let info: serde_json::Value = serde_json::from_slice(&payload).unwrap();

        assert_eq!(info["ankiVersion"], ANKI_VERSION);
        assert_eq!(info["ankiCommit"], ANKI_COMMIT);
    }
}
