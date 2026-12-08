//! Socket frames from a client and a server: parsing and decoding never
//! panic, and whatever decodes re-encodes to bytes that decode the same.
#![no_main]
use libfuzzer_sys::fuzz_target;
use kivy_time_proto::{Frame, Request, Response};

fuzz_target!(|data: &[u8]| {
    let Ok(f) = Frame::parse(data) else { return };
    if let Ok(r) = Request::decode(&f) {
        let again = r.encode(f.req_id);
        let f2 = Frame::parse(&again[4..]).expect("own encoding parses");
        let r2 = Request::decode(&f2).expect("own encoding decodes");
        assert_eq!(again, r2.encode(f.req_id), "request round trip");
    }
    if let Ok(r) = Response::decode(&f) {
        let again = r.encode(f.req_id);
        let f2 = Frame::parse(&again[4..]).expect("own encoding parses");
        let r2 = Response::decode(&f2).expect("own encoding decodes");
        assert_eq!(again, r2.encode(f.req_id), "response round trip");
    }
});
