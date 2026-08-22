//! What a backend needs beyond the MCP lib when the thing it serves lives on somebody else's machine.
//!
//! `mcps/imap` and `mcps/caldav` both reach an account over the network, and neither keeps a copy of
//! the data. Everything here follows from that: a connection to the far end ([`tls`]), the request
//! format on it ([`http`]), the encodings ([`b64`]) and the date spellings ([`date`]) the protocols
//! carry, the password ([`secret`]), and the settings that say which account to reach, which
//! [`xdg`] finds a place for and [`store`] reads and writes. [`tz`] is here because a time on the
//! wire is a wall clock, and somebody has to know whose.
//!
//! Nothing here knows about MCP, and this crate does not depend on `mcp`. Nothing here holds mail or
//! calendar data either: a backend's own types live in the backend.

pub mod b64;
pub mod date;
pub mod http;
pub mod secret;
pub mod store;
pub mod tls;
pub mod tz;
pub mod xdg;

pub use date::Stamp;
pub use tls::Stream;
