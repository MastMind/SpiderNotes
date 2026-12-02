//! Fuzz target: the JSON note-update frame (the serde/JSON path of the sync
//! protocol). Malformed JSON must deserialize to a clean Err.
#![no_main]

use libfuzzer_sys::fuzz_target;
use spidernotes_core::NoteUpdate;

fuzz_target!(|data: &[u8]| {
    let _ = serde_json::from_slice::<NoteUpdate>(data);
});
