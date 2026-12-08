//! The Redis protocol parser: never panics, never claims more bytes than
//! it was given, and respects its limits.
#![no_main]
use libfuzzer_sys::fuzz_target;
use kivy_time_server::resp::parser::{Limits, parse};

fuzz_target!(|data: &[u8]| {
    let l = Limits {
        bulk: 1 << 16,
        items: 1024,
        inline: 1 << 12,
    };
    if let Ok(Some((args, used))) = parse(data, &l) {
        assert!(used <= data.len());
        assert!(args.len() <= l.items);
        assert!(args.iter().all(|a| a.len() <= l.bulk));
    }
});
