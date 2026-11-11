//! Base64, RFC 4648. Mail and HTTP both need it: a MIME part arrives encoded, an attachment leaves
//! encoded, and HTTP Basic auth is a base64 line.
//!
//! [`decode`] skips whitespace, because that is what a mail body and a PEM file both contain, and it
//! accepts a message whose padding was dropped. [`encode`] always pads.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode bytes, padded with `=` to a multiple of four characters.
pub fn encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for group in bytes.chunks(3) {
        // The three bytes as one 24-bit number, with the missing bytes left as zero.
        let mut bits = 0u32;
        for (i, byte) in group.iter().enumerate() {
            bits |= u32::from(*byte) << (16 - 8 * i);
        }
        for i in 0..4 {
            // A group of two bytes carries three characters and one pad; a group of one carries two.
            if i <= group.len() {
                out.push(ALPHABET[(bits >> (18 - 6 * i)) as usize & 0x3f] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Encode bytes in the URL-safe alphabet of RFC 4648, with the padding removed.
///
/// PKCE and JWT both use this spelling: `-` and `_` in place of `+` and `/`, and no `=`, because the
/// result travels in a query string or a path segment where those characters carry meaning.
pub fn encode_url(bytes: &[u8]) -> String {
    let mut text = encode(bytes).replace('+', "-").replace('/', "_");
    while text.ends_with('=') {
        text.pop();
    }
    text
}

/// Encode into lines of `width` characters, joined by CRLF. What a MIME body wants.
pub fn encode_wrapped(bytes: &[u8], width: usize) -> String {
    let flat = encode(bytes);
    let mut out = String::with_capacity(flat.len() + flat.len() / width * 2);
    for (i, chunk) in flat.as_bytes().chunks(width).enumerate() {
        if i > 0 {
            out.push_str("\r\n");
        }
        out.push_str(std::str::from_utf8(chunk).expect("base64 is ASCII"));
    }
    out
}

/// Decode, ignoring whitespace and tolerating missing padding.
///
/// A character outside the alphabet is an error and names itself, because the usual cause is a body
/// that was never base64 to begin with, and "invalid base64" alone does not help you find that.
pub fn decode(text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    // Six bits per character, drained a byte at a time once eight have arrived.
    let mut bits = 0u32;
    let mut held = 0u32;
    for c in text.bytes() {
        if c.is_ascii_whitespace() || c == b'=' {
            continue;
        }
        let value = match ALPHABET.iter().position(|a| *a == c) {
            Some(value) => value as u32,
            None => return Err(format!("`{}` is not a base64 character", c as char)),
        };
        bits = (bits << 6) | value;
        held += 6;
        if held >= 8 {
            held -= 8;
            out.push((bits >> held) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The vectors in RFC 4648 section 10, which pin every padding case.
    #[test]
    fn the_rfc_vectors_round_trip() {
        for (plain, coded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(encode(plain.as_bytes()), coded, "encoding {plain:?}");
            assert_eq!(
                decode(coded).expect(coded),
                plain.as_bytes(),
                "decoding {coded}"
            );
        }
    }

    /// A mail body arrives in wrapped lines, and some senders drop the padding.
    #[test]
    fn whitespace_and_missing_padding_decode_anyway() {
        assert_eq!(decode("Zm9v\r\nYmFy").expect("wrapped"), b"foobar");
        assert_eq!(decode("Zm9vYmE").expect("unpadded"), b"fooba");
    }

    #[test]
    fn a_character_outside_the_alphabet_names_itself() {
        assert_eq!(
            decode("Zm9v!"),
            Err("`!` is not a base64 character".to_owned())
        );
    }

    /// Every byte value survives, which the RFC vectors alone do not prove.
    #[test]
    fn all_256_byte_values_survive_the_round_trip() {
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(decode(&encode(&all)).expect("round trip"), all);
    }

    #[test]
    fn wrapping_breaks_at_the_width_and_joins_with_crlf() {
        assert_eq!(encode_wrapped(b"foobar", 4), "Zm9v\r\nYmFy");
    }
}
