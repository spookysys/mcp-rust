//! A door that pipes to another MCP server, rather than serving features of its own.
//!
//! Every other door in this crate answers from `const`s the backend declares. A pipe door instead
//! forwards each message, untouched, to a far server, and writes back whatever that server says.
//! The client meets the far server's protocol era, its capabilities, and its tools; this daemon
//! adds nothing between them but the transport.
//!
//! That is the honest shape for a backend whose product is somebody else's MCP, and it is why the
//! concept lives here rather than in that backend: the connection loop, the framing, and the
//! one-thread-per-message rule are the lib's, exactly as they are for a door that serves features.
//! What belongs to the backend is the far end: which server, how to reach it, how to authenticate.
//!
//! A pipe is transparent by design, and the two things that follow from that are worth naming:
//!
//! - The far server's session state rides on the connection. A pipe connection is the one place
//!   in this crate that holds a conversation, because the far server's session id must live
//!   somewhere and the connection is the only thing whose lifetime matches it. The lib still
//!   mints nothing: the id belongs to the far end, which the backend owns.
//! - A cancellation is forwarded, never acted on. `notifications/cancelled` is a message like any
//!   other, so the far server decides what to stop, and its reply, if it sends one, is delivered.
//!   The rule that a cancelled request is never answered again is about this daemon's own calls,
//!   and a piped call is not one of them.
//!
//! Replies may arrive in any order and from more than one place: a POST body answers one request,
//! while a server-push stream can answer it later or unsolicited. The client matches replies by
//! id, so the far end hands every message to [`Peer::deliver`] as it arrives, and needs no notion
//! of which local message a reply belongs to.

use crate::{Peer, Value};

/// What a door that pipes forwards to. One per connection.
///
/// The trait is `Send + Sync` because several messages travel at once: a slow call on the far
/// server must not hold up the ping behind it, so the connection loop runs each message on its
/// own thread and they share this one far end.
pub trait PipeEnd: Send + Sync + 'static {
    /// Forward one message from the local client.
    ///
    /// `message` is the parsed line, so the far end can read its id and method; `line` is the
    /// bytes as they arrived, which is what to put on the wire. The far end answers the client
    /// itself, through the [`Peer`] it was given when it was built, whenever the far server
    /// speaks: there is no return value to fill, because a POST body and a server-push stream
    /// are both allowed to carry the reply.
    ///
    /// An `Err` is for a message that cannot leave at all, such as a server nobody configured.
    /// It must arrive fast: the connection loop turns it into the reply the caller is owed, so a
    /// far end that fails slowly leaves that caller waiting. A failure that happens after the
    /// message has left - the connection dropping mid-POST - is the far end's to report, as a
    /// reply it writes itself through the [`Peer`].
    fn send(&self, message: &Value, line: &[u8]) -> Result<(), String>;

    /// The local connection has closed, so the far end will be asked for nothing more.
    ///
    /// Messages may still be travelling: a call that left before the connection closed is
    /// allowed to finish, and its reply is written to a socket nobody reads. What belongs here
    /// is what matches the connection's lifetime, not any one message's: telling the far server
    /// the session is over, stopping a push stream, letting the pool go.
    fn close(&self);
}

/// How a piping door builds the far end for one connection.
///
/// `connect` runs once, on the connection's first thread, before any message is read. It is
/// given the door's suffix, which is how one function serves every door of a backend whose
/// doors name remote servers, and a [`Peer`] for delivering what the far server says.
pub struct Pipe {
    pub connect: Connect,
}

/// The function that builds the far end: given the door's suffix and the connection's [`Peer`].
pub type Connect = fn(door: Option<&'static str>, peer: Peer) -> Result<Box<dyn PipeEnd>, String>;
