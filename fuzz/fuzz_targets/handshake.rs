//! The first frame of a connection, before authentication: anything a
//! stranger can send. Forced to the Hello kind so every input reaches it.
#![no_main]
use libfuzzer_sys::fuzz_target;
use kivy_time_proto::{Frame, Request};

fuzz_target!(|data: &[u8]| {
    let f = Frame {
        kind: 1, // Hello (kivy_time_proto::kind is private)
        flags: 0,
        req_id: 0,
        payload: data.to_vec(),
    };
    let _ = Request::decode(&f);
});
