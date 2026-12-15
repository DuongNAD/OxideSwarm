//! Linux `systemd-logind` D-Bus pre-sleep listener (`PWR-3`, design `0121` D4), idle-sleep
//! inhibitor backend, and `/sys/class/power_supply` AC/battery power-source probe (`PWR-4`,
//! design `0121` D5, `Q115`).
//!
//! Speaks D-Bus wire protocol v1 directly over the system bus Unix socket
//! (`DBUS_SYSTEM_BUS_ADDRESS` `unix:path=...` or `/run/dbus/system_bus_socket`) with Unix-FD
//! passing (`SCM_RIGHTS`) so zero new crate dependencies are required, no child processes are
//! spawned, and environments without `systemd-logind` (containers, WSL) degrade gracefully to a
//! no-op.
//!
//! Compiled under `#[cfg(any(target_os = "linux", all(unix, test)))]` so the D-Bus wire codec,
//! `SCM_RIGHTS` inhibitor FD semantics, and `/sys/class/power_supply` classifier are exercised
//! against a local Unix-socket `FakeLogindBus` and temporary sysfs trees on both Linux and macOS
//! CI without touching host power settings (Rule `O-R5`).

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::{
    KeepAwakeBackend, PowerAckGuard, PowerSource, ResumeDeduplicator, SystemPowerEvent,
    KEEP_AWAKE_ASSERTION_REASON, PRESLEEP_ACK_HARD_DEADLINE, RESUME_DEDUP_WINDOW,
};

const DEFAULT_SYSTEM_BUS_PATH: &str = "/run/dbus/system_bus_socket";
const ENV_DBUS_SYSTEM_BUS_ADDRESS: &str = "DBUS_SYSTEM_BUS_ADDRESS";
const DBUS_DEST: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_IFACE: &str = "org.freedesktop.DBus";
const LOGIND_DEST: &str = "org.freedesktop.login1";
const LOGIND_PATH: &str = "/org/freedesktop/login1";
const LOGIND_IFACE: &str = "org.freedesktop.login1.Manager";
const PREPARE_FOR_SLEEP_MATCH: &str =
    "type='signal',interface='org.freedesktop.login1.Manager',member='PrepareForSleep'";
const SLEEP_INHIBIT_WHO: &str = "OxideSwarm Worker";
const SLEEP_INHIBIT_WHY: &str = "Evacuating running tasks before sleep";

const DBUS_LITTLE_ENDIAN: u8 = b'l';
const DBUS_PROTOCOL_VERSION: u8 = 1;
const MSG_TYPE_METHOD_CALL: u8 = 1;
#[cfg(test)]
const MSG_TYPE_METHOD_RETURN: u8 = 2;
const MSG_TYPE_ERROR: u8 = 3;
const MSG_TYPE_SIGNAL: u8 = 4;

const FIELD_PATH: u8 = 1;
const FIELD_INTERFACE: u8 = 2;
const FIELD_MEMBER: u8 = 3;
const FIELD_REPLY_SERIAL: u8 = 5;
const FIELD_DESTINATION: u8 = 6;
const FIELD_SIGNATURE: u8 = 8;
const FIELD_UNIX_FDS: u8 = 9;

/// Maximum D-Bus message body accepted from the system bus (bounds allocations on bogus input).
const MAX_DBUS_BODY_BYTES: usize = 1024 * 1024;
/// Maximum D-Bus header fields array size.
const MAX_DBUS_FIELDS_BYTES: usize = 64 * 1024;
/// Maximum pending/declared `SCM_RIGHTS` Unix file descriptors per D-Bus message/buffer
/// (prevents unsolicited FD passing from exhausting process FDs).
const MAX_PENDING_DBUS_FDS: usize = 64;
/// Socket I/O timeout for synchronous `Hello` / `AddMatch` / `Inhibit` RPCs.
const DBUS_RPC_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct DbusMessage {
    msg_type: u8,
    reply_serial: Option<u32>,
    interface: Option<String>,
    member: Option<String>,
    body: Vec<u8>,
    fds: Vec<OwnedFd>,
}

fn pad_to(buf: &mut Vec<u8>, align: usize) {
    let rem = buf.len() % align;
    if rem != 0 {
        buf.resize(buf.len() + (align - rem), 0);
    }
}

fn align_up(pos: usize, align: usize) -> usize {
    let rem = pos % align;
    if rem == 0 {
        pos
    } else {
        pos + (align - rem)
    }
}

fn push_dbus_string(buf: &mut Vec<u8>, s: &str) {
    pad_to(buf, 4);
    let len = u32::try_from(s.len()).unwrap_or(u32::MAX);
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
    buf.push(0);
}

fn push_dbus_signature(buf: &mut Vec<u8>, sig: &str) {
    let len = u8::try_from(sig.len()).unwrap_or(u8::MAX);
    buf.push(len);
    buf.extend_from_slice(sig.as_bytes());
    buf.push(0);
}

fn push_header_field_str(fields: &mut Vec<u8>, code: u8, sig: &str, value: &str) {
    pad_to(fields, 8);
    fields.push(code);
    push_dbus_signature(fields, sig);
    if sig == "g" {
        push_dbus_signature(fields, value);
    } else {
        push_dbus_string(fields, value);
    }
}

fn encode_method_call(
    serial: u32,
    destination: &str,
    path: &str,
    interface: &str,
    member: &str,
    signature: Option<&str>,
    body: &[u8],
) -> Vec<u8> {
    let mut fields = Vec::with_capacity(128);
    push_header_field_str(&mut fields, FIELD_PATH, "o", path);
    push_header_field_str(&mut fields, FIELD_INTERFACE, "s", interface);
    push_header_field_str(&mut fields, FIELD_MEMBER, "s", member);
    push_header_field_str(&mut fields, FIELD_DESTINATION, "s", destination);
    if let Some(sig) = signature {
        push_header_field_str(&mut fields, FIELD_SIGNATURE, "g", sig);
    }

    let mut msg = Vec::with_capacity(16 + fields.len() + 8 + body.len());
    msg.push(DBUS_LITTLE_ENDIAN);
    msg.push(MSG_TYPE_METHOD_CALL);
    msg.push(0); // flags
    msg.push(DBUS_PROTOCOL_VERSION);
    msg.extend_from_slice(&(body.len() as u32).to_le_bytes());
    msg.extend_from_slice(&serial.to_le_bytes());
    msg.extend_from_slice(&(fields.len() as u32).to_le_bytes());
    msg.extend_from_slice(&fields);
    pad_to(&mut msg, 8);
    msg.extend_from_slice(body);
    msg
}

fn read_u32_le(data: &[u8], pos: &mut usize) -> io::Result<u32> {
    *pos = align_up(*pos, 4);
    let end = pos
        .checked_add(4)
        .filter(|&e| e <= data.len())
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated dbus u32"))?;
    let val = u32::from_le_bytes(data[*pos..end].try_into().unwrap());
    *pos = end;
    Ok(val)
}

fn read_dbus_string(data: &[u8], pos: &mut usize) -> io::Result<String> {
    let len = read_u32_le(data, pos)? as usize;
    let end = pos
        .checked_add(len)
        .and_then(|e| e.checked_add(1))
        .filter(|&e| e <= data.len())
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated dbus string"))?;
    if data[end - 1] != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dbus string missing NUL terminator",
        ));
    }
    let raw = &data[*pos..*pos + len];
    if raw.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dbus string contains interior NUL byte",
        ));
    }
    let s = std::str::from_utf8(raw)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-utf8 dbus string"))?
        .to_string();
    *pos = end;
    Ok(s)
}

fn read_dbus_signature(data: &[u8], pos: &mut usize) -> io::Result<String> {
    if *pos >= data.len() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated dbus signature len",
        ));
    }
    let len = data[*pos] as usize;
    *pos += 1;
    let end = pos
        .checked_add(len)
        .and_then(|e| e.checked_add(1))
        .filter(|&e| e <= data.len())
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated dbus signature"))?;
    if data[end - 1] != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dbus signature missing NUL terminator",
        ));
    }
    let raw = &data[*pos..*pos + len];
    if raw.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dbus signature contains interior NUL byte",
        ));
    }
    let s = std::str::from_utf8(raw)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-utf8 dbus signature"))?
        .to_string();
    *pos = end;
    Ok(s)
}

/// Properly aligned ancillary-data buffer for `SCM_RIGHTS` control messages (`man 3 cmsg`
/// requires `struct cmsghdr` alignment before dereferencing `*mut libc::cmsghdr` via
/// `CMSG_FIRSTHDR` / `CMSG_NXTHDR`).
#[repr(C)]
struct AlignedCmsgBuf<const N: usize> {
    _align: [libc::cmsghdr; 0],
    bytes: [u8; N],
}

impl<const N: usize> AlignedCmsgBuf<N> {
    fn zeroed() -> Self {
        Self {
            _align: [],
            bytes: [0u8; N],
        }
    }

    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.bytes.as_mut_ptr()
    }

    const fn len(&self) -> usize {
        N
    }
}

/// Receives at least 1 byte (up to `buf.len()`) along with any `SCM_RIGHTS` file descriptors from
/// `fd`, immediately wrapping received raw FDs in [`OwnedFd`] so nothing leaks on error.
fn recv_some_with_fds(fd: RawFd, buf: &mut [u8], fds_out: &mut Vec<OwnedFd>) -> io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    // Room for up to 16 passed file descriptors in ancillary control data, aligned to
    // `libc::cmsghdr` (avoiding misaligned `*mut libc::cmsghdr` dereference UB).
    let mut cmsg_space = AlignedCmsgBuf::<256>::zeroed();
    // SAFETY: `msghdr` is a plain C struct; zero-initialization sets platform-specific padding
    // fields cleanly before populating `msg_iov` and `msg_control`.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_space.as_mut_ptr().cast();
    // On Linux glibc `msg_controllen` is `usize`, while on macOS/BSD it is `u32`.
    #[allow(clippy::unnecessary_cast)]
    {
        msg.msg_controllen = cmsg_space.len() as _;
    }

    #[cfg(target_os = "linux")]
    let recv_flags = libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let recv_flags = 0;

    let n = loop {
        // SAFETY: `fd` is a valid open Unix stream socket, `msg` points to valid stack buffers
        // (`iov` and `cmsg_space`) for the duration of the syscall.
        let r = unsafe { libc::recvmsg(fd, &mut msg, recv_flags) };
        if r < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        break r as usize;
    };

    // SAFETY: `msg` was populated by a successful `recvmsg` call; `CMSG_FIRSTHDR` / `CMSG_NXTHDR`
    // / `CMSG_DATA` iterate strictly within `cmsg_space[..msg.msg_controllen]`.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data_ptr = libc::CMSG_DATA(cmsg);
                let header_len = data_ptr as usize - cmsg as usize;
                // On Linux glibc `cmsg_len` is `usize`, while on macOS/BSD it is `u32`.
                #[allow(clippy::unnecessary_cast)]
                let total_len = (*cmsg).cmsg_len as usize;
                if total_len >= header_len {
                    let payload_len = total_len - header_len;
                    let fd_count = payload_len / std::mem::size_of::<RawFd>();
                    for i in 0..fd_count {
                        let mut raw_fd: RawFd = 0;
                        std::ptr::copy_nonoverlapping(
                            data_ptr.add(i * std::mem::size_of::<RawFd>()),
                            (&mut raw_fd as *mut RawFd).cast::<u8>(),
                            std::mem::size_of::<RawFd>(),
                        );
                        if raw_fd >= 0 {
                            // Ensure spawned task child processes can never inherit a logind
                            // inhibitor FD (atomic via MSG_CMSG_CLOEXEC on Linux; fcntl elsewhere).
                            #[cfg(not(target_os = "linux"))]
                            {
                                let _ = libc::fcntl(raw_fd, libc::F_SETFD, libc::FD_CLOEXEC);
                            }
                            fds_out.push(OwnedFd::from_raw_fd(raw_fd));
                        }
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }

    Ok(n)
}

/// Minimal synchronous D-Bus client over a Unix stream socket supporting `SCM_RIGHTS` FD passing.
struct DbusClient {
    stream: UnixStream,
    next_serial: u32,
    unix_fds_agreed: bool,
    read_buf: Vec<u8>,
    pending_fds: Vec<OwnedFd>,
}

impl DbusClient {
    fn connect(socket_path: &Path) -> io::Result<Self> {
        let mut stream = UnixStream::connect(socket_path)?;
        stream.set_read_timeout(Some(DBUS_RPC_TIMEOUT))?;
        stream.set_write_timeout(Some(DBUS_RPC_TIMEOUT))?;

        // SASL EXTERNAL authentication using effective UID encoded as lowercase ASCII hex.
        // SAFETY: `geteuid()` takes no arguments and is always safe.
        let uid = unsafe { libc::geteuid() };
        let uid_str = uid.to_string();
        let uid_hex: String = uid_str.bytes().map(|b| format!("{b:02x}")).collect();
        let auth_cmd = format!("\0AUTH EXTERNAL {uid_hex}\r\n");
        stream.write_all(auth_cmd.as_bytes())?;
        let auth_reply = read_crlf_line(&mut stream)?;
        if !auth_reply.starts_with("OK ") {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("D-Bus AUTH EXTERNAL rejected: {auth_reply}"),
            ));
        }

        stream.write_all(b"NEGOTIATE_UNIX_FD\r\n")?;
        let fd_reply = read_crlf_line(&mut stream)?;
        let unix_fds_agreed = fd_reply.starts_with("AGREE_UNIX_FD");

        stream.write_all(b"BEGIN\r\n")?;

        let mut client = Self {
            stream,
            next_serial: 1,
            unix_fds_agreed,
            read_buf: Vec::new(),
            pending_fds: Vec::new(),
        };
        // Complete mandatory org.freedesktop.DBus.Hello handshake.
        let _ = client.call(DBUS_DEST, DBUS_PATH, DBUS_IFACE, "Hello", None, &[])?;
        Ok(client)
    }

    fn as_raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    fn has_buffered_data(&self) -> bool {
        !self.read_buf.is_empty()
    }

    fn alloc_serial(&mut self) -> u32 {
        let s = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1).max(1);
        s
    }

    fn read_exact_buffered(&mut self, len: usize) -> io::Result<Vec<u8>> {
        let mut tmp = [0u8; 4096];
        while self.read_buf.len() < len {
            let n = recv_some_with_fds(self.stream.as_raw_fd(), &mut tmp, &mut self.pending_fds)?;
            if self.pending_fds.len() > MAX_PENDING_DBUS_FDS {
                self.pending_fds.clear();
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "D-Bus peer exceeded pending Unix FD limit",
                ));
            }
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "D-Bus connection closed",
                ));
            }
            self.read_buf.extend_from_slice(&tmp[..n]);
        }
        Ok(self.read_buf.drain(..len).collect())
    }

    fn recv_message(&mut self) -> io::Result<DbusMessage> {
        let header = self.read_exact_buffered(16)?;
        if header[0] != DBUS_LITTLE_ENDIAN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported non-little-endian D-Bus message",
            ));
        }
        if header[3] != DBUS_PROTOCOL_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported D-Bus protocol version {}", header[3]),
            ));
        }
        let msg_type = header[1];
        let body_len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
        let fields_len = u32::from_le_bytes(header[12..16].try_into().unwrap()) as usize;
        if fields_len > MAX_DBUS_FIELDS_BYTES || body_len > MAX_DBUS_BODY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "D-Bus message exceeds size limits",
            ));
        }
        let padded_fields_len = align_up(fields_len, 8);
        let fields_bytes = self.read_exact_buffered(padded_fields_len)?;
        let body = self.read_exact_buffered(body_len)?;
        let fields = &fields_bytes[..fields_len];

        let mut reply_serial = None;
        let mut interface = None;
        let mut member = None;
        let mut unix_fds_count: usize = 0;

        let mut pos = 0usize;
        while pos < fields.len() {
            pos = align_up(pos, 8);
            if pos >= fields.len() {
                break;
            }
            let code = fields[pos];
            pos += 1;
            let sig = read_dbus_signature(fields, &mut pos)?;
            match (code, sig.as_str()) {
                (FIELD_INTERFACE, "s") => interface = Some(read_dbus_string(fields, &mut pos)?),
                (FIELD_MEMBER, "s") => member = Some(read_dbus_string(fields, &mut pos)?),
                (FIELD_REPLY_SERIAL, "u") => reply_serial = Some(read_u32_le(fields, &mut pos)?),
                (FIELD_UNIX_FDS, "u") => unix_fds_count = read_u32_le(fields, &mut pos)? as usize,
                (_, "s") | (_, "o") => {
                    let _ = read_dbus_string(fields, &mut pos)?;
                }
                (_, "g") => {
                    let _ = read_dbus_signature(fields, &mut pos)?;
                }
                (_, "u") => {
                    let _ = read_u32_le(fields, &mut pos)?;
                }
                _ => {
                    // Unknown header field variant: stop scanning remaining optional fields.
                    break;
                }
            }
        }

        if unix_fds_count > MAX_PENDING_DBUS_FDS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "D-Bus message exceeds Unix FD limit",
            ));
        }

        let take_fds = unix_fds_count.min(self.pending_fds.len());
        let fds = self.pending_fds.drain(..take_fds).collect();

        Ok(DbusMessage {
            msg_type,
            reply_serial,
            interface,
            member,
            body,
            fds,
        })
    }

    fn call(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        signature: Option<&str>,
        body: &[u8],
    ) -> io::Result<DbusMessage> {
        let serial = self.alloc_serial();
        let frame = encode_method_call(
            serial,
            destination,
            path,
            interface,
            member,
            signature,
            body,
        );
        self.stream.write_all(&frame)?;
        // Read replies until our matching serial arrives (discarding interleaved signals during
        // startup/re-acquire calls).
        for _ in 0..32 {
            let msg = self.recv_message()?;
            if msg.reply_serial == Some(serial) {
                if msg.msg_type == MSG_TYPE_ERROR {
                    return Err(io::Error::other(format!(
                        "D-Bus method {interface}.{member} returned error"
                    )));
                }
                return Ok(msg);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("no D-Bus reply received for {interface}.{member}"),
        ))
    }

    fn add_prepare_for_sleep_match(&mut self) -> io::Result<()> {
        let mut body = Vec::new();
        push_dbus_string(&mut body, PREPARE_FOR_SLEEP_MATCH);
        let _ = self.call(
            DBUS_DEST,
            DBUS_PATH,
            DBUS_IFACE,
            "AddMatch",
            Some("s"),
            &body,
        )?;
        Ok(())
    }

    fn logind_inhibit(
        &mut self,
        what: &str,
        who: &str,
        why: &str,
        mode: &str,
    ) -> io::Result<OwnedFd> {
        if !self.unix_fds_agreed {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "D-Bus server did not agree to NEGOTIATE_UNIX_FD",
            ));
        }
        let mut body = Vec::new();
        push_dbus_string(&mut body, what);
        push_dbus_string(&mut body, who);
        push_dbus_string(&mut body, why);
        push_dbus_string(&mut body, mode);
        let mut reply = self.call(
            LOGIND_DEST,
            LOGIND_PATH,
            LOGIND_IFACE,
            "Inhibit",
            Some("ssss"),
            &body,
        )?;
        let mut pos = 0usize;
        let idx = read_u32_le(&reply.body, &mut pos)? as usize;
        if idx >= reply.fds.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "logind Inhibit returned fd index {idx} but only {} fd(s) arrived",
                    reply.fds.len()
                ),
            ));
        }
        Ok(reply.fds.swap_remove(idx))
    }
}

fn read_crlf_line(stream: &mut UnixStream) -> io::Result<String> {
    let mut out = Vec::with_capacity(64);
    let mut b = [0u8; 1];
    while out.len() < 1024 {
        stream.read_exact(&mut b)?;
        out.push(b[0]);
        if out.ends_with(b"\r\n") {
            out.truncate(out.len() - 2);
            return String::from_utf8(out)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-utf8 SASL line"));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "D-Bus SASL line exceeded 1024 bytes",
    ))
}

fn create_wakeup_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    #[cfg(target_os = "linux")]
    // SAFETY: `fds` is a valid 2-element stack array for `pipe2(2)` with `O_CLOEXEC`.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    #[cfg(not(target_os = "linux"))]
    // SAFETY: `fds` is a valid 2-element stack array for `pipe(2)`.
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(not(target_os = "linux"))]
    // SAFETY: Both descriptors were just created by `pipe(2)`.
    unsafe {
        let _ = libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
        let _ = libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
    }
    // SAFETY: Pipe creation succeeded and returned two newly owned CLOEXEC file descriptors.
    unsafe { Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-decodes a D-Bus address parameter value (`%XX` hex escapes), rejecting malformed
/// escapes, embedded NUL bytes (`%00`), and empty results.
#[allow(dead_code)]
fn decode_dbus_address_value(raw: &str) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = if bytes[i] == b'%' {
            let hi = hex_nibble(*bytes.get(i + 1)?)?;
            let lo = hex_nibble(*bytes.get(i + 2)?)?;
            i += 3;
            (hi << 4) | lo
        } else {
            let b = bytes[i];
            i += 1;
            b
        };
        if b == 0 {
            return None;
        }
        out.push(b);
    }
    if out.is_empty() {
        return None;
    }
    Some(PathBuf::from(OsString::from_vec(out)))
}

/// Extracts the filesystem socket path from a D-Bus address string such as
/// `unix:path=/run/dbus/system_bus_socket` (ignoring abstract sockets or non-Unix transports,
/// and percent-decoding `%XX` escapes per the D-Bus address specification).
#[allow(dead_code)]
fn parse_dbus_unix_socket_path(addr: &str) -> Option<PathBuf> {
    for entry in addr.split(';') {
        let Some(rest) = entry.trim().strip_prefix("unix:") else {
            continue;
        };
        for pair in rest.split(',') {
            if let Some(raw_path) = pair.trim().strip_prefix("path=") {
                if let Some(decoded) = decode_dbus_address_value(raw_path) {
                    return Some(decoded);
                }
                break;
            }
        }
    }
    None
}

#[allow(dead_code)]
fn resolve_system_bus_path() -> PathBuf {
    std::env::var(ENV_DBUS_SYSTEM_BUS_ADDRESS)
        .ok()
        .as_deref()
        .and_then(parse_dbus_unix_socket_path)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SYSTEM_BUS_PATH))
}

/// Active Linux `systemd-logind` `PrepareForSleep` listener holding a `delay` inhibitor FD.
#[allow(dead_code)]
pub(crate) struct LinuxLogindPowerMonitor {
    stop_tx: Option<OwnedFd>,
    thread: Option<JoinHandle<()>>,
}

#[allow(dead_code)]
impl LinuxLogindPowerMonitor {
    pub(crate) fn start(tx: mpsc::Sender<SystemPowerEvent>) -> Option<Self> {
        let path = resolve_system_bus_path();
        Self::start_with_socket_path(&path, tx, PRESLEEP_ACK_HARD_DEADLINE)
    }

    pub(crate) fn start_with_socket_path(
        socket_path: &Path,
        tx: mpsc::Sender<SystemPowerEvent>,
        ack_deadline: Duration,
    ) -> Option<Self> {
        let mut client = match DbusClient::connect(socket_path) {
            Ok(c) => c,
            Err(err) => {
                debug!(
                    path = %socket_path.display(),
                    error = %err,
                    "systemd-logind D-Bus unavailable; Linux pre-sleep notifications disabled"
                );
                return None;
            }
        };
        if let Err(err) = client.add_prepare_for_sleep_match() {
            debug!(error = %err, "Failed to subscribe to PrepareForSleep; Linux pre-sleep notifications disabled");
            return None;
        }
        let delay_fd = match client.logind_inhibit(
            "sleep",
            SLEEP_INHIBIT_WHO,
            SLEEP_INHIBIT_WHY,
            "delay",
        ) {
            Ok(fd) => Some(fd),
            Err(err) => {
                debug!(error = %err, "systemd-logind delay inhibitor unavailable; continuing with PrepareForSleep signal only");
                None
            }
        };
        let (stop_rx, stop_tx) = match create_wakeup_pipe() {
            Ok(p) => p,
            Err(err) => {
                warn!(error = %err, "Failed to create shutdown pipe for Linux power monitor");
                return None;
            }
        };

        // Blocking reads in the event loop are driven by `poll(2)` so `Drop` wakes immediately.
        let _ = client.stream.set_read_timeout(None);

        let builder = std::thread::Builder::new().name("oxideswarm-linux-power".into());
        let thread = match builder.spawn(move || {
            run_logind_loop(client, delay_fd, stop_rx, tx, ack_deadline);
        }) {
            Ok(t) => t,
            Err(err) => {
                warn!(error = %err, "Failed to spawn Linux power monitor thread");
                return None;
            }
        };

        Some(Self {
            stop_tx: Some(stop_tx),
            thread: Some(thread),
        })
    }
}

impl Drop for LinuxLogindPowerMonitor {
    fn drop(&mut self) {
        // Closing the write end of the wakeup pipe immediately unblocks `poll(2)` with POLLHUP.
        drop(self.stop_tx.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[allow(dead_code)]
fn run_logind_loop(
    mut client: DbusClient,
    mut delay_fd: Option<OwnedFd>,
    stop_rx: OwnedFd,
    tx: mpsc::Sender<SystemPowerEvent>,
    ack_deadline: Duration,
) {
    let mut dedup = ResumeDeduplicator::new(RESUME_DEDUP_WINDOW);
    loop {
        if !client.has_buffered_data() {
            let mut pfds = [
                libc::pollfd {
                    fd: client.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stop_rx.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `pfds` is a valid 2-element stack array of open FDs.
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                debug!(error = %err, "Linux power monitor poll failed; exiting");
                break;
            }
            if pfds[1].revents != 0 {
                // Shutdown pipe signalled / closed.
                break;
            }
            if (pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                && (pfds[0].revents & libc::POLLIN) == 0
            {
                break;
            }
        }

        let msg = match client.recv_message() {
            Ok(m) => m,
            Err(err) => {
                debug!(error = %err, "Linux power monitor D-Bus stream closed");
                break;
            }
        };

        if msg.msg_type == MSG_TYPE_SIGNAL
            && msg.interface.as_deref() == Some(LOGIND_IFACE)
            && msg.member.as_deref() == Some("PrepareForSleep")
        {
            let mut pos = 0usize;
            let Ok(flag) = read_u32_le(&msg.body, &mut pos) else {
                continue;
            };
            let entering_sleep = flag != 0;
            if entering_sleep {
                dedup.record_suspend();
                let (ack_guard, ack_waiter) = PowerAckGuard::pair();
                match tx.try_send(SystemPowerEvent::WillSleep {
                    ack: Some(ack_guard),
                }) {
                    Ok(()) => {
                        let _ = ack_waiter.wait_timeout(ack_deadline);
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        warn!("Power event channel full on PrepareForSleep(true); releasing logind delay inhibitor immediately");
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        debug!("Power event receiver closed on PrepareForSleep(true); releasing logind delay inhibitor");
                    }
                }
                // Release the `delay` inhibitor FD so systemd-logind proceeds with sleep now.
                drop(delay_fd.take());
            } else {
                if dedup.should_emit_automatic_wake(Instant::now()) {
                    let _ = tx.try_send(SystemPowerEvent::DidWake);
                }
                // Re-acquire a fresh `delay` inhibitor FD for the next suspend cycle.
                let _ = client.stream.set_read_timeout(Some(DBUS_RPC_TIMEOUT));
                match client.logind_inhibit("sleep", SLEEP_INHIBIT_WHO, SLEEP_INHIBIT_WHY, "delay")
                {
                    Ok(fd) => delay_fd = Some(fd),
                    Err(err) => {
                        debug!(error = %err, "Failed to re-acquire logind sleep delay inhibitor after wake");
                    }
                }
                let _ = client.stream.set_read_timeout(None);
            }
        }
    }
    drop(delay_fd);
}

const LINUX_POWER_SUPPLY_ROOT: &str = "/sys/class/power_supply";
const MAX_POWER_SUPPLY_ENTRIES: usize = 64;
const MAX_SYSFS_ATTR_BYTES: u64 = 256;

fn read_sysfs_trimmed(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut buf = String::new();
    file.take(MAX_SYSFS_ATTR_BYTES)
        .read_to_string(&mut buf)
        .ok()?;
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_ascii_lowercase())
    }
}

fn is_external_supply_type(ty: &str) -> bool {
    matches!(
        ty,
        "mains"
            | "usb"
            | "usb_dcp"
            | "usb_cdp"
            | "usb_aca"
            | "usb_pd"
            | "usb_pd_drp"
            | "usb_c"
            | "wireless"
    )
}

/// Classifies a Linux `/sys/class/power_supply` directory into a [`PowerSource`] for `PWR-4`
/// (`Q115`).
///
/// - Scans all power supply nodes (not just `BAT0`/`BAT1`), so Apple Silicon `macsmc-battery`,
///   `CMB0`, and custom battery names are handled accurately.
/// - Ignores peripheral device batteries (`scope == "Device"`, e.g. Bluetooth mice/keyboards).
/// - Treats desktops/servers/VMs with no system battery and no offline AC supply as
///   [`PowerSource::Mains`].
/// - Fails closed to [`PowerSource::Unknown`] if the directory exists but cannot be read or if a
///   system battery is present with ambiguous status and no confirmed online mains adapter.
#[allow(dead_code)]
pub(crate) fn classify_linux_power_supply_dir(power_supply: &Path) -> PowerSource {
    if !power_supply.exists() {
        // Containers, VMs, and headless servers without a power_supply sysfs class run on mains.
        return PowerSource::Mains;
    }
    let Ok(entries) = std::fs::read_dir(power_supply) else {
        return PowerSource::Unknown;
    };

    let mut any_external_online = false;
    let mut any_external_offline = false;
    let mut has_system_battery = false;
    let mut any_bat_discharging = false;
    let mut any_bat_charging_or_full = false;

    for entry in entries.take(MAX_POWER_SUPPLY_ENTRIES).flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(ty) = read_sysfs_trimmed(&dir.join("type")) else {
            continue;
        };
        // Skip peripheral batteries (wireless mice, keyboards, controllers).
        if read_sysfs_trimmed(&dir.join("scope")).as_deref() == Some("device") {
            continue;
        }
        if is_external_supply_type(&ty) {
            match read_sysfs_trimmed(&dir.join("online")).as_deref() {
                Some("1") => any_external_online = true,
                Some("0") => any_external_offline = true,
                _ => {}
            }
        } else if ty == "battery" || ty == "ups" {
            has_system_battery = true;
            match read_sysfs_trimmed(&dir.join("status")).as_deref() {
                Some("discharging") => any_bat_discharging = true,
                Some("charging" | "full") => any_bat_charging_or_full = true,
                _ => {}
            }
        }
    }

    if !has_system_battery {
        // Desktop / server / container with no system battery or UPS (even if an unused USB-C
        // port exposes `ucsi-source-psy-*` with `online=0`) cannot run on battery.
        PowerSource::Mains
    } else if any_external_online {
        PowerSource::Mains
    } else if any_bat_discharging || any_external_offline {
        PowerSource::OnBattery
    } else if any_bat_charging_or_full {
        PowerSource::Mains
    } else {
        PowerSource::Unknown
    }
}

/// Live Linux `/sys/class/power_supply` power-source probe (`PWR-4`, `Q115`).
#[allow(dead_code)]
pub(crate) fn query_linux_power_source() -> PowerSource {
    classify_linux_power_supply_dir(Path::new(LINUX_POWER_SUPPLY_ROOT))
}

/// Linux `systemd-logind` `Inhibit("idle", ..., "block")` backend (`PWR-4`, design `0121` D5,
/// `Q115`). Never blocks lid-close or explicit user sleep; degrades gracefully when `logind` is
/// absent. Idempotent across repeated `set_active` calls and closes the inhibitor FD on
/// `set_active(false)` or `Drop` (and the kernel auto-closes it on crash).
#[allow(dead_code)]
pub(crate) struct LinuxLogindKeepAwakeBackend {
    socket_path: PathBuf,
    inhibit_fd: Mutex<Option<OwnedFd>>,
}

#[allow(dead_code)]
impl LinuxLogindKeepAwakeBackend {
    pub(crate) fn system() -> Self {
        Self::with_socket_path(resolve_system_bus_path())
    }

    pub(crate) fn with_socket_path(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            inhibit_fd: Mutex::new(None),
        }
    }
}

impl KeepAwakeBackend for LinuxLogindKeepAwakeBackend {
    fn set_active(&self, active: bool) -> Result<(), String> {
        let mut slot = self
            .inhibit_fd
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match (active, slot.is_some()) {
            (true, false) => {
                let mut client = DbusClient::connect(&self.socket_path)
                    .map_err(|e| format!("D-Bus connect: {e}"))?;
                let fd = client
                    .logind_inhibit(
                        "idle",
                        SLEEP_INHIBIT_WHO,
                        KEEP_AWAKE_ASSERTION_REASON,
                        "block",
                    )
                    .map_err(|e| format!("logind Inhibit(idle): {e}"))?;
                *slot = Some(fd);
            }
            (false, true) => {
                *slot = None;
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// Sends `bytes` along with one `SCM_RIGHTS` FD over `fd` (test fixture only).
    fn send_with_fd(sock_fd: RawFd, bytes: &[u8], passed_fd: RawFd) -> io::Result<()> {
        let mut iov = libc::iovec {
            iov_base: bytes.as_ptr() as *mut _,
            iov_len: bytes.len(),
        };
        // SAFETY: `CMSG_SPACE` computes exact aligned ancillary buffer size for one `RawFd`.
        let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize };
        let mut cmsg_buf = AlignedCmsgBuf::<64>::zeroed();
        assert!(
            space <= cmsg_buf.len(),
            "CMSG_SPACE({space}) exceeded AlignedCmsgBuf::<64>"
        );
        // SAFETY: `msghdr` zero-initialized before setting valid aligned stack pointers.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        // On Linux glibc `msg_controllen` is `usize`, while on macOS/BSD it is `u32`.
        #[allow(clippy::unnecessary_cast)]
        {
            msg.msg_controllen = space as _;
        }
        // SAFETY: `cmsg_buf` is aligned to `libc::cmsghdr` and has size `>= CMSG_SPACE(sizeof(RawFd))`.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            assert!(!cmsg.is_null(), "CMSG_FIRSTHDR returned null");
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            #[allow(clippy::unnecessary_cast)]
            {
                (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
            }
            std::ptr::copy_nonoverlapping(
                (&passed_fd as *const RawFd).cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                std::mem::size_of::<RawFd>(),
            );
            let sent = libc::sendmsg(sock_fd, &msg, 0);
            if sent < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    fn encode_reply(reply_serial: u32, serial: u32, unix_fds: Option<u32>, body: &[u8]) -> Vec<u8> {
        let mut fields = Vec::new();
        pad_to(&mut fields, 8);
        fields.push(FIELD_REPLY_SERIAL);
        push_dbus_signature(&mut fields, "u");
        pad_to(&mut fields, 4);
        fields.extend_from_slice(&reply_serial.to_le_bytes());
        if let Some(n_fds) = unix_fds {
            pad_to(&mut fields, 8);
            fields.push(FIELD_UNIX_FDS);
            push_dbus_signature(&mut fields, "u");
            pad_to(&mut fields, 4);
            fields.extend_from_slice(&n_fds.to_le_bytes());
        }
        let mut msg = vec![
            DBUS_LITTLE_ENDIAN,
            MSG_TYPE_METHOD_RETURN,
            0,
            DBUS_PROTOCOL_VERSION,
        ];
        msg.extend_from_slice(&(body.len() as u32).to_le_bytes());
        msg.extend_from_slice(&serial.to_le_bytes());
        msg.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        msg.extend_from_slice(&fields);
        pad_to(&mut msg, 8);
        msg.extend_from_slice(body);
        msg
    }

    fn encode_prepare_for_sleep_signal(serial: u32, entering: bool) -> Vec<u8> {
        let mut fields = Vec::new();
        push_header_field_str(&mut fields, FIELD_PATH, "o", LOGIND_PATH);
        push_header_field_str(&mut fields, FIELD_INTERFACE, "s", LOGIND_IFACE);
        push_header_field_str(&mut fields, FIELD_MEMBER, "s", "PrepareForSleep");
        push_header_field_str(&mut fields, FIELD_SIGNATURE, "g", "b");
        let body = (u32::from(entering)).to_le_bytes();
        let mut msg = vec![
            DBUS_LITTLE_ENDIAN,
            MSG_TYPE_SIGNAL,
            0,
            DBUS_PROTOCOL_VERSION,
        ];
        msg.extend_from_slice(&(body.len() as u32).to_le_bytes());
        msg.extend_from_slice(&serial.to_le_bytes());
        msg.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        msg.extend_from_slice(&fields);
        pad_to(&mut msg, 8);
        msg.extend_from_slice(&body);
        msg
    }

    /// Reads one raw D-Bus method call header+body on the server side and returns `(serial, member, body)`.
    fn server_read_call(stream: &mut UnixStream) -> io::Result<(u32, String, Vec<u8>)> {
        let mut hdr = [0u8; 16];
        stream.read_exact(&mut hdr)?;
        let body_len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
        let serial = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        let fields_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
        let padded = align_up(fields_len, 8);
        let mut fields = vec![0u8; padded];
        stream.read_exact(&mut fields)?;
        let mut body = vec![0u8; body_len];
        stream.read_exact(&mut body)?;
        let mut pos = 0usize;
        let mut member = String::new();
        while pos < fields_len {
            pos = align_up(pos, 8);
            if pos >= fields_len {
                break;
            }
            let code = fields[pos];
            pos += 1;
            let sig = read_dbus_signature(&fields, &mut pos)?;
            match (code, sig.as_str()) {
                (FIELD_MEMBER, "s") => member = read_dbus_string(&fields, &mut pos)?,
                (_, "s") | (_, "o") => {
                    let _ = read_dbus_string(&fields, &mut pos)?;
                }
                (_, "g") => {
                    let _ = read_dbus_signature(&fields, &mut pos)?;
                }
                (_, "u") => {
                    let _ = read_u32_le(&fields, &mut pos)?;
                }
                _ => break,
            }
        }
        Ok((serial, member, body))
    }

    fn server_handshake(stream: &mut UnixStream) -> io::Result<()> {
        let mut nul = [0u8; 1];
        stream.read_exact(&mut nul)?;
        assert_eq!(nul[0], 0);
        let auth = read_crlf_line(stream)?;
        assert!(auth.starts_with("AUTH EXTERNAL "));
        stream.write_all(b"OK 0123456789abcdef\r\n")?;
        let neg = read_crlf_line(stream)?;
        assert_eq!(neg, "NEGOTIATE_UNIX_FD");
        stream.write_all(b"AGREE_UNIX_FD\r\n")?;
        let begin = read_crlf_line(stream)?;
        assert_eq!(begin, "BEGIN");
        Ok(())
    }

    fn pipe_is_closed_eof(read_fd: &OwnedFd, timeout_ms: i32) -> bool {
        let mut pfd = libc::pollfd {
            fd: read_fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to an open pipe read end owned by this test.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        rc > 0 && (pfd.revents & (libc::POLLHUP | libc::POLLIN)) != 0
    }

    #[test]
    fn linux_logind_presleep_emits_will_sleep_releases_delay_fd_on_ack_and_reacquires_on_wake() {
        let tmp = tempfile::tempdir().unwrap();
        let sock_path = tmp.path().join("system_bus_socket");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let inhibit_calls = Arc::new(AtomicUsize::new(0));
        let inhibit_calls_srv = Arc::clone(&inhibit_calls);

        let (fd1_rx_tx, fd1_rx_rx) = std::sync::mpsc::sync_channel::<OwnedFd>(1);
        let (fd2_rx_tx, fd2_rx_rx) = std::sync::mpsc::sync_channel::<OwnedFd>(1);
        let (send_wake_tx, send_wake_rx) = std::sync::mpsc::sync_channel::<()>(1);

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            server_handshake(&mut stream).unwrap();

            // 1. Hello
            let (s1, m1, _) = server_read_call(&mut stream).unwrap();
            assert_eq!(m1, "Hello");
            let mut hello_body = Vec::new();
            push_dbus_string(&mut hello_body, ":1.42");
            stream
                .write_all(&encode_reply(s1, 10, None, &hello_body))
                .unwrap();

            // 2. AddMatch
            let (s2, m2, _) = server_read_call(&mut stream).unwrap();
            assert_eq!(m2, "AddMatch");
            stream.write_all(&encode_reply(s2, 11, None, &[])).unwrap();

            // 3. Initial Inhibit("sleep", ..., "delay") -> pass pipe #1 write-end via SCM_RIGHTS.
            let (s3, m3, body3) = server_read_call(&mut stream).unwrap();
            assert_eq!(m3, "Inhibit");
            let mut pos = 0;
            assert_eq!(read_dbus_string(&body3, &mut pos).unwrap(), "sleep");
            let _who = read_dbus_string(&body3, &mut pos).unwrap();
            let _why = read_dbus_string(&body3, &mut pos).unwrap();
            assert_eq!(read_dbus_string(&body3, &mut pos).unwrap(), "delay");
            inhibit_calls_srv.fetch_add(1, Ordering::AcqRel);
            let (pipe1_r, pipe1_w) = create_wakeup_pipe().unwrap();
            let reply3 = encode_reply(s3, 12, Some(1), &0u32.to_le_bytes());
            send_with_fd(stream.as_raw_fd(), &reply3, pipe1_w.as_raw_fd()).unwrap();
            drop(pipe1_w);
            let _ = fd1_rx_tx.send(pipe1_r);

            // 4. Emit PrepareForSleep(true).
            stream
                .write_all(&encode_prepare_for_sleep_signal(13, true))
                .unwrap();

            // 5. Wait for test to observe inhibitor close, then emit PrepareForSleep(false).
            send_wake_rx.recv().unwrap();
            stream
                .write_all(&encode_prepare_for_sleep_signal(14, false))
                .unwrap();

            // 6. Client must re-acquire a fresh delay inhibitor FD after wake.
            let (s4, m4, _) = server_read_call(&mut stream).unwrap();
            assert_eq!(m4, "Inhibit");
            inhibit_calls_srv.fetch_add(1, Ordering::AcqRel);
            let (pipe2_r, pipe2_w) = create_wakeup_pipe().unwrap();
            let reply4 = encode_reply(s4, 15, Some(1), &0u32.to_le_bytes());
            send_with_fd(stream.as_raw_fd(), &reply4, pipe2_w.as_raw_fd()).unwrap();
            drop(pipe2_w);
            let _ = fd2_rx_tx.send(pipe2_r);

            // Keep the fake D-Bus socket open until the client drops the monitor;
            // closing immediately would send EOF and make the monitor loop exit early.
            let mut eof = [0u8; 1];
            let _ = stream.read(&mut eof);
        });

        let (tx, mut rx) = mpsc::channel(16);
        let monitor =
            LinuxLogindPowerMonitor::start_with_socket_path(&sock_path, tx, Duration::from_secs(3))
                .expect("connect to FakeLogindBus");

        let pipe1_r = fd1_rx_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Receive WillSleep; inhibitor FD must remain held until ack is dropped.
        let ev = rx.blocking_recv().expect("WillSleep event");
        let ack = match ev {
            SystemPowerEvent::WillSleep { ack } => ack.expect("ack guard present"),
            other => panic!("expected WillSleep, got {other:?}"),
        };
        assert!(
            !pipe_is_closed_eof(&pipe1_r, 50),
            "delay inhibitor FD must remain open until PowerAckGuard is dropped"
        );
        drop(ack);
        assert!(
            pipe_is_closed_eof(&pipe1_r, 2000),
            "delay inhibitor FD must close immediately once PowerAckGuard drops"
        );

        // Trigger PrepareForSleep(false) -> expect DidWake + second delay inhibitor FD.
        send_wake_tx.send(()).unwrap();
        let ev2 = rx.blocking_recv().expect("DidWake event");
        assert!(matches!(ev2, SystemPowerEvent::DidWake));

        let pipe2_r = fd2_rx_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(inhibit_calls.load(Ordering::Acquire), 2);
        assert!(
            !pipe_is_closed_eof(&pipe2_r, 50),
            "re-acquired delay inhibitor FD should remain open while monitor is alive"
        );

        drop(monitor);
        assert!(
            pipe_is_closed_eof(&pipe2_r, 2000),
            "dropping monitor must release its delay inhibitor FD cleanly"
        );
        server.join().unwrap();
    }

    #[test]
    fn linux_logind_inhibit_fd_sets_cloexec_and_parses_dbus_address() {
        assert_eq!(
            parse_dbus_unix_socket_path("unix:path=/run/dbus/system_bus_socket"),
            Some(PathBuf::from("/run/dbus/system_bus_socket"))
        );
        assert_eq!(
            parse_dbus_unix_socket_path("unix:abstract=/tmp/x;unix:path=/custom/bus,guid=1234"),
            Some(PathBuf::from("/custom/bus"))
        );
        assert_eq!(
            parse_dbus_unix_socket_path("tcp:host=127.0.0.1,port=1234"),
            None
        );
        assert_eq!(parse_dbus_unix_socket_path("unix:path="), None);

        let tmp = tempfile::tempdir().unwrap();
        let sock_path = tmp.path().join("system_bus_socket");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let (pipe_r_tx, pipe_r_rx) = std::sync::mpsc::sync_channel::<OwnedFd>(1);

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            server_handshake(&mut stream).unwrap();
            let (s1, m1, _) = server_read_call(&mut stream).unwrap();
            assert_eq!(m1, "Hello");
            let mut hello_body = Vec::new();
            push_dbus_string(&mut hello_body, ":1.77");
            stream
                .write_all(&encode_reply(s1, 1, None, &hello_body))
                .unwrap();

            let (s2, m2, body2) = server_read_call(&mut stream).unwrap();
            assert_eq!(m2, "Inhibit");
            let mut pos = 0;
            assert_eq!(read_dbus_string(&body2, &mut pos).unwrap(), "sleep");
            let _who = read_dbus_string(&body2, &mut pos).unwrap();
            let _why = read_dbus_string(&body2, &mut pos).unwrap();
            assert_eq!(read_dbus_string(&body2, &mut pos).unwrap(), "delay");

            let (pipe_r, pipe_w) = create_wakeup_pipe().unwrap();
            let reply = encode_reply(s2, 2, Some(1), &0u32.to_le_bytes());
            send_with_fd(stream.as_raw_fd(), &reply, pipe_w.as_raw_fd()).unwrap();
            drop(pipe_w);
            let _ = pipe_r_tx.send(pipe_r);
        });

        let mut client = DbusClient::connect(&sock_path).expect("connect fake D-Bus");
        let delay_fd = client
            .logind_inhibit("sleep", SLEEP_INHIBIT_WHO, SLEEP_INHIBIT_WHY, "delay")
            .expect("receive delay inhibitor FD");
        let pipe_r = pipe_r_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Verify received SCM_RIGHTS inhibitor FD has FD_CLOEXEC set so child tasks never inherit it.
        // SAFETY: `delay_fd` is a valid live FD owned here.
        let fd_flags = unsafe { libc::fcntl(delay_fd.as_raw_fd(), libc::F_GETFD) };
        assert!(
            fd_flags >= 0 && (fd_flags & libc::FD_CLOEXEC) != 0,
            "received inhibitor FD must have FD_CLOEXEC set (flags={fd_flags})"
        );
        assert!(
            !pipe_is_closed_eof(&pipe_r, 50),
            "delay inhibitor FD must stay open while held"
        );
        drop(delay_fd);
        assert!(
            pipe_is_closed_eof(&pipe_r, 2000),
            "delay inhibitor FD must close immediately on drop"
        );
        server.join().unwrap();
    }

    #[test]
    fn linux_logind_presleep_releases_delay_fd_after_hard_deadline_if_ack_stalls() {
        let tmp = tempfile::tempdir().unwrap();
        let sock_path = tmp.path().join("system_bus_socket");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let (fd1_rx_tx, fd1_rx_rx) = std::sync::mpsc::sync_channel::<OwnedFd>(1);

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            server_handshake(&mut stream).unwrap();

            let (s1, _, _) = server_read_call(&mut stream).unwrap();
            let mut hello_body = Vec::new();
            push_dbus_string(&mut hello_body, ":1.55");
            stream
                .write_all(&encode_reply(s1, 10, None, &hello_body))
                .unwrap();

            let (s2, _, _) = server_read_call(&mut stream).unwrap();
            stream.write_all(&encode_reply(s2, 11, None, &[])).unwrap();

            let (s3, _, _) = server_read_call(&mut stream).unwrap();
            let (pipe1_r, pipe1_w) = create_wakeup_pipe().unwrap();
            let reply3 = encode_reply(s3, 12, Some(1), &0u32.to_le_bytes());
            send_with_fd(stream.as_raw_fd(), &reply3, pipe1_w.as_raw_fd()).unwrap();
            drop(pipe1_w);
            let _ = fd1_rx_tx.send(pipe1_r);

            // Emit PrepareForSleep(true) and keep the socket alive while the client stalls.
            stream
                .write_all(&encode_prepare_for_sleep_signal(13, true))
                .unwrap();
            let mut eof = [0u8; 1];
            let _ = stream.read(&mut eof);
        });

        let (tx, mut rx) = mpsc::channel(16);
        let monitor = LinuxLogindPowerMonitor::start_with_socket_path(
            &sock_path,
            tx,
            Duration::from_millis(120),
        )
        .expect("connect to FakeLogindBus");

        let pipe1_r = fd1_rx_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let ev = rx.blocking_recv().expect("WillSleep event");
        // Intentionally hold `_ack` without dropping it to simulate a stalled pre-sleep drain.
        let _ack = match ev {
            SystemPowerEvent::WillSleep { ack } => ack.expect("ack guard present"),
            other => panic!("expected WillSleep, got {other:?}"),
        };

        assert!(
            pipe_is_closed_eof(&pipe1_r, 1500),
            "delay inhibitor FD must still be released once the hard deadline elapses"
        );

        drop(monitor);
        drop(_ack);
        server.join().unwrap();
    }

    #[test]
    fn linux_logind_missing_socket_degrades_gracefully() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist.sock");
        let (tx, _rx) = mpsc::channel(16);
        assert!(LinuxLogindPowerMonitor::start_with_socket_path(
            &missing,
            tx,
            Duration::from_secs(1)
        )
        .is_none());
    }

    #[test]
    fn linux_cmsg_buffer_satisfies_cmsghdr_alignment() {
        let required = std::mem::align_of::<libc::cmsghdr>();
        assert!(std::mem::align_of::<AlignedCmsgBuf<256>>() >= required);
        assert!(std::mem::align_of::<AlignedCmsgBuf<64>>() >= required);
        let mut recv_buf = AlignedCmsgBuf::<256>::zeroed();
        let mut send_buf = AlignedCmsgBuf::<64>::zeroed();
        assert_eq!(recv_buf.as_mut_ptr() as usize % required, 0);
        assert_eq!(send_buf.as_mut_ptr() as usize % required, 0);
    }

    #[test]
    fn linux_logind_keep_awake_acquires_is_idempotent_and_closes_fd_on_release() {
        let tmp = tempfile::tempdir().unwrap();
        let sock_path = tmp.path().join("system_bus_idle.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let (pipe_r_tx, pipe_r_rx) = std::sync::mpsc::channel::<OwnedFd>();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let accept_count_srv = Arc::clone(&accept_count);

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            accept_count_srv.fetch_add(1, Ordering::SeqCst);
            server_handshake(&mut stream).unwrap();

            // 1. Hello
            let (s1, m1, _) = server_read_call(&mut stream).unwrap();
            assert_eq!(m1, "Hello");
            let mut hello_body = Vec::new();
            push_dbus_string(&mut hello_body, ":1.77");
            stream
                .write_all(&encode_reply(s1, 10, None, &hello_body))
                .unwrap();

            // 2. Inhibit("idle", ..., "block") -> pass pipe write-end via SCM_RIGHTS.
            let (s2, m2, body2) = server_read_call(&mut stream).unwrap();
            assert_eq!(m2, "Inhibit");
            let mut pos = 0usize;
            assert_eq!(read_dbus_string(&body2, &mut pos).unwrap(), "idle");
            let _who = read_dbus_string(&body2, &mut pos).unwrap();
            assert_eq!(
                read_dbus_string(&body2, &mut pos).unwrap(),
                KEEP_AWAKE_ASSERTION_REASON
            );
            assert_eq!(read_dbus_string(&body2, &mut pos).unwrap(), "block");

            let (pipe_r, pipe_w) = create_wakeup_pipe().unwrap();
            let reply2 = encode_reply(s2, 11, Some(1), &0u32.to_le_bytes());
            send_with_fd(stream.as_raw_fd(), &reply2, pipe_w.as_raw_fd()).unwrap();
            drop(pipe_w);
            let _ = pipe_r_tx.send(pipe_r);
        });

        let backend = LinuxLogindKeepAwakeBackend::with_socket_path(sock_path);
        backend.set_active(true).expect("idle inhibitor acquired");
        // Second set_active(true) must be idempotent (no second D-Bus connection).
        backend.set_active(true).unwrap();
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        let pipe_r = pipe_r_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            !pipe_is_closed_eof(&pipe_r, 50),
            "idle inhibitor FD must stay open while active"
        );

        backend.set_active(false).unwrap();
        assert!(
            pipe_is_closed_eof(&pipe_r, 1000),
            "idle inhibitor FD must close immediately on set_active(false)"
        );
        // Repeated set_active(false) is a safe no-op.
        backend.set_active(false).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn linux_logind_keep_awake_missing_socket_errors_gracefully() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing-dbus.sock");
        let backend = LinuxLogindKeepAwakeBackend::with_socket_path(missing);
        assert!(backend.set_active(true).is_err());
        assert!(backend.set_active(false).is_ok());
    }

    #[test]
    fn linux_power_supply_classifier_handles_desktop_laptop_hid_battery_and_ambiguity() {
        let tmp = tempfile::tempdir().unwrap();

        // 1. Missing directory (container / headless VM) -> Mains.
        assert_eq!(
            classify_linux_power_supply_dir(&tmp.path().join("nonexistent")),
            PowerSource::Mains
        );

        // 2. Empty directory (desktop without battery hardware) -> Mains.
        let desktop = tmp.path().join("desktop");
        std::fs::create_dir(&desktop).unwrap();
        assert_eq!(
            classify_linux_power_supply_dir(&desktop),
            PowerSource::Mains
        );

        // 3. Desktop with only a discharging wireless mouse (`scope=Device`) -> still Mains.
        let mouse = desktop.join("hidpp_battery_0");
        std::fs::create_dir(&mouse).unwrap();
        std::fs::write(mouse.join("type"), "Battery\n").unwrap();
        std::fs::write(mouse.join("scope"), "Device\n").unwrap();
        std::fs::write(mouse.join("status"), "Discharging\n").unwrap();
        assert_eq!(
            classify_linux_power_supply_dir(&desktop),
            PowerSource::Mains
        );

        // 4. Laptop on AC mains with charge threshold (`Not charging`, custom battery name) -> Mains.
        let laptop_ac = tmp.path().join("laptop_ac");
        std::fs::create_dir_all(laptop_ac.join("ACAD")).unwrap();
        std::fs::write(laptop_ac.join("ACAD/type"), "Mains\n").unwrap();
        std::fs::write(laptop_ac.join("ACAD/online"), "1\n").unwrap();
        std::fs::create_dir_all(laptop_ac.join("macsmc-battery")).unwrap();
        std::fs::write(laptop_ac.join("macsmc-battery/type"), "Battery\n").unwrap();
        std::fs::write(laptop_ac.join("macsmc-battery/scope"), "System\n").unwrap();
        std::fs::write(laptop_ac.join("macsmc-battery/status"), "Not charging\n").unwrap();
        assert_eq!(
            classify_linux_power_supply_dir(&laptop_ac),
            PowerSource::Mains
        );

        // 5. Laptop unplugged (`online=0`, `Discharging`) -> OnBattery.
        std::fs::write(laptop_ac.join("ACAD/online"), "0\n").unwrap();
        std::fs::write(laptop_ac.join("macsmc-battery/status"), "Discharging\n").unwrap();
        assert_eq!(
            classify_linux_power_supply_dir(&laptop_ac),
            PowerSource::OnBattery
        );

        // 6. System battery present, no external adapter node, ambiguous `Not charging` -> Unknown (fail closed).
        let ambiguous = tmp.path().join("ambiguous");
        std::fs::create_dir_all(ambiguous.join("CMB0")).unwrap();
        std::fs::write(ambiguous.join("CMB0/type"), "Battery\n").unwrap();
        std::fs::write(ambiguous.join("CMB0/status"), "Not charging\n").unwrap();
        assert_eq!(
            classify_linux_power_supply_dir(&ambiguous),
            PowerSource::Unknown
        );

        // 7. System battery present, no external adapter node, explicitly `Charging` -> Mains.
        std::fs::write(ambiguous.join("CMB0/status"), "Charging\n").unwrap();
        assert_eq!(
            classify_linux_power_supply_dir(&ambiguous),
            PowerSource::Mains
        );

        // 8. Desktop with unused USB-C PD controller (`online=0`) and NO system battery -> Mains.
        let desktop_usbc = tmp.path().join("desktop_usbc");
        std::fs::create_dir_all(desktop_usbc.join("ucsi-source-psy-USBC000:001")).unwrap();
        std::fs::write(
            desktop_usbc.join("ucsi-source-psy-USBC000:001/type"),
            "USB\n",
        )
        .unwrap();
        std::fs::write(
            desktop_usbc.join("ucsi-source-psy-USBC000:001/online"),
            "0\n",
        )
        .unwrap();
        assert_eq!(
            classify_linux_power_supply_dir(&desktop_usbc),
            PowerSource::Mains
        );

        // 9. Desktop on a discharging UPS (`type=UPS`, `status=Discharging`) -> OnBattery.
        let ups = tmp.path().join("ups");
        std::fs::create_dir_all(ups.join("hid-ups-0")).unwrap();
        std::fs::write(ups.join("hid-ups-0/type"), "UPS\n").unwrap();
        std::fs::write(ups.join("hid-ups-0/status"), "Discharging\n").unwrap();
        assert_eq!(
            classify_linux_power_supply_dir(&ups),
            PowerSource::OnBattery
        );
    }

    #[test]
    fn dbus_address_percent_decoding_and_malformed_escape_rejection() {
        assert_eq!(
            parse_dbus_unix_socket_path("unix:path=/tmp/my%20bus/sock%2C1%25ok"),
            Some(PathBuf::from("/tmp/my bus/sock,1%ok"))
        );
        // Truncated escape, non-hex escape, and embedded NUL (`%00`) must be rejected.
        assert_eq!(parse_dbus_unix_socket_path("unix:path=/tmp/bad%2"), None);
        assert_eq!(parse_dbus_unix_socket_path("unix:path=/tmp/bad%ZZ"), None);
        assert_eq!(
            parse_dbus_unix_socket_path("unix:path=/tmp/bad%00sock"),
            None
        );
        // Malformed first entry falls through to a valid fallback entry separated by `;`.
        assert_eq!(
            parse_dbus_unix_socket_path("unix:path=/tmp/bad%00;unix:path=/run/dbus/ok%20sock"),
            Some(PathBuf::from("/run/dbus/ok sock"))
        );
    }

    #[test]
    fn dbus_parsers_enforce_nul_terminator_and_no_interior_nuls() {
        // Missing NUL terminator (`'x'` instead of `0`) must fail.
        let mut pos = 0usize;
        let bad_str = [3u8, 0, 0, 0, b'a', b'b', b'c', b'x'];
        assert!(
            read_dbus_string(&bad_str, &mut pos).is_err(),
            "D-Bus string without NUL terminator must fail"
        );

        // Interior NUL byte inside D-Bus string must fail.
        let mut pos = 0usize;
        let nul_str = [3u8, 0, 0, 0, b'a', 0, b'c', 0];
        assert!(
            read_dbus_string(&nul_str, &mut pos).is_err(),
            "D-Bus string containing interior NUL must fail"
        );

        // Signature without NUL terminator or with interior NUL must fail.
        let mut pos = 0usize;
        let bad_sig = [1u8, b's', b'x'];
        assert!(
            read_dbus_signature(&bad_sig, &mut pos).is_err(),
            "D-Bus signature without NUL terminator must fail"
        );
        let mut pos = 0usize;
        let nul_sig = [2u8, b's', 0, 0];
        assert!(
            read_dbus_signature(&nul_sig, &mut pos).is_err(),
            "D-Bus signature containing interior NUL must fail"
        );
    }

    #[test]
    fn dbus_recv_message_rejects_bad_protocol_version_padding_overread_and_excess_fds() {
        use std::os::unix::net::UnixStream;

        // 1. Unsupported protocol version (header[3] = 2) must be rejected.
        let (mut server, client_sock) = UnixStream::pair().unwrap();
        let mut bad_ver = [0u8; 16];
        bad_ver[0] = DBUS_LITTLE_ENDIAN;
        bad_ver[1] = MSG_TYPE_SIGNAL;
        bad_ver[3] = 2; // invalid protocol version
        server.write_all(&bad_ver).unwrap();
        let mut client = DbusClient {
            stream: client_sock,
            next_serial: 1,
            unix_fds_agreed: false,
            read_buf: Vec::new(),
            pending_fds: Vec::new(),
        };
        assert!(
            client.recv_message().is_err(),
            "D-Bus message with protocol version != 1 must be rejected"
        );

        // 2. Truncated header field that relies on trailing 8-byte padding bytes must fail.
        let (mut server2, client_sock2) = UnixStream::pair().unwrap();
        let mut hdr = [0u8; 16];
        hdr[0] = DBUS_LITTLE_ENDIAN;
        hdr[1] = MSG_TYPE_SIGNAL;
        hdr[3] = DBUS_PROTOCOL_VERSION;
        // Declare fields_len = 5 (padded_fields_len = 8):
        // byte 0 = FIELD_REPLY_SERIAL (5), bytes 1..=3 = sig "u" (`[1, b'u', 0]`),
        // byte 4 = 1st byte of u32 (only 1 of 4 bytes inside fields_len; remaining 3 are in padding!).
        hdr[12..16].copy_from_slice(&5u32.to_le_bytes());
        let padded_fields = [FIELD_REPLY_SERIAL, 1, b'u', 0, 42, 0, 0, 0];
        server2.write_all(&hdr).unwrap();
        server2.write_all(&padded_fields).unwrap();
        let mut client2 = DbusClient {
            stream: client_sock2,
            next_serial: 1,
            unix_fds_agreed: false,
            read_buf: Vec::new(),
            pending_fds: Vec::new(),
        };
        assert!(
            client2.recv_message().is_err(),
            "truncated header field must not read into 8-byte padding bytes"
        );

        // 3. Excessive FIELD_UNIX_FDS count must be rejected instead of silently accepted.
        let (mut server3, client_sock3) = UnixStream::pair().unwrap();
        let mut hdr3 = [0u8; 16];
        hdr3[0] = DBUS_LITTLE_ENDIAN;
        hdr3[1] = MSG_TYPE_SIGNAL;
        hdr3[3] = DBUS_PROTOCOL_VERSION;
        let mut fd_fields = [0u8; 8];
        fd_fields[0] = FIELD_UNIX_FDS;
        fd_fields[1] = 1;
        fd_fields[2] = b'u';
        fd_fields[3] = 0;
        fd_fields[4..8].copy_from_slice(&1000u32.to_le_bytes());
        hdr3[12..16].copy_from_slice(&(fd_fields.len() as u32).to_le_bytes());
        server3.write_all(&hdr3).unwrap();
        server3.write_all(&fd_fields).unwrap();
        let mut client3 = DbusClient {
            stream: client_sock3,
            next_serial: 1,
            unix_fds_agreed: true,
            read_buf: Vec::new(),
            pending_fds: Vec::new(),
        };
        assert!(
            client3.recv_message().is_err(),
            "excessive FIELD_UNIX_FDS count must be rejected"
        );
    }
}
