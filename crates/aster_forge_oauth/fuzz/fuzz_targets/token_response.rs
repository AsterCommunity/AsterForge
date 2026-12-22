#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    let _ = aster_forge_oauth::testing::accepts_token_response(input);
});
