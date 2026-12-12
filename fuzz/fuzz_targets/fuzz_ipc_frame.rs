#![no_main]

use std::io::Cursor;

use aero_daemon::WalDocument;
use aero_ipc::{
    ClientRequest, MAX_AUTH_FRAME_BYTES, MAX_REQUEST_FRAME_BYTES, MAX_RESPONSE_FRAME_BYTES,
    ServerAnswer, ServerEvent, V2AuthFrame, read_frame, validate_windows_pipe_path,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // 1. Fuzz length-prefixed framing decoder across request, auth, and response decoders.
    let mut c1 = Cursor::new(data);
    let _ = read_frame::<_, ClientRequest>(&mut c1, MAX_REQUEST_FRAME_BYTES);

    let mut c2 = Cursor::new(data);
    let _ = read_frame::<_, V2AuthFrame>(&mut c2, MAX_AUTH_FRAME_BYTES);

    let mut c3 = Cursor::new(data);
    let _ = read_frame::<_, ServerAnswer>(&mut c3, MAX_RESPONSE_FRAME_BYTES);

    // 2. Fuzz WAL recovery.json decoder & BLAKE3 integrity verifier.
    if let Ok(wal) = serde_json::from_slice::<WalDocument>(data) {
        let _ = wal.verify();
    }

    // 3. Fuzz JSONL event decoding & sorted-key re-encoding.
    if let Ok(text) = std::str::from_utf8(data) {
        if let Ok(event) = serde_json::from_str::<ServerEvent>(text) {
            let _ = event.to_sorted_json_line();
        }
        // 4. Fuzz Windows pipe-path security validator (must never panic on arbitrary UTF-8).
        let _ = validate_windows_pipe_path(text);
    }
});
