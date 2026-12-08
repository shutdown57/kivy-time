//! Cron expressions and schedule texts: parsing never panics, and the next
//! fire time is never before the start (`next_civil` is at-or-after).
#![no_main]
use libfuzzer_sys::fuzz_target;
use kivy_time_core::schedule::{Cron, ScheduleSpec};

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(c) = Cron::parse(s) {
        let from = jiff::civil::date(2026, 12, 7).at(9, 30, 0, 0);
        if let Some(next) = c.next_civil(from) {
            assert!(next >= from, "{s:?}: {next} before {from}");
        }
    }
    let _ = ScheduleSpec::parse(s, "Asia/Tehran");
});
