//! Plain HTTP/1.1 requests to an app, as `curl` would send them, without an HTTP library.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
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

/// One TCP connection to an app that serves any number of requests in turn (HTTP/1.1 keep-alive).
pub(super) struct Connection {
    endpoint: SocketAddr,
    stream: BufReader<TcpStream>,
}

/// Sends `GET <path>` to `endpoint` over a connection of its own, which it closes after the answer.
pub(super) fn get(endpoint: SocketAddr, path: &str) -> Result<Answer> {
    Connection::open(endpoint)?.get(path)
}

impl Connection {
    /// Connects to `endpoint`.
    pub(super) fn open(endpoint: SocketAddr) -> Result<Self> {
        let stream = TcpStream::connect_timeout(&endpoint, REQUEST_LIMIT)
            .with_context(|| format!("cannot connect to {endpoint}"))?;
        stream.set_read_timeout(Some(REQUEST_LIMIT))?;
        stream.set_write_timeout(Some(REQUEST_LIMIT))?;
        Ok(Self {
            endpoint,
            stream: BufReader::new(stream),
        })
    }

    /// Sends `GET <path>` and reads exactly one response: the head up to the blank line, then the
    /// body by its `content-length`, or chunked up to the zero-size chunk and its trailing line.
    /// The connection can be used again afterwards.
    pub(super) fn get(&mut self, path: &str) -> Result<Answer> {
        let endpoint = self.endpoint;
        write!(
            self.stream.get_mut(),
            "GET {path} HTTP/1.1\r\nhost: {endpoint}\r\n\r\n"
        )
        .with_context(|| format!("cannot send a request to {endpoint}"))?;

        let status_line = self.read_line()?;
        let status = status_line
            .strip_prefix("HTTP/1.1 ")
            .and_then(|rest| rest.get(..3))
            .and_then(|code| code.parse().ok())
            .with_context(|| format!("{endpoint} answered with the status line {status_line:?}"))?;

        let mut machine = None;
        let mut chunked = false;
        let mut length = 0;
        loop {
            let line = self.read_line()?;
            if line.is_empty() {
                break;
            }

            let Some((name, value)) = line.split_once(':') else {
                bail!("{endpoint} answered with the header line {line:?}");
            };
            let value = value.trim();
            if name.eq_ignore_ascii_case(MACHINE_HEADER) {
                machine = Some(value.to_owned());
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                chunked = value.eq_ignore_ascii_case("chunked");
            } else if name.eq_ignore_ascii_case("content-length") {
                length = value
                    .parse()
                    .with_context(|| format!("{endpoint} answered content-length {value:?}"))?;
            }
        }

        let mut body = Vec::new();
        if chunked {
            // A chunked body is `<size in hex>\r\n<data>\r\n` repeated, ending with a size of 0 and
            // an empty line.
            loop {
                let size_line = self.read_line()?;
                let size = size_line.split(';').next().unwrap_or_default().trim();
                let size = usize::from_str_radix(size, 16).with_context(|| {
                    format!("a chunk from {endpoint} has the size {size_line:?}")
                })?;
                self.read_exact_into(&mut body, size)?;
                let end = self.read_line()?;
                if !end.is_empty() {
                    bail!("a chunk from {endpoint} does not end its line: {end:?}");
                }

                if size == 0 {
                    break;
                }
            }
        } else {
            self.read_exact_into(&mut body, length)?;
        }

        let body = String::from_utf8(body)
            .with_context(|| format!("the response from {endpoint} is not UTF-8"))?;
        Ok(Answer {
            status,
            machine,
            body,
        })
    }

    /// Reads one line without its line end.
    fn read_line(&mut self) -> Result<String> {
        let mut line = String::new();
        let read = self
            .stream
            .read_line(&mut line)
            .with_context(|| format!("cannot read the response from {}", self.endpoint))?;
        if read == 0 {
            bail!("{} closed the connection before it answered", self.endpoint);
        }

        Ok(line.trim_end_matches(['\r', '\n']).to_owned())
    }

    /// Appends exactly `size` bytes to `body`.
    fn read_exact_into(&mut self, body: &mut Vec<u8>, size: usize) -> Result<()> {
        let before = body.len();
        let mut limited = (&mut self.stream).take(size as u64);
        limited
            .read_to_end(body)
            .with_context(|| format!("cannot read the body from {}", self.endpoint))?;
        if body.len() - before != size {
            bail!("the body from {} is cut short", self.endpoint);
        }

        Ok(())
    }
}
