//! JSON from HTTP clients and import files: typed values and export lines.
#![no_main]
use libfuzzer_sys::fuzz_target;
use kivy_time_server::json::{import_line, parse_value};

fuzz_target!(|data: &[u8]| {
    let Ok(j) = serde_json::from_slice::<serde_json::Value>(data) else {
        return;
    };
    let _ = import_line(&j);
    let types = ["bool", "bytes", "float", "int", "json", "none", "string"];
    for ty in std::iter::once(None).chain(types.map(Some)) {
        let _ = parse_value(&j, ty);
    }
});
