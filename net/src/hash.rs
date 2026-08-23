//! The hash a file is addressed by.
//!
//! `mcps/mediacaption` keys its table on the SHA-256 of a file's bytes, written as 64 lowercase hex
//! digits, which is what `sha256sum` prints. The digest comes from the `ring` this crate already
//! builds for `rustls`, so hashing adds no dependency. It sits here because `ring` does.

use std::io::Read;

use ring::digest::{Context, SHA256};

/// Hash everything `read` yields, as `sha256sum` would.
///
/// `stop` is asked between 1 MiB blocks. When it answers true, hashing ends with an error, so a
/// cancelled tool call leaves a multi-gigabyte file instead of reading to its end for nobody.
pub fn sha256(mut read: impl Read, stop: impl Fn() -> bool) -> Result<String, String> {
    let mut context = Context::new(&SHA256);
    let mut block = vec![0u8; 1 << 20];
    loop {
        if stop() {
            return Err("cancelled".to_owned());
        }
        let got = read.read(&mut block).map_err(|e| e.to_string())?;
        if got == 0 {
            break;
        }
        context.update(&block[..got]);
    }
    let digest = context.finish();
    let mut hex = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{byte:02x}"));
    }
    Ok(hex)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn never() -> bool {
        false
    }

    /// The two vectors everyone checks against, from FIPS 180-2.
    #[test]
    fn the_known_vectors_come_out_as_sha256sum_prints_them() {
        assert_eq!(
            sha256(&b""[..], never).expect("empty"),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256(&b"abc"[..], never).expect("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// An input longer than the block, and not a multiple of it, so the loop's seams are crossed.
    #[test]
    fn an_input_across_block_boundaries_hashes_the_same() {
        let input = vec![b'a'; 3 * 1048576 + 17];
        assert_eq!(
            sha256(&input[..], never).expect("blocks"),
            "8cb91458835f2fefeb12cf01e67a7ea18523a0567d4835a974dc04c2ddbb955b"
        );
    }

    /// A caller that has been cancelled gets an error, not a digest of half the file.
    #[test]
    fn stop_ends_the_read_with_an_error() {
        let err = sha256(&b"abc"[..], || true).expect_err("stopped");
        assert!(err.contains("cancelled"), "{err}");
    }
}
