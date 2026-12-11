//! One plain HTTP/1.1 request to an app, as `curl` would send it, without an HTTP library.

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::MACHINE_HEADER;

/// How long one request to an app may take to connect, and then to each send or receive.
const REQUEST_LIMIT: Duration = Duration::from_secs(40);

/// What an app answered to one request.
#[derive(Debug)]
pub(super) struct Answer {
    pub(super) status: u16,
    /// The [`MACHINE_HEADER`] value, when present.
    pub(super) machine: Option<String>,
    pub(super) body: String,
}

/// Sends `GET <path>` over HTTP/1.1 to `endpoint` with `connection: close`, reads the response to
/// the end and parses it, decoding a chunked body.
pub(super) fn get(endpoint: SocketAddr, path: &str) -> Result<Answer> {
    let mut stream = TcpStream::connect_timeout(&endpoint, REQUEST_LIMIT)
        .with_context(|| format!("cannot connect to {endpoint}"))?;
    stream.set_read_timeout(Some(REQUEST_LIMIT))?;
    stream.set_write_timeout(Some(REQUEST_LIMIT))?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nhost: {endpoint}\r\nconnection: close\r\n\r\n"
    )
    .with_context(|| format!("cannot send a request to {endpoint}"))?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .with_context(|| format!("cannot read the response from {endpoint}"))?;

    let response = String::from_utf8(response)
        .with_context(|| format!("the response from {endpoint} is not UTF-8"))?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .with_context(|| format!("the response from {endpoint} is cut short: {response:?}"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .strip_prefix("HTTP/1.1 ")
        .and_then(|rest| rest.get(..3))
        .and_then(|code| code.parse().ok())
        .with_context(|| format!("{endpoint} answered with the status line {status_line:?}"))?;

    let mut machine = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            bail!("{endpoint} answered with the header line {line:?}");
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case(MACHINE_HEADER) {
            machine = Some(value.to_owned());
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.eq_ignore_ascii_case("chunked");
        }
    }

    // A chunked body is `<size in hex>\r\n<data>\r\n` repeated, ending with a size of 0.
    let body = if chunked {
        let mut decoded = String::new();
        let mut rest = body;
        loop {
            let (size_line, after) = rest
                .split_once("\r\n")
                .with_context(|| format!("a chunk from {endpoint} has no size line"))?;
            let size = size_line.split(';').next().unwrap_or_default().trim();
            let size = usize::from_str_radix(size, 16)
                .with_context(|| format!("a chunk from {endpoint} has the size {size_line:?}"))?;
            if size == 0 {
                break decoded;
            }

            decoded.push_str(
                after
                    .get(..size)
                    .with_context(|| format!("a chunk from {endpoint} is cut short"))?,
            );
            rest = after
                .get(size..)
                .and_then(|after| after.strip_prefix("\r\n"))
                .with_context(|| format!("a chunk from {endpoint} does not end its line"))?;
        }
    } else {
        body.to_owned()
    };

    Ok(Answer {
        status,
        machine,
        body,
    })
}
