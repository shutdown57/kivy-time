//! Time input (`+10m`, RFC 3339, epochs with units, civil times in a zone).
#![no_main]
use libfuzzer_sys::fuzz_target;
use kivy_time_core::time::{Nanos, ParseOpts, parse};

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };
    let mut o = ParseOpts::new(Nanos(1_796_543_019_000_000_000));
    o.tz = jiff::tz::TimeZone::get("America/New_York").expect("bundled zone");
    let _ = parse(s, &o);
});
