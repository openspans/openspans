#![no_main]
use libfuzzer_sys::fuzz_target;
use std::collections::BTreeMap;

fuzz_target!(|data: &[u8]| {
    let fields = BTreeMap::from([
        ("id".to_string(), "id".to_string()),
        ("model".to_string(), "model".to_string()),
        ("start".to_string(), "start".to_string()),
    ]);
    for f in router::json_logs::FORMATS {
        let _ = router::json_logs::convert(f, data, &fields);
        let _ = router::json_logs::convert(f, data, &BTreeMap::new());
    }
});
