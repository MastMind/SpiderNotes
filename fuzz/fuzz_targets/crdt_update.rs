//! Fuzz target: hostile input to the CRDT decode path.
//!
//! A regression would let a corrupt or malicious peer frame (or a corrupt
//! `.crdt` file) crash the process. The wire-format guard + catch_unwind in
//! `NoteDoc::from_state` must turn EVERY input into a clean Err — the fuzzer
//! reports any crash/abort/panic as a finding.
#![no_main]

use libfuzzer_sys::fuzz_target;
use spidernotes_core::crdt::NoteDoc;

fuzz_target!(|data: &[u8]| {
    let _ = NoteDoc::from_state(1, data);
});
