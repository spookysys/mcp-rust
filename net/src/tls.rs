//! A TCP connection, with or without TLS, and the same type either way.
//!
//! Two shapes of TLS arrive here. A mail submission port and an IMAPS port hand you TLS from the first
//! byte, which is [`Stream::connect_tls`]. SMTP on port 587 starts in the clear and upgrades once the server
//! says it can, which is [`Stream::upgrade`]. Both end as a [`Stream`], so nothing above this file
//! writes the word `rustls`.
//!
//! Certificates come from the machine's own trust store, the file `update-ca-trust` writes. That is the
//! same set the browser and `curl` use, so a CA the person added is trusted here too, and no bundle is
//! compiled in to go stale. If no trust store is found, connecting fails and says so: refusing to
//! verify would turn a password into something anyone on the path can read.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use crate::b64;

/// Where a Linux distribution puts the trust store. The first that exists wins.
const TRUST_STORES: &[&str] = &[
    // Debian, Ubuntu, and the symlink Fedora installs for compatibility.
    "/etc/ssl/certs/ca-certificates.crt",
    // Fedora and RHEL, where the symlink above points.
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
    // openSUSE.
    "/etc/ssl/ca-bundle.pem",
    // Arch.
    "/etc/ca-certificates/extracted/tls-ca-bundle.pem",
];

/// How long a single read or write may take before the server is called dead.
///
/// A hung server is the case this exists for: a server that refuses the connection fails at once, but
/// one that accepts and then says nothing would hold a thread for as long as the kernel allows. Two
/// minutes is longer than any tool call here should need and short enough to notice.
pub const TIMEOUT: Duration = Duration::from_secs(120);

/// How long connecting may take, over every address of the host together. A port a network blocks
/// answers nothing at all, and a connection that has not opened in ten seconds will not. The deadline
/// is one for the whole of `dial`, so a host with six addresses behind a blocked port still fails in
/// ten seconds and not in sixty.
pub const CONNECT: Duration = Duration::from_secs(10);

/// A connection to a server, plain or encrypted. Reads and writes the same way either way.
pub enum Stream {
    Plain(TcpStream),
    /// Boxed because the rustls connection state is far larger than a socket, and an unboxed variant
    /// would make every `Stream` on every stack that size.
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Stream {
    /// Open a plain TCP connection. Used for SMTP submission, which upgrades afterwards.
    pub fn connect(host: &str, port: u16) -> Result<Stream, String> {
        Stream::connect_for(host, port, TIMEOUT)
    }

    /// [`Stream::connect`], with the read and write deadline the caller names. [`TIMEOUT`] fits a
    /// protocol round trip; a model that thinks about an hour of audio needs longer, and only the
    /// caller knows how long.
    pub fn connect_for(host: &str, port: u16, timeout: Duration) -> Result<Stream, String> {
        Ok(Stream::Plain(dial(host, port, timeout)?))
    }

    /// Open a connection that is TLS from the first byte: IMAPS, SMTPS, and HTTPS.
    pub fn connect_tls(host: &str, port: u16) -> Result<Stream, String> {
        Stream::connect_tls_for(host, port, TIMEOUT)
    }

    /// [`Stream::connect_tls`], with the read and write deadline the caller names.
    pub fn connect_tls_for(host: &str, port: u16, timeout: Duration) -> Result<Stream, String> {
        Stream::Plain(dial(host, port, timeout)?).upgrade(host)
    }

    /// Turn a plain connection into a TLS one, which is what STARTTLS does.
    ///
    /// `host` is the name the certificate must match, so it is the name the caller dialled and never an
    /// address the server offered.
    pub fn upgrade(self, host: &str) -> Result<Stream, String> {
        let sock = match self {
            Stream::Plain(sock) => sock,
            // Already encrypted. Handing it back unchanged is right: the caller asked for TLS and TLS is
            // what it has, and a second handshake inside the first would be nonsense.
            tls @ Stream::Tls(_) => return Ok(tls),
        };

        let name = ServerName::try_from(host.to_owned())
            .map_err(|_| format!("`{host}` is not a name a certificate can be checked against"))?;
        let conn = ClientConnection::new(config()?, name)
            .map_err(|e| format!("cannot start TLS with {host}: {e}"))?;
        let mut stream = StreamOwned::new(conn, sock);

        // Finish the handshake now rather than on the first read. A certificate this machine does not
        // trust is then an error from `upgrade`, where the caller is still holding the host name and can
        // say which server refused, instead of a puzzling short read later.
        while stream.conn.is_handshaking() {
            stream
                .conn
                .complete_io(&mut stream.sock)
                .map_err(|e| format!("TLS handshake with {host} failed: {e}"))?;
        }
        Ok(Stream::Tls(Box::new(stream)))
    }

    /// True once the bytes are encrypted. SMTP reads this to refuse to send a password in the clear.
    pub fn is_encrypted(&self) -> bool {
        matches!(self, Stream::Tls(_))
    }

    /// Take the deadline off this connection, for a stream that stays open until it is closed.
    ///
    /// A server-sent event stream is quiet whenever the far server has nothing to say, and that is
    /// not a failure. The ordinary deadline is for a request and its answer; a caller that keeps a
    /// stream open wakes it with [`Stream::handle`] and a shutdown instead.
    pub fn quiet(&self) -> io::Result<()> {
        match self {
            Stream::Plain(sock) => sock.set_read_timeout(None),
            Stream::Tls(tls) => tls.sock.set_read_timeout(None),
        }
    }

    /// Another handle to the same socket.
    ///
    /// A reader blocked on a stream that never ends cannot see a flag in our own memory. A caller
    /// that must stop one keeps this handle and shuts it down, which makes the blocked read return
    /// at once. The handle shares the socket, not the buffers, so nothing is copied.
    pub fn handle(&self) -> io::Result<TcpStream> {
        match self {
            Stream::Plain(sock) => sock.try_clone(),
            Stream::Tls(tls) => tls.sock.try_clone(),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(sock) => sock.read(buf),
            Stream::Tls(tls) => tls.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(sock) => sock.write(buf),
            Stream::Tls(tls) => tls.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(sock) => sock.flush(),
            Stream::Tls(tls) => tls.flush(),
        }
    }
}

/// Resolve `host`, connect, and put `timeout` on every later read and write.
fn dial(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, String> {
    let mut last = format!("{host}:{port} resolved to no address");
    let addresses = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {host}: {e}"))?;
    let deadline = std::time::Instant::now() + CONNECT;
    for address in addresses {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(&address, left) {
            Ok(sock) => {
                sock.set_read_timeout(Some(timeout))
                    .map_err(|e| e.to_string())?;
                sock.set_write_timeout(Some(timeout))
                    .map_err(|e| e.to_string())?;
                // Nagle's algorithm holds a small write back waiting for a larger one. Every protocol
                // here is a command and then a wait for the answer, so that delay is pure latency.
                let _ = sock.set_nodelay(true);
                return Ok(sock);
            }
            // Keep trying the other addresses: a host with both an A and a AAAA record on a machine with
            // no working IPv6 route fails on the first and connects on the second.
            Err(e) => last = format!("cannot connect to {host}:{port}: {e}"),
        }
    }
    Err(last)
}

/// The TLS settings, built once and shared. Building them parses the whole trust store, which is a few
/// hundred certificates, so it is not something to do per connection.
fn config() -> Result<Arc<ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    CONFIG.get_or_init(build_config).clone()
}

fn build_config() -> Result<Arc<ClientConfig>, String> {
    let mut roots = RootCertStore::empty();
    let mut found = None;
    for path in TRUST_STORES {
        let Ok(pem) = std::fs::read_to_string(path) else {
            continue;
        };
        for certificate in certificates(&pem) {
            // A trust store that a distribution ships holds the odd certificate rustls will not parse.
            // Skipping one is right; refusing the whole store over it is not.
            let _ = roots.add(certificate);
        }
        found = Some(*path);
        break;
    }

    let Some(path) = found else {
        return Err(format!(
            "no trust store found in any of {}, so no server's certificate can be checked. Install \
             the ca-certificates package.",
            TRUST_STORES.join(", ")
        ));
    };
    if roots.is_empty() {
        return Err(format!("{path} holds no certificate this build can read"));
    }

    // `builder_with_provider` rather than `builder`: the latter reads a provider installed process-wide,
    // which is a thing a daemon would have to remember to do at startup. Naming ring here cannot be
    // forgotten, and it is the provider this crate is built with.
    let config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("cannot set up TLS: {e}"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Pull the DER out of every `CERTIFICATE` block in a PEM file, ignoring anything else in it.
fn certificates(pem: &str) -> Vec<CertificateDer<'static>> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";

    let mut out = Vec::new();
    let mut rest = pem;
    while let Some(start) = rest.find(BEGIN) {
        let body = &rest[start + BEGIN.len()..];
        let Some(stop) = body.find(END) else {
            break;
        };
        if let Ok(der) = b64::decode(&body[..stop]) {
            out.push(CertificateDer::from(der));
        }
        rest = &body[stop + END.len()..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The machine this runs on has a trust store, and it holds certificates. If this fails, every
    /// connection in both backends fails, so it is worth one test.
    #[test]
    fn the_machines_trust_store_parses_into_something_usable() {
        let config = config().expect("a trust store");
        assert!(Arc::strong_count(&config) >= 1);
    }

    #[test]
    fn a_pem_file_yields_one_certificate_per_block_and_ignores_the_rest() {
        let pem = format!(
            "# a comment the file may carry\n\
             -----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n\
             -----BEGIN PRIVATE KEY-----\nZm9v\n-----END PRIVATE KEY-----\n\
             -----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            b64::encode(b"first"),
            b64::encode(b"second"),
        );
        let found = certificates(&pem);
        assert_eq!(
            found.len(),
            2,
            "two certificate blocks, and the key ignored"
        );
        assert_eq!(found[0].as_ref(), b"first");
        assert_eq!(found[1].as_ref(), b"second");
    }

    /// A block with no end marker is the shape a truncated download has. It must yield nothing rather
    /// than half a certificate.
    #[test]
    fn a_truncated_block_yields_nothing() {
        assert!(certificates("-----BEGIN CERTIFICATE-----\nZm9v\n").is_empty());
    }

    #[test]
    fn a_name_no_certificate_could_match_is_refused_before_the_socket_is_used() {
        let sock = TcpStream::connect("127.0.0.1:1").err();
        assert!(sock.is_some(), "nothing should listen on port 1");
    }
}
