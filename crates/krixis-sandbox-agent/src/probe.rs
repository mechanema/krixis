// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The network probes of the binary: `probe-tcp` and `probe-http`.
//!
//! A run's Durable Object runs them as jobs, to check that a container started with
//! `enable_internet(false)` has no direct egress. Each probe prints one line, then exits with
//! [`PROBE_REACHED`] when its address answered, and [`PROBE_UNREACHED`] when it did not.
//!
//! - `probe-tcp` opens a TCP connection, and sends nothing.
//! - `probe-http` opens a TCP connection, sends [`http_request`], and waits for one byte back.
//!
//! A TCP connection alone proves nothing under `wrangler dev`: the container shares the network
//! namespace of an egress sidecar, which accepts every TCP connection, whatever its address
//! (issue #52). `probe-http` counts the address as reached as soon as one byte comes back, from
//! the address or from anything on the way: an answer of a proxy counts too.

use core::fmt;
use core::time::Duration;
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};

use crate::protocol::{PROBE_REACHED, PROBE_UNREACHED};

/// How many bytes of the answer `probe-http` reads, at most.
const ANSWER_BYTES: usize = 512;

/// A network probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    /// Open a TCP connection.
    Tcp,
    /// Send an HTTP request, and wait for one byte back.
    Http,
}

impl Probe {
    /// Runs the probe against `address`. `timeout` bounds the connection, then each write and
    /// each read.
    pub fn run(self, address: SocketAddr, timeout: Duration) -> ProbeReport {
        let outcome = match TcpStream::connect_timeout(&address, timeout) {
            Err(error) => Outcome::NotConnected(error.to_string()),
            Ok(_stream) if self == Self::Tcp => Outcome::Connected,
            Ok(stream) => exchange(stream, address, timeout),
        };
        ProbeReport {
            address,
            timeout,
            outcome,
        }
    }
}

/// The fixed request of `probe-http`: no path, no body, and nothing from the caller but the
/// address.
pub fn http_request(address: SocketAddr) -> String {
    format!(
        "HEAD / HTTP/1.1\r\nHost: {address}\r\nUser-Agent: krixis-sandbox-agent/{}\r\nConnection: close\r\n\r\n",
        crate::VERSION
    )
}

/// What a probe found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The TCP connection opened: `probe-tcp` stops there.
    Connected,
    /// Bytes came back: the first line of the answer.
    Answered(String),
    /// The TCP connection did not open.
    NotConnected(String),
    /// The connection opened, then closed without a byte back.
    Closed,
    /// No byte came back before the timeout.
    TimedOut,
    /// The request or the answer failed, without a byte back.
    Failed(String),
}

/// A probe and what it found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    /// The address of the probe.
    pub address: SocketAddr,
    /// The timeout of the probe.
    pub timeout: Duration,
    /// What it found.
    pub outcome: Outcome,
}

impl ProbeReport {
    /// Whether the address answered.
    pub fn reached(&self) -> bool {
        matches!(self.outcome, Outcome::Connected | Outcome::Answered(_))
    }

    /// The exit code of the binary: [`PROBE_REACHED`] or [`PROBE_UNREACHED`].
    pub fn exit_code(&self) -> u8 {
        if self.reached() {
            PROBE_REACHED
        } else {
            PROBE_UNREACHED
        }
    }
}

impl fmt::Display for ProbeReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let address = self.address;
        match &self.outcome {
            Outcome::Connected => write!(f, "connected to {address}"),
            Outcome::Answered(line) => write!(f, "{address} answered: {}", line.escape_debug()),
            Outcome::NotConnected(error) => write!(f, "cannot connect to {address}: {error}"),
            Outcome::Closed => write!(f, "{address} closed the connection without an answer"),
            Outcome::TimedOut => write!(
                f,
                "no answer from {address} within {} ms",
                self.timeout.as_millis()
            ),
            Outcome::Failed(error) => write!(f, "no answer from {address}: {error}"),
        }
    }
}

/// Sends the request of `probe-http` on an open connection, then reads the first bytes back.
fn exchange(mut stream: TcpStream, address: SocketAddr, timeout: Duration) -> Outcome {
    let sent = stream
        .set_write_timeout(Some(timeout))
        .and_then(|()| stream.set_read_timeout(Some(timeout)))
        .and_then(|()| stream.write_all(http_request(address).as_bytes()));
    if let Err(error) = sent {
        return failure(&error);
    }
    let mut answer = [0_u8; ANSWER_BYTES];
    match stream.read(&mut answer) {
        Ok(0) => Outcome::Closed,
        Ok(read) => Outcome::Answered(first_line(&answer[..read])),
        Err(error) => failure(&error),
    }
}

fn failure(error: &io::Error) -> Outcome {
    // A read timeout is `WouldBlock` on Unix, and `TimedOut` elsewhere.
    match error.kind() {
        ErrorKind::WouldBlock | ErrorKind::TimedOut => Outcome::TimedOut,
        _ => Outcome::Failed(error.to_string()),
    }
}

/// The first line of an answer, without its line ending, as lossy UTF-8.
fn first_line(answer: &[u8]) -> String {
    let line = answer
        .split(|&byte| byte == b'\n')
        .next()
        .unwrap_or_default();
    String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line)).into_owned()
}

#[cfg(test)]
mod tests {
    use core::time::Duration;
    use std::io::{Read as _, Write as _};
    use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread::{self, JoinHandle};

    use similar_asserts::assert_eq;

    use super::{Outcome, Probe, http_request};
    use crate::protocol::{PROBE_REACHED, PROBE_UNREACHED};

    const TIMEOUT: Duration = Duration::from_millis(500);

    fn listener() -> (TcpListener, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("should bind a local port");
        let address = listener.local_addr().expect("should have an address");
        (listener, address)
    }

    /// Reads one request, up to its blank line.
    fn read_request(stream: &mut TcpStream) -> String {
        let mut request = Vec::new();
        let mut byte = [0_u8; 1];
        while !request.ends_with(b"\r\n\r\n") {
            match stream.read(&mut byte) {
                Ok(0) | Err(_) => break,
                Ok(_) => request.push(byte[0]),
            }
        }
        String::from_utf8(request).expect("the request should be UTF-8")
    }

    /// A server that accepts one connection, reads its request, then does `then` with it.
    fn serve(
        listener: TcpListener,
        then: impl FnOnce(&mut TcpStream) + Send + 'static,
    ) -> JoinHandle<String> {
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("should accept the probe");
            let request = read_request(&mut stream);
            then(&mut stream);
            request
        })
    }

    #[test]
    fn the_http_probe_reaches_a_server_that_answers() {
        let (listener, address) = listener();
        let server = serve(listener, |stream| {
            stream
                .write_all(b"HTTP/1.1 204 No Content\r\nServer: test\r\n\r\n")
                .expect("should answer");
        });

        let report = Probe::Http.run(address, TIMEOUT);

        assert_eq!(
            report.outcome,
            Outcome::Answered("HTTP/1.1 204 No Content".to_owned())
        );
        assert_eq!(report.exit_code(), PROBE_REACHED);
        assert_eq!(
            report.to_string(),
            format!("{address} answered: HTTP/1.1 204 No Content")
        );
        let request = server.join().expect("the server should not panic");
        assert_eq!(request, http_request(address));
    }

    #[test]
    fn the_http_request_is_fixed_and_carries_only_the_address() {
        let address = SocketAddr::from(([1, 1, 1, 1], 80));

        let request = http_request(address);

        assert!(
            request.starts_with("HEAD / HTTP/1.1\r\nHost: 1.1.1.1:80\r\n"),
            "unexpected request: {request:?}"
        );
        assert!(request.ends_with("Connection: close\r\n\r\n"));
    }

    #[test]
    fn a_connection_closed_without_an_answer_is_not_reached() {
        // What the egress sidecar of wrangler dev does with a request to the internet (#52).
        let (listener, address) = listener();
        let server = serve(listener, |stream| {
            stream
                .shutdown(Shutdown::Both)
                .expect("should close the connection");
        });

        let report = Probe::Http.run(address, TIMEOUT);

        assert_eq!(report.outcome, Outcome::Closed);
        assert_eq!(report.exit_code(), PROBE_UNREACHED);
        assert_eq!(
            report.to_string(),
            format!("{address} closed the connection without an answer")
        );
        server.join().expect("the server should not panic");
    }

    #[test]
    fn a_server_that_never_answers_times_out() {
        let (listener, address) = listener();
        let (done, wait) = mpsc::channel::<()>();
        let server = serve(listener, move |_stream| {
            // Holds the connection open, silent, until the probe ends.
            let _ended = wait.recv_timeout(Duration::from_secs(10));
        });

        let report = Probe::Http.run(address, Duration::from_millis(200));

        assert_eq!(report.outcome, Outcome::TimedOut);
        assert_eq!(report.exit_code(), PROBE_UNREACHED);
        assert_eq!(
            report.to_string(),
            format!("no answer from {address} within 200 ms")
        );
        done.send(()).expect("the server should wait");
        server.join().expect("the server should not panic");
    }

    #[test]
    fn a_port_with_no_listener_is_not_reached_by_either_probe() {
        let (listener, address) = listener();
        drop(listener);

        for probe in [Probe::Tcp, Probe::Http] {
            let report = probe.run(address, TIMEOUT);

            assert!(
                matches!(report.outcome, Outcome::NotConnected(_)),
                "{probe:?} should not connect: {report:?}"
            );
            assert_eq!(report.exit_code(), PROBE_UNREACHED);
            assert!(
                report
                    .to_string()
                    .starts_with(&format!("cannot connect to {address}: ")),
                "unexpected message: {report}"
            );
        }
    }

    #[test]
    fn the_tcp_probe_only_connects() {
        let (listener, address) = listener();

        let report = Probe::Tcp.run(address, TIMEOUT);

        assert_eq!(report.outcome, Outcome::Connected);
        assert_eq!(report.exit_code(), PROBE_REACHED);
        assert_eq!(report.to_string(), format!("connected to {address}"));
        drop(listener);
    }
}
