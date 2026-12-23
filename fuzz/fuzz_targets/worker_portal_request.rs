//! The worker's standby portal (`:8080` on a worker, unauthenticated): the request head of a
//! visitor, and the beacon and address strings its answers are built from.

#![no_main]

use std::net::IpAddr;
use std::pin::Pin;
use std::task::{Context, Poll};

use libfuzzer_sys::fuzz_target;
use rusty_grid_core::discovery::{sanitize_host_port, sanitize_http_origin, MasterBeacon};
use rusty_grid_worker::client::portal_fuzzing as portal;
use tokio::io::{AsyncRead, ReadBuf};

/// Hands `input` out at most `step` bytes a read, and counts what was taken.
struct Chunked<'a> {
    input: &'a [u8],
    step: usize,
    taken: usize,
}

impl AsyncRead for Chunked<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let n = buf
            .remaining()
            .min(self.step)
            .min(self.input.len() - self.taken);
        let input = self.input;
        buf.put_slice(&input[self.taken..self.taken + n]);
        self.taken += n;
        Poll::Ready(Ok(()))
    }
}

fn read(input: &[u8], step: usize) -> Option<String> {
    let mut stream = Chunked {
        input,
        step,
        taken: 0,
    };
    let line = rusty_grid_fuzz::block_on(portal::read_request_line(&mut stream));
    assert!(
        stream.taken <= portal::REQUEST_READ_BOUND,
        "{}",
        stream.taken
    );
    line
}

/// The request head: bounded, one trimmed line, and the same however TCP cuts it.
fn request(flags: u8, data: &[u8]) {
    // Bit 7 repeats the input past the portal's limit, which `-max_len` cannot reach by itself.
    let long;
    let data = if flags & 0x80 != 0 && !data.is_empty() {
        long = data.repeat(2 * portal::MAX_REQUEST_BYTES / data.len() + 1);
        &long[..]
    } else {
        data
    };
    // At least 16 bytes a read: the reader searches its whole buffer after each one.
    let step = 16 + usize::from(flags & 0x7f) * 8;
    let line = read(data, step);
    assert_eq!(line, read(data, usize::MAX), "step {step}");
    let Some(line) = line else { return };
    assert!(!line.is_empty() && line.trim() == line && !line.contains('\n'));
    // A replacement character is three bytes for one of input.
    assert!(line.len() <= 3 * portal::MAX_REQUEST_BYTES);
    if portal::status_request(&line) {
        assert!(line.contains("/api/status"));
    }
}

/// Header names of `response`, and its body, which must be as long as the header says.
fn split_response(response: &str) -> (Vec<&str>, &str) {
    let (head, body) = response.split_once("\r\n\r\n").expect("a blank line");
    let mut lines = head.split("\r\n");
    lines.next().expect("a status line");
    let names = lines
        .map(|line| {
            assert!(!line.contains(['\r', '\n']), "{line:?}");
            let (name, value) = line.split_once(": ").expect("a header");
            if name == "Content-Length" {
                assert_eq!(value.parse::<usize>().unwrap(), body.len());
            }
            name
        })
        .collect();
    (names, body)
}

fn addresses(flags: u8, data: &[u8]) {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let (first, second) = text.split_once('\n').unwrap_or((text, ""));

    for addr in [first, second] {
        if let Some(host) = portal::host_of(addr) {
            let again = format!("{}:8080", portal::host_in_url(&host));
            assert_eq!(portal::host_of(&again).as_deref(), Some(host.as_str()));
        }
        let _ = portal::loopback_master(addr);
        let _ = portal::host_of_origin(addr);
        if let Some(url) = portal::local_dashboard_url(addr) {
            assert!(sanitize_http_origin(&url).is_some(), "{url:?}");
        }
    }

    // Whatever a caller passes, the redirect adds no header line of its own.
    let response = portal::redirect_response(first, second);
    let (names, _) = split_response(&response);
    for name in names {
        assert!(
            [
                "Content-Type",
                "Location",
                "X-OxideSwarm-Master",
                "X-Content-Type-Options",
                "Cache-Control",
                "Content-Length",
                "Connection",
            ]
            .contains(&name),
            "{name:?}"
        );
    }

    let client: IpAddr = match flags % 4 {
        0 => "127.0.0.1",
        1 => "192.0.2.7",
        2 => "::ffff:127.0.0.1",
        _ => "2001:db8::1",
    }
    .parse()
    .unwrap();
    let remote = !client.to_canonical().is_loopback();
    let beacon = MasterBeacon::new(first, second, "fuzz", 0);
    let master = portal::master_from_beacon(&beacon, client);
    if let Some((web_ui, cluster)) = &master {
        assert_eq!(
            sanitize_host_port(cluster).as_deref(),
            Some(cluster.as_str())
        );
        if web_ui.is_empty() {
            let host = portal::host_of(cluster).expect("a validated cluster address");
            assert!(!(remote && portal::local_only_host(&host)), "{cluster:?}");
        } else {
            let host = portal::host_of_origin(web_ui).expect("a validated origin");
            assert!(!(remote && portal::local_only_host(&host)), "{web_ui:?}");
            assert!(portal::redirect_response(web_ui, cluster).starts_with("HTTP/1.1 307 "));
        }
    }
    let response = portal::status_response(master.as_ref());
    let (_, body) = split_response(&response);
    let json: serde_json::Value = serde_json::from_str(body).expect("status body is JSON");
    assert_eq!(json["role"], "WORKER_PORTAL");
}

fuzz_target!(|data: &[u8]| {
    let [mode, flags, rest @ ..] = data else {
        return;
    };
    match mode % 2 {
        0 => request(*flags, rest),
        _ => addresses(*flags, rest),
    }
});
