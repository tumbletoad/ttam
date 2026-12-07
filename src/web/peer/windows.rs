//! The owner of a client socket on Windows, read from the owner-module
//! connection table (`GetExtendedTcpTable` with
//! `TCP_TABLE_OWNER_MODULE_CONNECTIONS`). The table names the process that
//! created each endpoint and when. No call takes an address to look up one
//! row, so each read copies the whole IPv4 table, and one copy serves every
//! connection of a batch that was accepted before it.
//!
//! A row's PID can outlive its process and be given to another. The check
//! opens the PID once and reads, on that one handle, the creation time and
//! the token user. A handle keeps its process object, and so its PID, from
//! going to another process; a process created no later than the endpoint
//! that holds the PID now held it when the endpoint was created, so it is
//! the endpoint's creator.

use super::Peer;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, FILETIME, HANDLE, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP_STATE_ESTAB, MIB_TCPROW_OWNER_MODULE, MIB_TCPTABLE_OWNER_MODULE,
    TCP_TABLE_OWNER_MODULE_CONNECTIONS,
};
use windows_sys::Win32::Networking::WinSock::AF_INET;
use windows_sys::Win32::Security::{
    GetLengthSid, GetTokenInformation, IsValidSid, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};

/// The table's first size, in 8-byte words: room for about 400 rows, so a
/// machine with few connections asks only once.
const FIRST_WORDS: usize = 8 * 1024;
/// The largest table copied, about 400,000 rows. A larger table fails the
/// check of every connection.
const MAX_BYTES: usize = 64 << 20;

/// One row of the table, as the check reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Row {
    pub(super) state: i32,
    pub(super) local: SocketAddrV4,
    pub(super) remote: SocketAddrV4,
    pub(super) pid: u32,
    /// When the endpoint was created, as a FILETIME.
    pub(super) created: u64,
}

/// What one handle to a process tells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Process {
    /// When the process was created, as a FILETIME.
    pub(super) created: u64,
    /// The SID of its token's user.
    pub(super) user: Vec<u8>,
}

/// The client's endpoint of the connection from `peer` to `local`: the one
/// established row whose local end is `peer` and whose remote end is
/// `local`. None when no row or more than one has them.
pub(super) fn endpoint(
    rows: impl IntoIterator<Item = Row>,
    peer: SocketAddrV4,
    local: SocketAddrV4,
) -> Option<Row> {
    let mut found = rows
        .into_iter()
        .filter(|row| row.state == MIB_TCP_STATE_ESTAB && row.local == peer && row.remote == local);
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// Whether the endpoint is `user`'s: its process, read on one handle, was
/// created no later than the endpoint and runs as `user`. A process that
/// could not be read is no one's.
pub(super) fn decide(endpoint: &Row, process: Option<&Process>, user: &[u8]) -> Peer {
    match process {
        Some(process)
            if endpoint.created != 0
                && process.created <= endpoint.created
                && process.user == user =>
        {
            Peer::Ours
        }
        _ => Peer::NotOurs,
    }
}

/// The table buffer, kept between batches since asking for the size enumerates
/// the table too, and this process's user.
pub(crate) struct Owners {
    table: Vec<u64>,
    /// None when this process's own user could not be read: then nothing is
    /// ours.
    user: Option<Vec<u8>>,
    #[cfg(test)]
    copies: usize,
}

impl Owners {
    pub(crate) fn new() -> Self {
        Self::of(own_user())
    }

    fn of(user: Option<Vec<u8>>) -> Self {
        Self {
            table: Vec::new(),
            user,
            #[cfg(test)]
            copies: 0,
        }
    }

    /// Owners judged against `user` instead of this process's.
    #[cfg(test)]
    pub(crate) fn for_user(user: Vec<u8>) -> Self {
        Self::of(Some(user))
    }

    /// How many times the table was copied.
    #[cfg(test)]
    pub(crate) fn copies(&self) -> usize {
        self.copies
    }

    pub(crate) fn batch(&mut self) -> Batch<'_> {
        Batch {
            owners: self,
            copied: None,
        }
    }

    /// Copy the table into the buffer, whether it could be.
    fn copy(&mut self) -> bool {
        #[cfg(test)]
        {
            self.copies += 1;
        }
        if self.table.is_empty() {
            self.table = vec![0; FIRST_WORDS];
        }
        // The table can grow between the size asked and the copy.
        for _ in 0..4 {
            let mut size = u32::try_from(self.table.len() * 8).unwrap_or(u32::MAX);
            // SAFETY: the pointer and `size` describe the buffer, which is
            // 8-byte aligned as the table's rows need.
            let result = unsafe {
                GetExtendedTcpTable(
                    self.table.as_mut_ptr().cast(),
                    &mut size,
                    0,
                    u32::from(AF_INET),
                    TCP_TABLE_OWNER_MODULE_CONNECTIONS,
                    0,
                )
            };
            match result {
                NO_ERROR => return true,
                ERROR_INSUFFICIENT_BUFFER => {
                    let need = size as usize;
                    if need > MAX_BYTES {
                        return false;
                    }
                    // Room for rows added before the next call, within the cap.
                    let want = (need + need / 4).min(MAX_BYTES);
                    self.table = vec![0; want.div_ceil(8)];
                }
                _ => return false,
            }
        }
        false
    }

    /// The rows of the last copy.
    fn rows(&self) -> impl Iterator<Item = Row> + '_ {
        let start = std::mem::offset_of!(MIB_TCPTABLE_OWNER_MODULE, table);
        let room = (self.table.len() * 8).saturating_sub(start)
            / std::mem::size_of::<MIB_TCPROW_OWNER_MODULE>();
        let count = self.table.first().map_or(0, |word| {
            // dwNumEntries, the first four bytes.
            u32::from_ne_bytes(word.to_ne_bytes()[..4].try_into().expect("four bytes")) as usize
        });
        let rows: &[MIB_TCPROW_OWNER_MODULE] = if self.table.is_empty() {
            &[]
        } else {
            // SAFETY: the rows start `start` bytes into the buffer, which is
            // 8-byte aligned as a row is, and at most `room` rows fit in it.
            // Every bit pattern is a valid row.
            unsafe {
                std::slice::from_raw_parts(
                    self.table.as_ptr().cast::<u8>().add(start).cast(),
                    count.min(room),
                )
            }
        };
        rows.iter().map(|row| Row {
            state: row.dwState as i32,
            local: address(row.dwLocalAddr, row.dwLocalPort),
            remote: address(row.dwRemoteAddr, row.dwRemotePort),
            pid: row.dwOwningPid,
            created: row.liCreateTimestamp as u64,
        })
    }
}

/// The owners of one batch of connections, all accepted before it was made.
/// The table is copied when the first of them is checked.
pub(crate) struct Batch<'a> {
    owners: &'a mut Owners,
    /// Whether the table was copied for this batch, once it was tried.
    copied: Option<bool>,
}

impl Batch<'_> {
    /// Whether the client end of the connection from `peer` to `local`
    /// belongs to this user. The table names it by its addresses alone.
    pub(crate) fn check(
        &mut self,
        _stream: &std::net::TcpStream,
        peer: SocketAddr,
        local: SocketAddr,
    ) -> Peer {
        let (SocketAddr::V4(peer), SocketAddr::V4(local)) = (peer, local) else {
            return Peer::NotOurs;
        };
        if !*self.copied.get_or_insert_with(|| self.owners.copy()) {
            return Peer::NotOurs;
        }
        let Some(user) = &self.owners.user else {
            return Peer::NotOurs;
        };
        let Some(row) = endpoint(self.owners.rows(), peer, local) else {
            return Peer::NotOurs;
        };
        decide(&row, process(row.pid).as_ref(), user)
    }
}

/// An address as a row holds it: the IPv4 address in network order, and the
/// port in network order in the low 16 bits, whose upper bits mean nothing.
fn address(ip: u32, port: u32) -> SocketAddrV4 {
    SocketAddrV4::new(
        Ipv4Addr::from(ip.to_ne_bytes()),
        u16::from_be((port & 0xffff) as u16),
    )
}

/// The creation time and user of process `pid`, both read on one handle.
pub(super) fn process(pid: u32) -> Option<Process> {
    // SAFETY: OpenProcess takes a value PID and no borrowed pointers.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` is a handle just opened that nothing else owns.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw as RawHandle) };
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: the handle is live and every output is a writable FILETIME.
    let read = unsafe {
        GetProcessTimes(
            handle.as_raw_handle() as HANDLE,
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    };
    if read == 0 {
        return None;
    }
    Some(Process {
        created: (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime),
        user: token_user(handle.as_raw_handle() as HANDLE)?,
    })
}

/// The SID of this process's user.
fn own_user() -> Option<Vec<u8>> {
    // SAFETY: GetCurrentProcess has no preconditions; its pseudo handle needs
    // no closing.
    token_user(unsafe { GetCurrentProcess() })
}

/// The SID of the user of `process`'s token.
fn token_user(process: HANDLE) -> Option<Vec<u8>> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: the process handle is live and `raw` is a writable HANDLE.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw) } == 0 {
        return None;
    }
    // SAFETY: `raw` is a token just opened that nothing else owns.
    let token = unsafe { OwnedHandle::from_raw_handle(raw as RawHandle) };
    let token = token.as_raw_handle() as HANDLE;
    let mut length = 0;
    // SAFETY: a null buffer of length 0 asks for the length, which is written
    // to `length`.
    unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut length) };
    if (length as usize) < std::mem::size_of::<TOKEN_USER>() {
        return None;
    }
    let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
    // SAFETY: the buffer holds `length` bytes, 8-byte aligned as TOKEN_USER is.
    let read = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            length,
            &mut length,
        )
    };
    if read == 0 {
        return None;
    }
    // SAFETY: the call filled the buffer with a TOKEN_USER whose SID points
    // into the same buffer, which lives until the bytes are copied.
    unsafe {
        let sid = (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        if IsValidSid(sid) == 0 {
            return None;
        }
        let bytes = GetLengthSid(sid) as usize;
        Some(std::slice::from_raw_parts(sid.cast::<u8>(), bytes).to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    const CLIENT: &str = "127.0.0.1:50000";
    const SERVER: &str = "127.0.0.1:8123";
    /// 2026-11-23 12:00 UTC as a FILETIME.
    const NOON: u64 = 134_399_088_000_000_000;
    const MS: u64 = 10_000;
    /// S-1-5-21-1-2-3-1001 and S-1-5-21-1-2-3-1002.
    const ME: &[u8] = &[
        1, 5, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 0xe9, 3, 0, 0,
    ];
    const SOMEONE: &[u8] = &[
        1, 5, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 0xea, 3, 0, 0,
    ];
    /// S-1-5-18, LocalSystem.
    const SYSTEM: &[u8] = &[1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];

    fn v4(text: &str) -> SocketAddrV4 {
        text.parse().unwrap()
    }

    fn row(state: i32, local: &str, remote: &str, pid: u32) -> Row {
        Row {
            state,
            local: v4(local),
            remote: v4(remote),
            pid,
            created: NOON,
        }
    }

    fn client(pid: u32) -> Row {
        row(MIB_TCP_STATE_ESTAB, CLIENT, SERVER, pid)
    }

    /// The server's own end of the same connection.
    fn server() -> Row {
        row(MIB_TCP_STATE_ESTAB, SERVER, CLIENT, 1)
    }

    fn found(rows: Vec<Row>) -> Option<u32> {
        endpoint(rows, v4(CLIENT), v4(SERVER)).map(|row| row.pid)
    }

    #[test]
    fn the_one_established_row_of_the_client_end_is_its_endpoint() {
        assert_eq!(found(vec![server(), client(42)]), Some(42));
        assert_eq!(found(vec![client(42)]), Some(42));
    }

    #[test]
    fn no_row_with_the_four_addresses_is_no_endpoint() {
        assert_eq!(found(vec![]), None);
        assert_eq!(found(vec![server()]), None, "the server's own end");
        let other_port = row(MIB_TCP_STATE_ESTAB, "127.0.0.1:50001", SERVER, 42);
        let other_ip = row(MIB_TCP_STATE_ESTAB, "127.0.0.2:50000", SERVER, 42);
        let other_server_port = row(MIB_TCP_STATE_ESTAB, CLIENT, "127.0.0.1:8124", 42);
        let other_server_ip = row(MIB_TCP_STATE_ESTAB, CLIENT, "127.0.0.2:8123", 42);
        for wrong in [other_port, other_ip, other_server_port, other_server_ip] {
            assert_eq!(found(vec![server(), wrong]), None, "{wrong:?}");
        }
    }

    /// A row in another state is no connection a client reads from: TIME_WAIT
    /// has left its process, and a closing end is going.
    #[test]
    fn a_row_in_another_state_is_no_endpoint() {
        // MIB_TCP_STATE_SYN_SENT, FIN_WAIT1, FIN_WAIT2 and TIME_WAIT.
        for state in [3, 6, 7, 11] {
            assert_eq!(
                found(vec![row(state, CLIENT, SERVER, 42)]),
                None,
                "state {state}"
            );
        }
        let time_wait = row(11, CLIENT, SERVER, 0);
        assert_eq!(found(vec![time_wait, client(42)]), Some(42));
    }

    #[test]
    fn two_established_rows_with_the_four_addresses_are_no_endpoint() {
        assert_eq!(found(vec![client(42), client(43)]), None);
        assert_eq!(found(vec![client(42), server(), client(42)]), None);
    }

    fn process(created: u64, user: &[u8]) -> Process {
        Process {
            created,
            user: user.to_vec(),
        }
    }

    #[test]
    fn a_process_of_this_user_created_before_its_endpoint_is_ours() {
        let endpoint = client(42);
        let before = process(NOON - 9 * MS, ME);
        assert_eq!(decide(&endpoint, Some(&before), ME), Peer::Ours);
        let at = process(NOON, ME);
        assert_eq!(decide(&endpoint, Some(&at), ME), Peer::Ours);
    }

    #[test]
    fn a_process_of_another_user_is_not_ours() {
        let endpoint = client(42);
        for user in [SOMEONE, SYSTEM, &[]] {
            let other = process(NOON - 9 * MS, user);
            assert_eq!(decide(&endpoint, Some(&other), ME), Peer::NotOurs);
        }
    }

    /// The endpoint's creator ended and its PID went to a newer process.
    #[test]
    fn a_process_newer_than_its_endpoint_is_not_ours() {
        let newer = process(NOON + 1, ME);
        assert_eq!(decide(&client(42), Some(&newer), ME), Peer::NotOurs);
    }

    #[test]
    fn an_unreadable_process_or_endpoint_time_is_not_ours() {
        assert_eq!(decide(&client(42), None, ME), Peer::NotOurs);
        let undated = Row {
            created: 0,
            ..client(42)
        };
        let before = process(NOON - 9 * MS, ME);
        assert_eq!(decide(&undated, Some(&before), ME), Peer::NotOurs);
    }

    /// PID 0 is the idle process, which no one can open.
    #[test]
    fn the_idle_process_cannot_be_read() {
        assert_eq!(super::process(0), None);
    }

    fn connected() -> (TcpListener, TcpStream, TcpStream, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, peer) = listener.accept().unwrap();
        (listener, client, server, peer)
    }

    #[test]
    fn this_users_own_connection_is_ours() {
        let (listener, _client, server, peer) = connected();
        let local = listener.local_addr().unwrap();
        let own = own_user().unwrap();
        assert_eq!(
            super::process(std::process::id()).map(|process| process.user),
            Some(own.clone())
        );
        assert_eq!(
            Owners::new().batch().check(&server, peer, local),
            Peer::Ours
        );
        let mut someone_else = Owners::for_user(SYSTEM.to_vec());
        assert_eq!(
            someone_else.batch().check(&server, peer, local),
            Peer::NotOurs
        );
    }

    #[test]
    fn addresses_no_connection_has_are_not_ours() {
        let (listener, _client, server, peer) = connected();
        let local = listener.local_addr().unwrap();
        let unused = SocketAddr::new(peer.ip(), peer.port().wrapping_add(1).max(1));
        let mut owners = Owners::new();
        let mut batch = owners.batch();
        assert_eq!(batch.check(&server, unused, local), Peer::NotOurs);
        assert_eq!(batch.check(&server, peer, local), Peer::Ours);
    }

    /// A client socket of the IPv6 family that reaches 127.0.0.1 through its
    /// mapped address is listed in the IPv4 table, and passes.
    #[test]
    fn a_dual_stack_client_is_ours() {
        use std::os::windows::io::FromRawSocket;
        use windows_sys::Win32::Networking::WinSock::{
            AF_INET6, INVALID_SOCKET, IPPROTO_IPV6, IPPROTO_TCP, IPV6_V6ONLY, SOCK_STREAM,
            SOCKADDR_IN6, connect, setsockopt, socket,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let local = listener.local_addr().unwrap();
        // SAFETY: socket takes no pointers; the listener started Winsock.
        let raw = unsafe { socket(i32::from(AF_INET6), SOCK_STREAM, IPPROTO_TCP) };
        assert_ne!(raw, INVALID_SOCKET);
        // SAFETY: `raw` is a socket just opened that nothing else owns.
        let _client = unsafe { TcpStream::from_raw_socket(raw as u64) };
        let off: u32 = 0;
        let mut to = SOCKADDR_IN6 {
            sin6_family: AF_INET6,
            sin6_port: local.port().to_be(),
            ..Default::default()
        };
        to.sin6_addr.u.Byte = Ipv4Addr::LOCALHOST.to_ipv6_mapped().octets();
        // SAFETY: the pointers and lengths describe `off` and `to`, which
        // outlive the calls.
        unsafe {
            let set = setsockopt(raw, IPPROTO_IPV6, IPV6_V6ONLY, (&raw const off).cast(), 4);
            assert_eq!(set, 0);
            let length = std::mem::size_of::<SOCKADDR_IN6>() as i32;
            assert_eq!(connect(raw, (&raw const to).cast(), length), 0);
        }
        let (server, peer) = listener.accept().unwrap();
        assert!(peer.is_ipv4(), "{peer}");
        assert_eq!(
            Owners::new().batch().check(&server, peer, local),
            Peer::Ours
        );
    }

    /// One copy serves every connection of a batch, and the next batch
    /// copies again.
    #[test]
    fn a_batch_copies_the_table_once() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let local = listener.local_addr().unwrap();
        let pairs: Vec<_> = (0..40)
            .map(|_| {
                let client = TcpStream::connect(local).unwrap();
                (client, listener.accept().unwrap())
            })
            .collect();
        let mut owners = Owners::new();
        let mut batch = owners.batch();
        for (_, (server, peer)) in &pairs {
            assert_eq!(batch.check(server, *peer, local), Peer::Ours);
        }
        assert_eq!(owners.copies(), 1);
        let (_, (server, peer)) = &pairs[0];
        assert_eq!(owners.batch().check(server, *peer, local), Peer::Ours);
        assert_eq!(owners.copies(), 2);
    }
}
