//! Structural inventory fuzzer: `DecodeJob::inventory` must never panic, and
//! every inventory it returns must cover the input exactly and validate.
#![no_main]

use libfuzzer_sys::fuzz_target;
use zencodec::decode::{DecodeJob, DecoderConfig};
use zenraw::RawDecoderConfig;

fuzz_target!(|data: &[u8]| {
    let job = RawDecoderConfig::new().job();
    match job.inventory(data) {
        Ok(inv) => {
            assert_eq!(inv.input_len(), data.len() as u64);
            if let Err(e) = inv.validate() {
                panic!("invalid inventory: {e}\n{inv}");
            }
        }
        Err(e) => panic!("inventory failed unexpectedly: {e}"),
    }
});
