#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    aero_daemon::agent::fuzz_envelope(data);
});
