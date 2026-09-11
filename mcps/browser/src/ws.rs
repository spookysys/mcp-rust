//! A WebSocket client, enough of RFC 6455 to speak to Chrome and no more.
//!
//! Chrome's DevTools Protocol is JSON in WebSocket text frames, so this is the layer under [`crate::cdp`]:
//! an upgrade handshake, and frames in both directions. It does no compression, sends no ping of its
//! own, and speaks to one server over plain TCP, because that server is Chrome on this machine.
//!
//! The connection splits into a [`Writer`] and a [`Reader`] that own separate handles on the same
//! socket. CDP needs that: a reply and an event arrive on the same wire in any order, so one thread
//! reads everything while other threads send commands. A shared lock instead would make a command wait
//! for whatever the reader is in the middle of.

use std::io::{BufReader, Read, Write};
use std::net::TcpStream;

use net::b64;

use crate::sha1;

/// The constant RFC 6455 appends to the client's key before hashing. It is in the specification as
/// this literal; it is not a secret and not configurable.
const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// The most bytes we will accept in one message.
///
/// A screenshot arrives as base64 in a single frame, and a full-page one of a long document is a few
/// megabytes, so the limit has to be generous. It exists at all so a confused peer cannot ask this
/// process to allocate until the machine swaps.
const MOST: usize = 256 << 20;

/// Open a WebSocket to `host:port` at `path`, and complete the upgrade.
///
/// The three parts arrive separately because that is how Chrome hands them over: it writes the port and
/// the path into `DevToolsActivePort`, and there is no URL to parse anywhere in between.
pub fn connect(host: &str, port: u16, path: &str) -> Result<(Writer, Reader), String> {
    let at = format!("{host}:{port}");
    let stream =
        TcpStream::connect((host, port)).map_err(|e| format!("cannot reach {at} : {e}"))?;
    // Nagle's algorithm would hold a small command back waiting for company. Every CDP message is
    // small and every one is latency that a person waits through.
    let _ = stream.set_nodelay(true);

    let key = b64::encode(&nonce()?);
    let mut writing = stream
        .try_clone()
        .map_err(|e| format!("cannot use the connection to {at}: {e}"))?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {at}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n",
    );
    writing
        .write_all(request.as_bytes())
        .and_then(|()| writing.flush())
        .map_err(|e| format!("cannot send the upgrade to {at}: {e}"))?;

    let mut reader = BufReader::new(stream);
    check(&mut reader, &key)?;

    let pong = writing
        .try_clone()
        .map_err(|e| format!("cannot use the connection to {at}: {e}"))?;
    Ok((Writer { stream: writing }, Reader { reader, pong }))
}

/// Sixteen bytes nothing can predict, which is what the handshake key has to be.
///
/// The key is not a credential. It stops a cache or a proxy from replaying an old upgrade answer, so
/// what it needs is to be different each time.
fn nonce() -> Result<[u8; 16], String> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(|e| format!("cannot read /dev/urandom: {e}"))?;
    Ok(bytes)
}

/// Read the upgrade answer and check that the server proved it understood the request.
///
/// Without the check, any program listening on the port would look like a WebSocket server, and the
/// first frame we sent would be read as something else entirely.
fn check(reader: &mut BufReader<TcpStream>, key: &str) -> Result<(), String> {
    let status = line(reader)?;
    if !status.contains(" 101") {
        return Err(format!("the server refused the upgrade: {status}"));
    }
    let mut accepted = None;
    loop {
        let header = line(reader)?;
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("sec-websocket-accept")
        {
            accepted = Some(value.trim().to_owned());
        }
    }

    let wanted = b64::encode(&sha1::digest(format!("{key}{GUID}").as_bytes()));
    match accepted {
        Some(said) if said == wanted => Ok(()),
        Some(said) => Err(format!(
            "the server answered the upgrade with `{said}`, which does not match the key we sent, so \
             it is not a WebSocket server"
        )),
        None => Err("the server accepted the upgrade without proving it read the key".to_owned()),
    }
}

/// One CRLF-terminated line of the handshake answer, with the ending removed.
fn line(reader: &mut BufReader<TcpStream>) -> Result<String, String> {
    let mut bytes = Vec::new();
    loop {
        let mut one = [0u8; 1];
        reader
            .read_exact(&mut one)
            .map_err(|e| format!("the connection ended during the handshake: {e}"))?;
        if one[0] == b'\n' {
            break;
        }
        bytes.push(one[0]);
    }
    while bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

// ---- frames ---------------------------------------------------------------------------------------

const TEXT: u8 = 1;
const CLOSE: u8 = 8;
const PING: u8 = 9;
const PONG: u8 = 10;

/// The sending half. One per connection, held behind a lock by whoever sends commands.
pub struct Writer {
    stream: TcpStream,
}

impl Writer {
    /// Send one text message.
    pub fn send(&mut self, text: &str) -> Result<(), String> {
        write_frame(&mut self.stream, TEXT, text.as_bytes())
    }

    /// Tell the server we are going away, so it closes its side rather than waiting.
    pub fn close(&mut self) {
        let _ = write_frame(&mut self.stream, CLOSE, &[]);
    }
}

/// The receiving half, read by one thread for the life of the connection.
pub struct Reader {
    reader: BufReader<TcpStream>,
    /// A second handle on the same socket, for answering a ping. A pong has to go out while this
    /// thread is between messages, and it must not wait for whoever holds the [`Writer`].
    pong: TcpStream,
}

impl Reader {
    /// The next text message, or `None` when the server has closed.
    ///
    /// A ping is answered and a pong is dropped, both without returning: neither is a message the
    /// caller has any use for. A message split across frames is joined here, so a caller never sees a
    /// fragment.
    pub fn next(&mut self) -> Result<Option<String>, String> {
        let mut joined: Vec<u8> = Vec::new();
        let mut joining = false;
        loop {
            let (fin, opcode, payload) = read_frame(&mut self.reader)?;
            match opcode {
                CLOSE => return Ok(None),
                PING => {
                    write_frame(&mut self.pong, PONG, &payload)?;
                    continue;
                }
                PONG => continue,
                // A continuation frame carries the opcode of the message it continues, which is why
                // the first frame's opcode is what decides, and only the FIN bit ends the message.
                0 if joining => joined.extend_from_slice(&payload),
                TEXT => {
                    joined = payload;
                    joining = true;
                }
                // A binary frame from Chrome would mean this code has misunderstood something, and
                // reading on would compound it.
                other => {
                    return Err(format!(
                        "the server sent an opcode we do not serve: {other}"
                    ));
                }
            }
            if fin && joining {
                return Ok(Some(String::from_utf8_lossy(&joined).into_owned()));
            }
        }
    }
}

/// Write one frame, masked, as a client must.
///
/// RFC 6455 requires a client to mask every frame. It is not encryption and it protects nothing here;
/// a server rejects an unmasked frame, so this is the price of being understood.
fn write_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> Result<(), String> {
    let mut frame = vec![0x80 | opcode];
    let length = payload.len();
    match length {
        0..=125 => frame.push(0x80 | length as u8),
        126..=65535 => {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(length as u16).to_be_bytes());
        }
        _ => {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(length as u64).to_be_bytes());
        }
    }
    let mask = nonce()?;
    frame.extend_from_slice(&mask[..4]);
    frame.extend(
        payload
            .iter()
            .zip(mask[..4].iter().cycle())
            .map(|(byte, key)| byte ^ key),
    );

    stream
        .write_all(&frame)
        .and_then(|()| stream.flush())
        .map_err(|e| format!("cannot send to the browser: {e}"))
}

/// Read one frame: whether it ends the message, what kind it is, and its bytes.
fn read_frame(reader: &mut BufReader<TcpStream>) -> Result<(bool, u8, Vec<u8>), String> {
    let mut head = [0u8; 2];
    reader
        .read_exact(&mut head)
        .map_err(|e| format!("the browser closed the connection: {e}"))?;
    let fin = head[0] & 0x80 != 0;
    let opcode = head[0] & 0x0f;
    let masked = head[1] & 0x80 != 0;

    let length = match head[1] & 0x7f {
        126 => {
            let mut bytes = [0u8; 2];
            reader.read_exact(&mut bytes).map_err(short)?;
            u16::from_be_bytes(bytes) as usize
        }
        127 => {
            let mut bytes = [0u8; 8];
            reader.read_exact(&mut bytes).map_err(short)?;
            u64::from_be_bytes(bytes) as usize
        }
        small => small as usize,
    };
    if length > MOST {
        return Err(format!(
            "the browser sent a {length} byte message, over the {MOST} byte limit"
        ));
    }

    // A server must not mask, but reading one that does costs four bytes and an XOR, and refusing
    // would be a failure with nothing to say for itself.
    let mut mask = [0u8; 4];
    if masked {
        reader.read_exact(&mut mask).map_err(short)?;
    }
    let mut payload = vec![0u8; length];
    reader.read_exact(&mut payload).map_err(short)?;
    if masked {
        for (byte, key) in payload.iter_mut().zip(mask.iter().cycle()) {
            *byte ^= key;
        }
    }
    Ok((fin, opcode, payload))
}

fn short(e: std::io::Error) -> String {
    format!("a frame from the browser stopped early: {e}")
}
