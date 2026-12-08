//! WAL op bodies, as recovery decodes them after the frame's CRC passed
//! (a fuzzer can't forge CRCs, so start behind them). Byte 0 is the op tag.
#![no_main]
use libfuzzer_sys::fuzz_target;
use kivy_time_core::codec::{Dec, op_tag, put_op_body};

fuzz_target!(|data: &[u8]| {
    let Some((&tag, body)) = data.split_first() else {
        return;
    };
    let Ok(op) = Dec::new(body).op_body(tag) else {
        return;
    };
    // Canonical form: encoding what decoded, then decoding it again, is stable.
    let mut b = Vec::new();
    put_op_body(&mut b, &op);
    let op2 = Dec::new(&b)
        .op_body(op_tag(&op))
        .expect("own encoding decodes");
    let mut b2 = Vec::new();
    put_op_body(&mut b2, &op2);
    assert_eq!(b, b2);
});
