//! The server one `mcp-remote` process serves, read from its command line.
//!
//! The command line is the one the npm package takes, so an agent's registration moves over by
//! changing only the program:
//!
//! ```text
//! mcp-remote https://example.org/mcp --transport http-only --header 'Authorization:Bearer ${KEY}'
//! ```
//!
//! `${NAME}` in a header is filled in from this process's environment, as the npm package does. The
//! key then stays in the agent's environment and out of the agent's config file and the process
//! arguments. A name that is not set is an error at start: a request sent with an empty key fails
//! later, with a message from the far server that does not say why.
//!
//! The flags this port does not have are refused by name rather than ignored, so a registration that
//! depends on one fails at start instead of behaving differently.

use net::http::Url;

/// What `--help` prints, and what an error at start ends with.
pub const USAGE: &str = "\
usage: mcp-remote <url> [callback-port] [--header 'Name: value']... [--transport <strategy>] [--allow-http]

  <url>             the remote MCP server
  callback-port     the loopback port for an OAuth sign-in; derived from the URL when left out
  --header          a header for every request; ${NAME} is read from the environment
  --transport       http-first (the default), http-only, sse-first, or sse-only
  --allow-http      allow plain HTTP to a server that is not on this machine";

/// How this process reaches its server. The names are the npm package's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// Streamable HTTP, and the older SSE pair when the server answers a POST with 404 or 405.
    HttpFirst,
    HttpOnly,
    /// The older SSE pair, and Streamable HTTP when the server answers its GET with 404 or 405.
    SseFirst,
    SseOnly,
}

impl Transport {
    fn parse(text: &str) -> Result<Transport, String> {
        match text {
            "http-first" => Ok(Transport::HttpFirst),
            "http-only" => Ok(Transport::HttpOnly),
            "sse-first" => Ok(Transport::SseFirst),
            "sse-only" => Ok(Transport::SseOnly),
            other => Err(format!(
                "`{other}` is not a transport; use http-first, http-only, sse-first, or sse-only"
            )),
        }
    }
}

/// One remote server, and how to reach it.
pub struct Target {
    pub url: Url,
    /// The server's host, for the messages a person reads.
    pub name: String,
    /// The headers from the command line, with every `${NAME}` filled in.
    pub headers: Vec<(String, String)>,
    pub transport: Transport,
    /// The loopback port for an OAuth sign-in, when the command line names one.
    pub callback_port: Option<u16>,
}

impl Target {
    /// The keyring account for one kind of secret that belongs to this server.
    ///
    /// The URL names the server, so every process that serves the same URL shares one token and one
    /// client registration, whichever agent started it.
    pub fn account(&self, kind: &str) -> String {
        format!("{}+{kind}", self.url.text())
    }
}

/// Read the command line, without the program name. `env` looks up one environment variable.
pub fn parse(args: &[String], env: impl Fn(&str) -> Option<String>) -> Result<Target, String> {
    let mut positional = Vec::new();
    let mut headers = Vec::new();
    let mut transport = Transport::HttpFirst;
    let mut allow_http = false;

    let mut args = args.iter();
    while let Some(arg) = args.next() {
        // `--flag value` and `--flag=value` are both accepted, as the npm package accepts both.
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if arg.starts_with("--") => (flag, Some(value.to_owned())),
            _ => (arg.as_str(), None),
        };
        let mut value = |what: &str| {
            inline
                .clone()
                .or_else(|| args.next().cloned())
                .ok_or_else(|| format!("`{flag}` needs {what}"))
        };
        match flag {
            "--header" => headers.push(header(&value("a header such as 'Name: value'")?, &env)?),
            "--transport" => transport = Transport::parse(&value("a strategy")?)?,
            "--allow-http" => allow_http = true,
            other if other.starts_with('-') => {
                return Err(format!(
                    "`{other}` is not supported by this port of mcp-remote. It supports --header, \
                     --transport, and --allow-http."
                ));
            }
            _ => positional.push(arg.clone()),
        }
    }

    let mut positional = positional.into_iter();
    let url = positional.next().ok_or("the server URL is missing")?;
    let callback_port = match positional.next() {
        None => None,
        Some(port) => Some(
            port.parse::<u16>()
                .map_err(|_| format!("`{port}` is not a port number"))?,
        ),
    };
    if let Some(extra) = positional.next() {
        return Err(format!("`{extra}` is one argument too many"));
    }

    let url = Url::parse(&url)?;
    let loopback = matches!(url.host.as_str(), "127.0.0.1" | "localhost" | "[::1]");
    if url.scheme == "http" && !loopback && !allow_http {
        return Err(format!(
            "`{}` is not https, so a token would travel in the clear. Use https, a loopback \
             address, or --allow-http.",
            url.text()
        ));
    }
    Ok(Target {
        name: url.host.clone(),
        url,
        headers,
        transport,
        callback_port,
    })
}

/// One `Name: value` header, with `${NAME}` filled in, checked before it can reach a request line.
fn header(text: &str, env: &impl Fn(&str) -> Option<String>) -> Result<(String, String), String> {
    let (name, value) = text
        .split_once(':')
        .ok_or_else(|| format!("`{text}` is not a header; write it as 'Name: value'"))?;
    let name = name.trim();
    check_name(name)?;
    let value = expand(value.trim(), env)?;
    if value.contains(['\r', '\n']) {
        return Err(format!("the header `{name}` contains a line break"));
    }
    Ok((name.to_owned(), value))
}

/// Fill in every `${NAME}` from the environment.
fn expand(text: &str, env: &impl Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("${") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        let end = after
            .find('}')
            .ok_or_else(|| format!("`{text}` opens `${{` and never closes it"))?;
        let name = &after[..end];
        let value = env(name).ok_or_else(|| {
            format!(
                "the environment variable `{name}` is not set, and a header needs it. Set it \
                 where the agent that starts mcp-remote gets its environment."
            )
        })?;
        out.push_str(&value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// The names the HTTP client writes for itself. A second one would make the request malformed, and
/// `content-length` would desynchronise the connection, so they are refused rather than merged.
const OWNED: [&str; 4] = ["host", "content-length", "connection", "transfer-encoding"];

fn check_name(name: &str) -> Result<(), String> {
    let token = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
    if !token {
        return Err(format!("`{name}` is not a header name"));
    }
    if OWNED.contains(&name.to_ascii_lowercase().as_str()) {
        return Err(format!(
            "`{name}` is written by mcp-remote itself and cannot be set"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &[&str]) -> Vec<String> {
        line.iter().map(|arg| (*arg).to_owned()).collect()
    }

    fn env(name: &str) -> Option<String> {
        (name == "KEY").then(|| "secret".to_owned())
    }

    /// The registration the npm package documents reads the same here.
    #[test]
    fn the_npm_command_line_reads_the_same() {
        let target = parse(
            &args(&[
                "https://example.org/mcp",
                "--transport",
                "http-only",
                "--header",
                "Authorization:Bearer ${KEY}",
            ]),
            env,
        )
        .expect("a target");
        assert_eq!(target.url.text(), "https://example.org/mcp");
        assert_eq!(target.transport, Transport::HttpOnly);
        assert_eq!(
            target.headers,
            [("Authorization".to_owned(), "Bearer secret".to_owned())]
        );
        assert_eq!(target.callback_port, None);
    }

    #[test]
    fn a_callback_port_and_the_equals_form_are_read() {
        let target = parse(
            &args(&["https://example.org/mcp", "9696", "--transport=sse-first"]),
            env,
        )
        .expect("a target");
        assert_eq!(target.callback_port, Some(9696));
        assert_eq!(target.transport, Transport::SseFirst);
    }

    /// A key that is not set must fail at start, not as a 401 from the far server later.
    #[test]
    fn a_header_that_needs_a_variable_that_is_not_set_is_refused() {
        let refused = parse(
            &args(&["https://example.org/mcp", "--header", "X-Key: ${MISSING}"]),
            env,
        )
        .err()
        .expect("a refusal");
        assert!(refused.contains("MISSING"), "{refused}");
    }

    #[test]
    fn a_flag_this_port_does_not_have_is_refused_by_name() {
        let refused = parse(&args(&["https://example.org/mcp", "--debug"]), env)
            .err()
            .expect("a refusal");
        assert!(refused.contains("--debug"), "{refused}");
    }

    /// The rule that keeps a token off a plain connection to somebody else's machine.
    #[test]
    fn plain_http_needs_loopback_or_the_flag() {
        assert!(parse(&args(&["http://127.0.0.1:8080/mcp"]), env).is_ok());
        assert!(parse(&args(&["http://example.org/mcp"]), env).is_err());
        assert!(parse(&args(&["http://example.org/mcp", "--allow-http"]), env).is_ok());
    }

    /// A header with a line break would end the header block and let its author write the next line.
    #[test]
    fn a_header_value_with_a_line_break_is_refused() {
        assert!(header("X-Trace: one\r\nX-Other: two", &env).is_err());
        assert!(header("Content-Length: 99", &env).is_err());
    }
}
