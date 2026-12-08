//! Snapshot chunk payloads (behind their CRC), decoded record by record the
//! way `snapshot::load` does.
#![no_main]
use libfuzzer_sys::fuzz_target;
use kivy_time_core::codec::Dec;

fuzz_target!(|data: &[u8]| {
    let mut d = Dec::new(data);
    while !d.is_empty() {
        let ok = match d.u8() {
            Ok(0) => d.key_entry().is_ok(),
            Ok(1) => d.event(0).is_ok(),
            Ok(2) => d.sub_state(0).is_ok(),
            Ok(3) => d.u64().is_ok() && d.u32().is_ok(),
            _ => false,
        };
        if !ok {
            return;
        }
    }
});
