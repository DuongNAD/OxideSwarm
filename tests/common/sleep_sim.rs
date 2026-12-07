//! Cross-platform sleep simulation test harness (`PWR-1`, design 0121 D2).
//!
//! Simulates a contributor laptop entering sleep mid-task **without** touching OS power plans,
//! wake timers, or host sleep state (Rule `O-R5`):
//!
//! - [`BlackHoleTcpProxy`]: relays TCP traffic between a worker and the master; when frozen,
//!   silently drops bytes in both directions without sending TCP FIN or RST (matching a sleeping
//!   machine behind Wi-Fi/NAT). Optional `drop_existing_on_thaw` keeps pre-sleep connections
//!   silently black-holed after wake while accepting fresh reconnect sockets immediately.
//! - [`ProcessTreeFreezer`]: suspends a spawned worker process **and its entire descendant tree**
//!   (Unix: `SIGSTOP`/`SIGCONT` across descendant PIDs and non-test process groups; Windows:
//!   `CreateToolhelp32Snapshot` + `SuspendThread`/`ResumeThread` across every thread in the tree).
//! - [`FrozenGuard`]: RAII guard that unconditionally thaws every frozen process/thread on drop
//!   so panics or timeouts never leak stopped processes in CI.

#![allow(dead_code)]

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// Loopback TCP proxy that can silently black-hole traffic without sending FIN/RST.
pub struct BlackHoleTcpProxy {
    listen_addr: SocketAddr,
    state: Arc<ProxyState>,
    accept_task: JoinHandle<()>,
}

struct ProxyState {
    frozen: AtomicBool,
    drop_existing_on_thaw: AtomicBool,
    freeze_gen: AtomicU64,
    state_changed: Notify,
}

impl ProxyState {
    fn is_connection_blackholed(&self, conn_gen: u64) -> bool {
        if self.frozen.load(Ordering::Acquire) {
            return true;
        }
        self.drop_existing_on_thaw.load(Ordering::Acquire)
            && conn_gen < self.freeze_gen.load(Ordering::Acquire)
    }

    fn is_permanently_blackholed(&self, conn_gen: u64) -> bool {
        self.drop_existing_on_thaw.load(Ordering::Acquire)
            && conn_gen < self.freeze_gen.load(Ordering::Acquire)
    }
}

impl BlackHoleTcpProxy {
    /// Starts a proxy listening on `127.0.0.1:0` and forwarding to `upstream`.
    ///
    /// By default `drop_existing_on_thaw` is `true`, modeling a NAT/Wi-Fi state-table drop during
    /// sleep: pre-sleep sockets stay silently dead after [`thaw`](Self::thaw) while freshly opened
    /// reconnect sockets forward immediately.
    pub async fn start(upstream: SocketAddr) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let listen_addr = listener.local_addr()?;
        let state = Arc::new(ProxyState {
            frozen: AtomicBool::new(false),
            drop_existing_on_thaw: AtomicBool::new(true),
            freeze_gen: AtomicU64::new(0),
            state_changed: Notify::new(),
        });
        let accept_state = Arc::clone(&state);
        let accept_task = tokio::spawn(async move {
            loop {
                let Ok((client, _)) = listener.accept().await else {
                    break;
                };
                let st = Arc::clone(&accept_state);
                tokio::spawn(async move {
                    handle_proxy_conn(client, upstream, st).await;
                });
            }
        });
        Ok(Self {
            listen_addr,
            state,
            accept_task,
        })
    }

    /// Address workers should connect to instead of the master directly.
    pub fn addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// Configures whether connections opened before a [`freeze`](Self::freeze) remain silently
    /// black-holed after [`thaw`](Self::thaw) (`true` = NAT drop; `false` = resume existing
    /// connection).
    pub fn set_drop_existing_on_thaw(&self, drop_existing: bool) {
        self.state
            .drop_existing_on_thaw
            .store(drop_existing, Ordering::Release);
        self.state.state_changed.notify_waiters();
    }

    /// Enters black-hole mode without closing active sockets (no FIN/RST).
    pub fn freeze(&self) {
        self.state.freeze_gen.fetch_add(1, Ordering::AcqRel);
        self.state.frozen.store(true, Ordering::Release);
        self.state.state_changed.notify_waiters();
    }

    /// Leaves black-hole mode so new connections (and existing ones when
    /// `drop_existing_on_thaw == false`) forward normally.
    pub fn thaw(&self) {
        self.state.frozen.store(false, Ordering::Release);
        self.state.state_changed.notify_waiters();
    }

    /// True while the proxy is currently frozen.
    pub fn is_frozen(&self) -> bool {
        self.state.frozen.load(Ordering::Acquire)
    }
}

impl Drop for BlackHoleTcpProxy {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

async fn handle_proxy_conn(
    mut client: TcpStream,
    upstream_addr: SocketAddr,
    state: Arc<ProxyState>,
) {
    let conn_gen = state.freeze_gen.load(Ordering::Acquire);
    // If the worker connects while frozen, hold the socket open and silent (no FIN/RST) until
    // thawed or closed by the client.
    while state.frozen.load(Ordering::Acquire) {
        let notified = state.state_changed.notified();
        if !state.frozen.load(Ordering::Acquire) {
            break;
        }
        let mut sink = [0u8; 4096];
        tokio::select! {
            _ = notified => {}
            res = client.read(&mut sink) => {
                match res {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        }
    }
    if state.is_permanently_blackholed(conn_gen) {
        drain_silently_until_closed(client).await;
        return;
    }

    let Ok(upstream) = TcpStream::connect(upstream_addr).await else {
        return;
    };
    let _ = client.set_nodelay(true);
    let _ = upstream.set_nodelay(true);

    let (c_read, c_write) = client.into_split();
    let (u_read, u_write) = upstream.into_split();

    let st_a = Arc::clone(&state);
    let st_b = Arc::clone(&state);
    let c2u = tokio::spawn(relay_one_way(c_read, u_write, conn_gen, st_a));
    let u2c = tokio::spawn(relay_one_way(u_read, c_write, conn_gen, st_b));

    let _ = tokio::join!(c2u, u2c);
}

async fn drain_silently_until_closed(mut stream: TcpStream) {
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

async fn relay_one_way(
    mut reader: tokio::net::tcp::OwnedReadHalf,
    mut writer: tokio::net::tcp::OwnedWriteHalf,
    conn_gen: u64,
    state: Arc<ProxyState>,
) {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => {
                // Only propagate FIN when the connection is NOT black-holed; while black-holed we
                // keep the peer half open so neither side sees FIN/RST prematurely.
                if !state.is_connection_blackholed(conn_gen) {
                    let _ = writer.shutdown().await;
                    break;
                }
                // Wait until thawed (or aborted on proxy drop) without closing `writer`.
                loop {
                    let notified = state.state_changed.notified();
                    if !state.is_connection_blackholed(conn_gen) {
                        let _ = writer.shutdown().await;
                        return;
                    }
                    notified.await;
                }
            }
            Ok(n) => {
                if state.is_connection_blackholed(conn_gen) {
                    // Drop bytes silently without closing either half.
                    continue;
                }
                if writer.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
            Err(_) => {
                if !state.is_connection_blackholed(conn_gen) {
                    let _ = writer.shutdown().await;
                }
                break;
            }
        }
    }
}

/// Cross-platform freezer for a worker process and every descendant process/thread it spawned.
pub struct ProcessTreeFreezer;

/// RAII guard returned by [`ProcessTreeFreezer::freeze`].
///
/// Unconditionally resumes every suspended process/thread on [`thaw`](Self::thaw) or `Drop` so
/// test failures or timeouts never leak frozen processes.
pub struct FrozenGuard {
    thawed: bool,
    #[cfg(unix)]
    pids: Vec<libc::pid_t>,
    #[cfg(unix)]
    pgids: Vec<libc::pid_t>,
    #[cfg(windows)]
    threads: Vec<SuspendedThread>,
}

#[cfg(windows)]
struct SuspendedThread {
    raw_handle: usize,
}

#[cfg(windows)]
impl SuspendedThread {
    fn from_handle(handle: windows_sys::Win32::Foundation::HANDLE) -> Self {
        Self {
            raw_handle: handle as usize,
        }
    }

    fn as_handle(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.raw_handle as windows_sys::Win32::Foundation::HANDLE
    }
}

impl FrozenGuard {
    /// Number of OS targets (PIDs on Unix, threads on Windows) currently frozen by this guard.
    pub fn frozen_target_count(&self) -> usize {
        #[cfg(unix)]
        {
            self.pids.len()
        }
        #[cfg(windows)]
        {
            self.threads.len()
        }
    }

    /// Resumes every frozen process/thread immediately (idempotent).
    pub fn thaw(mut self) {
        self.thaw_inner();
    }

    fn thaw_inner(&mut self) {
        if self.thawed {
            return;
        }
        self.thawed = true;
        #[cfg(unix)]
        {
            for &pgid in &self.pgids {
                // SAFETY: `pgid` is a positive non-self process group id discovered from the
                // target worker's process tree; `kill(-pgid, SIGCONT)` safely resumes the group.
                unsafe {
                    let _ = libc::kill(-pgid, libc::SIGCONT);
                }
            }
            for &pid in &self.pids {
                // SAFETY: `pid` is a positive non-self process id discovered from the target
                // worker's process tree; `kill(pid, SIGCONT)` safely resumes the process.
                unsafe {
                    let _ = libc::kill(pid, libc::SIGCONT);
                }
            }
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::Threading::ResumeThread;

            for thread in self.threads.drain(..) {
                let h = thread.as_handle();
                // SAFETY: `h` is a valid thread handle opened with `THREAD_SUSPEND_RESUME` by
                // `freeze_windows` and suspended exactly once; we resume once and close it once.
                unsafe {
                    let _ = ResumeThread(h);
                    let _ = CloseHandle(h);
                }
            }
        }
    }
}

impl Drop for FrozenGuard {
    fn drop(&mut self) {
        self.thaw_inner();
    }
}

impl ProcessTreeFreezer {
    /// Suspends `root_pid` and every descendant process/thread currently rooted under it.
    ///
    /// Performs two passes so any child spawned mid-freeze is also caught without double-suspending
    /// already-frozen threads. Refuses to freeze the current test process itself.
    pub fn freeze(root_pid: u32) -> io::Result<FrozenGuard> {
        if root_pid == 0 || root_pid == std::process::id() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing to freeze invalid or self pid {root_pid}"),
            ));
        }
        #[cfg(unix)]
        {
            freeze_unix(root_pid)
        }
        #[cfg(windows)]
        {
            freeze_windows(root_pid)
        }
    }
}

#[cfg(unix)]
fn collect_unix_process_table() -> io::Result<Vec<(i32, i32, i32)>> {
    #[cfg(target_os = "linux")]
    {
        let mut rows = Vec::new();
        for entry in std::fs::read_dir("/proc")? {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let Ok(pid) = name_str.parse::<i32>() else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            // `comm` in `/proc/<pid>/stat` is wrapped in `(...)` and may contain spaces/parens.
            let Some(rparen) = stat.rfind(')') else {
                continue;
            };
            let rest = stat.get(rparen + 1..).unwrap_or_default();
            let mut fields = rest.split_whitespace();
            let _state = fields.next();
            let Some(ppid) = fields.next().and_then(|s| s.parse::<i32>().ok()) else {
                continue;
            };
            let Some(pgid) = fields.next().and_then(|s| s.parse::<i32>().ok()) else {
                continue;
            };
            rows.push((pid, ppid, pgid));
        }
        Ok(rows)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let out = std::process::Command::new("ps")
            .args(["-eo", "pid=,ppid=,pgid="])
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "ps failed with status {}",
                out.status
            )));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut rows = Vec::new();
        for line in stdout.lines() {
            let mut parts = line.split_whitespace();
            let (Some(pid), Some(ppid), Some(pgid)) = (
                parts.next().and_then(|s| s.parse::<i32>().ok()),
                parts.next().and_then(|s| s.parse::<i32>().ok()),
                parts.next().and_then(|s| s.parse::<i32>().ok()),
            ) else {
                continue;
            };
            rows.push((pid, ppid, pgid));
        }
        Ok(rows)
    }
}

#[cfg(unix)]
fn freeze_unix(root_pid: u32) -> io::Result<FrozenGuard> {
    use std::collections::{HashMap, HashSet, VecDeque};

    let root = i32::try_from(root_pid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "pid overflows i32"))?;
    let self_pid = i32::try_from(std::process::id()).unwrap_or(0);
    // SAFETY: `getpgrp()` is always safe to call and takes no arguments.
    let self_pgid = unsafe { libc::getpgrp() };

    let mut frozen_pids = HashSet::new();
    let mut frozen_pgids = HashSet::new();
    let mut guard = FrozenGuard {
        thawed: false,
        pids: Vec::new(),
        pgids: Vec::new(),
    };

    for _pass in 0..2 {
        let table = collect_unix_process_table()?;
        let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
        let mut pgid_of: HashMap<i32, i32> = HashMap::new();
        for (pid, ppid, pgid) in table {
            children.entry(ppid).or_default().push(pid);
            pgid_of.insert(pid, pgid);
        }

        let mut queue = VecDeque::new();
        let mut visited = HashSet::new();
        if pgid_of.contains_key(&root) {
            queue.push_back(root);
            visited.insert(root);
        }
        while let Some(pid) = queue.pop_front() {
            if let Some(kids) = children.get(&pid) {
                for &kid in kids {
                    if kid > 0 && kid != self_pid && visited.insert(kid) {
                        queue.push_back(kid);
                    }
                }
            }
        }

        for pid in &visited {
            if let Some(&pgid) = pgid_of.get(pid) {
                if pgid > 0 && pgid != self_pgid && frozen_pgids.insert(pgid) {
                    // SAFETY: `pgid` is positive and strictly distinct from our test process group;
                    // `kill(-pgid, SIGSTOP)` freezes the child task's entire process group.
                    unsafe {
                        let _ = libc::kill(-pgid, libc::SIGSTOP);
                    }
                    guard.pgids.push(pgid);
                }
            }
            if *pid > 0 && *pid != self_pid && frozen_pids.insert(*pid) {
                // SAFETY: `pid` is a positive non-self PID in the worker tree; `SIGSTOP` is safe.
                unsafe {
                    let _ = libc::kill(*pid, libc::SIGSTOP);
                }
                guard.pids.push(*pid);
            }
        }
    }

    if guard.pids.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("process {root_pid} not found for freezing"),
        ));
    }

    Ok(guard)
}

#[cfg(windows)]
fn collect_windows_descendant_pids(root_pid: u32) -> io::Result<std::collections::HashSet<u32>> {
    use std::collections::{HashMap, HashSet, VecDeque};
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    // SAFETY: `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)` takes no pointers and returns a
    // kernel snapshot handle or `INVALID_HANDLE_VALUE`.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE || snap.is_null() {
        return Err(io::Error::last_os_error());
    }

    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut exists = HashSet::new();
    // SAFETY: `PROCESSENTRY32W` is a plain C struct; zero-initializing and setting `dwSize` is
    // required by the Win32 `Process32FirstW` / `Process32NextW` contract.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

    // SAFETY: `snap` is a valid ToolHelp process snapshot and `entry.dwSize` is initialized.
    let mut ok = unsafe { Process32FirstW(snap, &mut entry) };
    while ok != 0 {
        exists.insert(entry.th32ProcessID);
        children
            .entry(entry.th32ParentProcessID)
            .or_default()
            .push(entry.th32ProcessID);
        // SAFETY: `snap` and `entry` remain valid for the duration of the loop.
        ok = unsafe { Process32NextW(snap, &mut entry) };
    }
    // SAFETY: `snap` is a valid handle returned by `CreateToolhelp32Snapshot`.
    unsafe {
        let _ = CloseHandle(snap);
    }

    let self_pid = std::process::id();
    let mut tree = HashSet::new();
    let mut queue = VecDeque::new();
    if exists.contains(&root_pid) && root_pid != self_pid {
        tree.insert(root_pid);
        queue.push_back(root_pid);
    }
    while let Some(pid) = queue.pop_front() {
        if let Some(kids) = children.get(&pid) {
            for &kid in kids {
                if kid != 0 && kid != self_pid && tree.insert(kid) {
                    queue.push_back(kid);
                }
            }
        }
    }
    Ok(tree)
}

#[cfg(windows)]
fn freeze_windows(root_pid: u32) -> io::Result<FrozenGuard> {
    use std::collections::HashSet;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentThreadId, OpenThread, SuspendThread, THREAD_SUSPEND_RESUME,
    };

    // SAFETY: `GetCurrentThreadId()` takes no arguments and is always safe.
    let self_tid = unsafe { GetCurrentThreadId() };
    let mut suspended_tids = HashSet::new();
    let mut guard = FrozenGuard {
        thawed: false,
        threads: Vec::new(),
    };

    for _pass in 0..2 {
        let pids = collect_windows_descendant_pids(root_pid)?;
        if pids.is_empty() && guard.threads.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("process {root_pid} not found for freezing"),
            ));
        }

        // SAFETY: `CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)` takes no pointers and returns
        // a valid snapshot handle or `INVALID_HANDLE_VALUE`.
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: `THREADENTRY32` is a plain C struct; zeroing and setting `dwSize` is required.
        let mut te: THREADENTRY32 = unsafe { std::mem::zeroed() };
        te.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;

        // SAFETY: `snap` is valid and `te.dwSize` is set.
        let mut ok = unsafe { Thread32First(snap, &mut te) };
        while ok != 0 {
            if pids.contains(&te.th32OwnerProcessID)
                && te.th32ThreadID != self_tid
                && !suspended_tids.contains(&te.th32ThreadID)
            {
                // SAFETY: `OpenThread` opens a target thread in our worker process tree with
                // `THREAD_SUSPEND_RESUME`; null return indicates the thread exited or is inaccessible.
                let handle = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, te.th32ThreadID) };
                if !handle.is_null() {
                    // SAFETY: `handle` is a non-null thread handle opened with `THREAD_SUSPEND_RESUME`.
                    let prev = unsafe { SuspendThread(handle) };
                    if prev != u32::MAX {
                        suspended_tids.insert(te.th32ThreadID);
                        guard.threads.push(SuspendedThread::from_handle(handle));
                    } else {
                        // SAFETY: `handle` was opened by `OpenThread` and not stored in `guard`.
                        unsafe {
                            let _ = CloseHandle(handle);
                        }
                    }
                }
            }
            // SAFETY: `snap` and `te` remain valid across iteration.
            ok = unsafe { Thread32Next(snap, &mut te) };
        }
        // SAFETY: `snap` is a valid snapshot handle.
        unsafe {
            let _ = CloseHandle(snap);
        }
    }

    if guard.threads.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no suspendable threads found for process tree {root_pid}"),
        ));
    }

    Ok(guard)
}
