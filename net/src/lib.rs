//! What a backend needs when the thing it serves lives on somebody else's machine.
//!
//! `mcps/imap` and `mcps/caldav` both reach an account over the network, and neither keeps a copy of
//! the data. Everything here follows from that: a connection to the far end ([`tls`]), the request
//! format on it ([`http`]), and the encodings ([`b64`]) and date spellings ([`date`]) the protocols
//! carry. [`hash`] is the SHA-256 a file is addressed by, here because `ring` is. [`tz`] is here because a time on the wire is a wall clock, and somebody has to know whose. [`media`] names the type a file is sent under, which an upload and an attachment both need.
//!
//! What a daemon needs from this machine is not here, and that is the line: the directory its settings
//! belong in, the file it writes them to, and the keyring it reads a password from are `mcp::xdg`,
//! `mcp::store` and `mcp::secret`. Every backend needs those whether or not it opens a socket, and a
//! backend that talks to nobody depends on that crate and not on this one. This crate is the reason
//! `rustls` is in the build, so the split keeps a TLS stack out of a daemon that never speaks TLS.
//!
//! Nothing here knows about MCP, and this crate does not depend on `mcp`. Nothing here holds mail or
//! calendar data either: a backend's own types live in the backend.

pub mod b64;
pub mod date;
#[cfg(feature = "tls")]
pub mod hash;
#[cfg(feature = "tls")]
pub mod http;
pub mod media;
#[cfg(feature = "tls")]
pub mod tls;
pub mod tz;

pub use date::Stamp;
#[cfg(feature = "tls")]
pub use tls::Stream;
