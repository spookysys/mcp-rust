//! Reading the wire format that Agy keeps its conversations in.
//!
//! Agy (the Antigravity CLI) stores each turn as a protobuf message in the `step_payload` column of
//! its per-conversation SQLite file. There is no schema on disk and no generated code anywhere on
//! this machine, so this is a reader for the wire format itself: a varint tag saying which field this
//! is and how it is written, then the value.
//!
//! Nothing here knows what any field means. `agy.rs` does, and it carries the field numbers with the
//! evidence for them. This is only the format, and it is small because protobuf's wire format is:
//!
//! ```text
//! tag = (field number << 3) | wire type
//!   0  varint      1  fixed64      2  length-delimited      5  fixed32
//! ```
//!
//! A length-delimited field is either a string or another message, and the bytes alone do not say
//! which. So [`Wire::text`] reads one as UTF-8 and gives up when it is not, and [`Wire::sub`] descends
//! into one as a message and gives up when it is not that either. A caller that knows the field knows
//! which of the two to ask for.
//!
//! An unknown field is skipped rather than refused, which is what lets a reader of someone else's
//! format survive a field being added. A truncated message stops the walk and returns what it read so
//! far: half a reply is worth reading, and refusing the whole conversation over one bad turn would
//! lose the rest of it.

/// One value from the wire, borrowed from the message it was read out of.
///
/// The format has two more types, for a number written as four or eight bytes rather than as a
/// varint. No field of these payloads is written that way, so they are skipped like an unknown field
/// rather than carried around unread: what a reader does not need, it does not have to keep.
#[derive(Debug, Clone, Copy)]
pub enum Value<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

/// One field: its number, and its value.
#[derive(Debug, Clone, Copy)]
pub struct Field<'a> {
    pub number: u32,
    pub value: Value<'a>,
}

/// Every field of one message, in the order they are written.
///
/// A repeated field appears once per occurrence, which is how a caller collects a list. Unknown field
/// numbers and unknown wire types are skipped; a message that ends mid-field returns what it read.
pub fn fields(mut bytes: &[u8]) -> Vec<Field<'_>> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let Some((tag, rest)) = varint(bytes) else {
            break;
        };
        bytes = rest;
        let number = (tag >> 3) as u32;
        // Field 0 is not a field number. A tag of 0 means the bytes are not this format at all, so
        // stop rather than read the rest of the message as one long run of nonsense.
        if number == 0 {
            break;
        }
        let value = match tag & 7 {
            0 => match varint(bytes) {
                Some((n, rest)) => {
                    bytes = rest;
                    Value::Varint(n)
                }
                None => break,
            },
            2 => match varint(bytes) {
                Some((len, rest)) => {
                    let len = len as usize;
                    if rest.len() < len {
                        break;
                    }
                    let (chunk, rest) = rest.split_at(len);
                    bytes = rest;
                    Value::Bytes(chunk)
                }
                None => break,
            },
            5 | 1 => {
                let width = if tag & 7 == 5 { 4 } else { 8 };
                if bytes.len() < width {
                    break;
                }
                bytes = &bytes[width..];
                continue;
            }
            // Wire types 3 and 4 were the group encoding and are gone; nothing writes them.
            _ => break,
        };
        out.push(Field { number, value });
    }
    out
}

/// A message walked by field number, with the field numbers a caller asks for.
///
/// Every method takes the field numbers one step at a time, so `19.2` is `wire.sub(&[19]).text(&[2])`.
/// Asking for a field that is written as something else answers `None` rather than a wrong reading.
pub struct Wire<'a>(pub &'a [u8]);

impl<'a> Wire<'a> {
    /// The value of the first occurrence of `number`.
    pub fn get(&self, number: u32) -> Option<Value<'a>> {
        fields(self.0)
            .into_iter()
            .find(|f| f.number == number)
            .map(|f| f.value)
    }

    /// A varint field's number.
    pub fn varint(&self, number: u32) -> Option<u64> {
        match self.get(number)? {
            Value::Varint(n) => Some(n),
            _ => None,
        }
    }

    /// A length-delimited field's bytes, whether they are a string or a nested message.
    pub fn bytes(&self, number: u32) -> Option<&'a [u8]> {
        match self.get(number)? {
            Value::Bytes(b) => Some(b),
            _ => None,
        }
    }

    /// A length-delimited field read as text.
    ///
    /// A nested message asked for as text usually holds no valid UTF-8, so this answers `None` and the
    /// caller walks in with [`Wire::sub`] instead.
    pub fn text(&self, number: u32) -> Option<&'a str> {
        std::str::from_utf8(self.bytes(number)?).ok()
    }

    /// The first occurrence of `number`, walked as a message of its own.
    pub fn sub(&self, number: u32) -> Option<Wire<'a>> {
        Some(Wire(self.bytes(number)?))
    }
}

/// Read one varint, and give back the bytes after it.
fn varint(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let mut value = 0u64;
    let mut shift = 0u32;
    for (at, byte) in bytes.iter().enumerate() {
        // Ten groups of seven bits is the most a 64-bit varint can hold, and a run longer than that is
        // not this format. Stopping here keeps a run of set bits from shifting past the end of a u64.
        if shift > 63 {
            return None;
        }
        value |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return Some((value, &bytes[at + 1..]));
        }
        shift += 7;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The smallest thing the walker has to get right: a varint field, and a length-delimited one.
    #[test]
    fn a_varint_and_a_string_come_back() {
        // field 1, varint 14; field 2, "hi".
        let message = [0x08, 0x0E, 0x12, 0x02, b'h', b'i'];
        let wire = Wire(&message);
        assert_eq!(wire.varint(1), Some(14));
        assert_eq!(wire.text(2), Some("hi"));
        assert_eq!(wire.varint(2), None, "a string is not a varint");
        assert_eq!(wire.text(1), None, "a varint is not a string");
    }

    /// A field number past 15 cannot fit in one tag byte, so the tag itself is a varint. Getting this
    /// wrong would silently drop every field from 16 up, which in these payloads is the conversation.
    #[test]
    fn a_field_number_past_fifteen_is_read() {
        // field 19, length-delimited, then a nested field 2 holding "x".
        let inner = [0x12, 0x01, b'x'];
        let mut message = vec![0x9A, 0x01, inner.len() as u8];
        message.extend_from_slice(&inner);

        let wire = Wire(&message);
        assert_eq!(wire.sub(19).expect("field 19").text(2), Some("x"));
    }

    /// A truncated message must not take the rest of the conversation with it.
    #[test]
    fn a_message_that_stops_halfway_keeps_what_it_had() {
        // A length-delimited field claiming ten bytes with only three behind it.
        let message = [0x08, 0x01, 0x12, 0x0A, b'a', b'b', b'c'];
        let wire = Wire(&message);
        assert_eq!(
            wire.varint(1),
            Some(1),
            "the field before the damage is read"
        );
        assert_eq!(
            wire.bytes(2),
            None,
            "the damaged field is refused, not guessed at"
        );
    }

    /// Not this format at all answers nothing rather than reading the bytes as one long varint.
    #[test]
    fn bytes_that_are_not_a_message_are_read_as_empty() {
        let wire = Wire(b"{\"json\": true}");
        assert_eq!(wire.varint(1), None);
        assert!(fields(b"").is_empty());
    }

    /// A varint longer than a u64 can hold ends the walk instead of shifting past the end of it.
    #[test]
    fn a_run_of_continuation_bytes_terminates() {
        let message = [
            0x08, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        ];
        assert_eq!(Wire(&message).varint(1), None);
    }
}
