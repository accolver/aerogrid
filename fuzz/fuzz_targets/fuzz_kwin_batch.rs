#![no_main]

use aero_backend_linux_wayland::protocol::{parse_kwin_event_batch, parse_kwin_poll_request};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|raw: &str| {
    let _ = parse_kwin_event_batch(raw);
    let _ = parse_kwin_poll_request(raw);
    if raw.len() <= 64 {
        let batch = format!(r#"{{"bridge_id":"b","batch_seq":{raw}}}"#);
        if let Ok(req) = parse_kwin_event_batch(&batch) {
            assert!(matches!(req.batch_seq, Some(1..=9_007_199_254_740_991)));
        }
        let poll = format!(r#"{{"bridge_id":"b","batch_floor":{raw}}}"#);
        if let Ok(req) = parse_kwin_poll_request(&poll) {
            assert!(matches!(req.batch_floor, Some(0..=9_007_199_254_740_991)));
        }
        let geometry = format!(
            r#"{{"bridge_id":"b","events":[{{"type":"WindowGeometryObserved","internal_id":"a","rect":{{"x":0,"y":0,"width":1,"height":1}},"tx_gen":{raw}}}]}}"#
        );
        let _ = parse_kwin_event_batch(&geometry);
    }
});
