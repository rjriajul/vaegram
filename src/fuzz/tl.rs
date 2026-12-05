//! Random bytes through every TL decoder the update path trusts, read as `packet` reads a server message: inside
//! rpc_result, gzip_packed and containers.

use super::{corpus, fuzz_loop, packet};

#[test]
fn random_bytes_never_panic_the_tl_decoders() {
    let seeds = corpus();
    fuzz_loop("tl/random-bytes", 0x2545_f491_4f6c_dd1d, 50_000, |rng, execs| {
        let len = rng.below(4097);
        let mut input = rng.bytes(len);
        if execs % 2 == 1 {
            // A real constructor id first, so the bytes after it reach that decoder's body, a wrapper's included.
            let seed = &seeds[rng.below(seeds.len())];
            let n = len.min(4);
            input[..n].copy_from_slice(&seed[..n]);
        }
        packet(&input);
    });
}
