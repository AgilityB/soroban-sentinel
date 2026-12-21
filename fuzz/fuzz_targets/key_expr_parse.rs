#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let input = String::from_utf8_lossy(data);

    // Fuzz the --key-expr parser directly.
    if let Ok(scval) = sentinel_core::adapters::parse_key_expr(&input) {
        // Also fuzz composite XDR derivation for successfully parsed expressions.
        let contract_id = [7u8; 32];
        let _ = sentinel_core::adapters::derive_persistent_key_from_scval(&contract_id, scval);
    }
});
