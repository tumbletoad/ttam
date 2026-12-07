//! Who owns the client end of a loopback connection, asked of the system
//! before the first byte of a request, since the printed link can sit in a
//! browser's command line where other users of the machine can read it. The
//! check runs on the accept thread, so it must cost little on a machine with
//! a large connection table. On Linux the kernel's socket diagnostics find
//! the socket by its addresses, where `/proc/net/tcp` walks the whole table.
//! Windows has no such lookup: its table is copied whole, once for a batch
//! of connections (`windows.rs`). macOS names only a candidate process,
//! which must prove that it holds the client's end (`macos.rs`).

#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub(crate) use windows::Owners;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Peer {
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", windows)),
        allow(dead_code, reason = "no other system names a socket's owner")
    )]
    Ours,
    NotOurs,
}

/// The owners of the connections the accept thread takes, one batch at a
/// time, each batch made after its connections were accepted.
#[cfg(not(windows))]
pub(crate) struct Owners;

#[cfg(not(windows))]
impl Owners {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) fn batch(&mut self) -> Batch {
        Batch
    }
}

/// Each connection's owner, asked on its own.
#[cfg(not(windows))]
pub(crate) struct Batch;

#[cfg(not(windows))]
impl Batch {
    /// Whether the client end of `stream`, the connection from `peer` to
    /// `local`, belongs to this user.
    pub(crate) fn check(
        &mut self,
        stream: &std::net::TcpStream,
        peer: std::net::SocketAddr,
        local: std::net::SocketAddr,
    ) -> Peer {
        #[cfg(target_os = "macos")]
        {
            macos::check(stream, peer, local)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = stream;
            check(peer, local)
        }
    }
}

/// Whether the client end of an accepted connection belongs to this user.
#[cfg(target_os = "linux")]
pub(crate) fn check(peer: std::net::SocketAddr, local: std::net::SocketAddr) -> Peer {
    // SAFETY: geteuid has no preconditions and always succeeds.
    let euid = unsafe { libc::geteuid() };
    let overflow = std::fs::read_to_string("/proc/sys/kernel/overflowuid")
        .ok()
        .and_then(|text| text.trim().parse().ok());
    ownership(diag::owner(peer, local), euid, overflow)
}

/// Other systems have no owner to ask for, so no socket is known to be ours.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn check(_peer: std::net::SocketAddr, _local: std::net::SocketAddr) -> Peer {
    Peer::NotOurs
}

/// Whether a socket owned by `uid` is this user's, who runs as `euid`. The
/// kernel gives an owner with no mapping in the asker's user namespace as the
/// overflow uid, so that uid names no one in particular and is never ours.
/// Without the kernel's overflow uid nothing is ours: any uid could be it. A
/// process that itself runs as the overflow uid fails the start check.
#[cfg(target_os = "linux")]
fn ownership(uid: Option<u32>, euid: u32, overflow: Option<u32>) -> Peer {
    if uid == Some(euid) && overflow.is_some_and(|overflow| euid != overflow) {
        Peer::Ours
    } else {
        Peer::NotOurs
    }
}

/// One `SOCK_DIAG_BY_FAMILY` lookup over `NETLINK_SOCK_DIAG`, the interface
/// `ss` uses. A request without `NLM_F_DUMP` names one socket by its four
/// addresses, and the kernel answers with that socket alone or with an error.
#[cfg(target_os = "linux")]
mod diag {
    use std::net::{IpAddr, Ipv6Addr, SocketAddr};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::atomic::{AtomicU32, Ordering};

    const SOCK_DIAG_BY_FAMILY: u16 = 20;
    const HEADER: usize = 16;
    /// `struct inet_diag_sockid`: sport, dport, src[4], dst[4], if, cookie[2].
    const SOCKID: usize = 48;
    /// `struct nlmsghdr` and `struct inet_diag_req_v2`.
    const REQUEST: usize = HEADER + 8 + SOCKID;
    /// `struct inet_diag_msg` up to its inode, past its uid.
    const REPLY: usize = HEADER + 4 + SOCKID + 20;

    /// A datagram as `recvfrom` gives it: the bytes that fit the buffer, the
    /// whole datagram's length (`MSG_TRUNC`), and the sender's address with
    /// the length the call wrote for it.
    pub(super) struct Datagram<'a> {
        pub(super) bytes: &'a [u8],
        pub(super) length: usize,
        pub(super) from: libc::sockaddr_nl,
        pub(super) from_len: libc::socklen_t,
    }

    /// The owner of the socket whose local end is `peer` and whose remote end
    /// is `local`, if the kernel has one.
    pub(super) fn owner(peer: SocketAddr, local: SocketAddr) -> Option<u32> {
        static SEQUENCE: AtomicU32 = AtomicU32::new(1);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let request = request(peer, local, sequence)?;
        // SAFETY: socket takes no pointers; a negative result is checked.
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
                libc::NETLINK_SOCK_DIAG,
            )
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: fd is a socket just opened that nothing else owns.
        let socket = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: the pointer and length describe `request`, which outlives
        // the call. With no address, the message goes to the kernel.
        let sent = unsafe {
            libc::send(
                socket.as_raw_fd(),
                request.as_ptr().cast(),
                request.len(),
                0,
            )
        };
        if usize::try_from(sent).ok() != Some(request.len()) {
            return None;
        }
        // The kernel answers a request to it before the send returns, so the
        // reply is waiting and the read never blocks the accept thread.
        let mut reply = [0u8; 8192];
        // SAFETY: an all-zero sockaddr_nl is a valid value.
        let mut from: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        let mut from_len = std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t;
        // SAFETY: the pointers and lengths describe `reply`, `from` and
        // `from_len`, which outlive the call.
        let got = unsafe {
            libc::recvfrom(
                socket.as_raw_fd(),
                reply.as_mut_ptr().cast(),
                reply.len(),
                libc::MSG_DONTWAIT | libc::MSG_TRUNC,
                (&raw mut from).cast(),
                &raw mut from_len,
            )
        };
        let length = usize::try_from(got).ok()?;
        let datagram = Datagram {
            bytes: &reply[..length.min(reply.len())],
            length,
            from,
            from_len,
        };
        parse(&datagram, sequence, peer, local)
    }

    /// The request for the socket from `peer` to `local`, which share a
    /// family once IPv4-mapped addresses are read as IPv4.
    pub(super) fn request(
        peer: SocketAddr,
        local: SocketAddr,
        sequence: u32,
    ) -> Option<[u8; REQUEST]> {
        let (peer, local) = (canonical(peer), canonical(local));
        let family = match (peer.ip(), local.ip()) {
            (IpAddr::V4(_), IpAddr::V4(_)) => libc::AF_INET,
            (IpAddr::V6(_), IpAddr::V6(_)) => libc::AF_INET6,
            _ => return None,
        };
        let mut bytes = [0; REQUEST];
        bytes[0..4].copy_from_slice(&(REQUEST as u32).to_ne_bytes());
        bytes[4..6].copy_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
        bytes[6..8].copy_from_slice(&(libc::NLM_F_REQUEST as u16).to_ne_bytes());
        bytes[8..12].copy_from_slice(&sequence.to_ne_bytes());
        bytes[HEADER] = family as u8;
        bytes[HEADER + 1] = libc::IPPROTO_TCP as u8;
        bytes[HEADER + 4..HEADER + 8].copy_from_slice(&u32::MAX.to_ne_bytes());
        let id = &mut bytes[HEADER + 8..];
        id[0..2].copy_from_slice(&peer.port().to_be_bytes());
        id[2..4].copy_from_slice(&local.port().to_be_bytes());
        id[4..20].copy_from_slice(&ip_bytes(peer.ip()));
        id[20..36].copy_from_slice(&ip_bytes(local.ip()));
        // INET_DIAG_NOCOOKIE: any socket with these addresses.
        id[40..48].fill(0xff);
        Some(bytes)
    }

    /// The owner the reply gives, if it is the kernel's whole answer to the
    /// request numbered `sequence`, it describes the socket from `peer` to
    /// `local`, and that socket still has an inode. A socket without one has
    /// left its process, as one in TIME_WAIT, and its uid is no owner. The
    /// kernel, port id 0, answers with one message that fills one datagram:
    /// anything else names no owner, an error message among it.
    pub(super) fn parse(
        datagram: &Datagram,
        sequence: u32,
        peer: SocketAddr,
        local: SocketAddr,
    ) -> Option<u32> {
        let reply = datagram.bytes;
        let word = |at: usize| Some(u32::from_ne_bytes(reply.get(at..at + 4)?.try_into().ok()?));
        let half = |at: usize| Some(u16::from_ne_bytes(reply.get(at..at + 2)?.try_into().ok()?));
        let length = usize::try_from(word(0)?).ok()?;
        let kind = half(4)?;
        let flags = half(6)?;
        let from = &datagram.from;
        let from_kernel = datagram.from_len as usize == std::mem::size_of::<libc::sockaddr_nl>()
            && i32::from(from.nl_family) == libc::AF_NETLINK
            && from.nl_pid == 0;
        let whole_kernel_message = from_kernel
            && datagram.length == reply.len()
            && length == reply.len()
            && length >= REPLY;
        if !whole_kernel_message
            || kind != SOCK_DIAG_BY_FAMILY
            || i32::from(flags) & libc::NLM_F_MULTI != 0
            || word(8)? != sequence
        {
            return None;
        }
        let msg = &reply[HEADER..];
        let id = &msg[4..4 + SOCKID];
        let address = |port: &[u8], ip: &[u8]| -> Option<SocketAddr> {
            let port = u16::from_be_bytes(port.try_into().ok()?);
            let ip = match i32::from(msg[0]) {
                libc::AF_INET => IpAddr::from(<[u8; 4]>::try_from(&ip[..4]).ok()?),
                libc::AF_INET6 => IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(ip).ok()?)),
                _ => return None,
            };
            Some(canonical(SocketAddr::new(ip, port)))
        };
        let this = address(&id[0..2], &id[4..20])? == canonical(peer)
            && address(&id[2..4], &id[20..36])? == canonical(local);
        let uid = word(HEADER + 4 + SOCKID + 12)?;
        let inode = word(HEADER + 4 + SOCKID + 16)?;
        (this && inode != 0).then_some(uid)
    }

    fn ip_bytes(ip: IpAddr) -> [u8; 16] {
        let mut bytes = [0; 16];
        match ip {
            IpAddr::V4(ip) => bytes[..4].copy_from_slice(&ip.octets()),
            IpAddr::V6(ip) => bytes = ip.octets(),
        }
        bytes
    }

    /// A client's IPv6 socket that reaches 127.0.0.1 has the address
    /// `::ffff:127.0.0.1`.
    fn canonical(addr: SocketAddr) -> SocketAddr {
        SocketAddr::new(addr.ip().to_canonical(), addr.port())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::io::{ErrorKind, Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::time::Duration;

    fn addr(text: &str) -> SocketAddr {
        text.parse().unwrap()
    }

    /// The kernel's reply about the socket from `from` to `to`, a socket of
    /// `family`: a `struct nlmsghdr`, a `struct inet_diag_msg` and an
    /// attribute.
    fn reply(family: i32, from: SocketAddr, to: SocketAddr, uid: u32, inode: u32) -> Vec<u8> {
        let ip = |addr: SocketAddr| match addr.ip() {
            std::net::IpAddr::V4(ip) if family == libc::AF_INET6 => ip.to_ipv6_mapped().octets(),
            std::net::IpAddr::V4(ip) => {
                let mut bytes = [0; 16];
                bytes[..4].copy_from_slice(&ip.octets());
                bytes
            }
            std::net::IpAddr::V6(ip) => ip.octets(),
        };
        let mut bytes = vec![0; 96];
        bytes[0..4].copy_from_slice(&96u32.to_ne_bytes());
        bytes[4..6].copy_from_slice(&20u16.to_ne_bytes());
        bytes[8..12].copy_from_slice(&SEQUENCE.to_ne_bytes());
        bytes[16] = family as u8;
        bytes[17] = 1;
        bytes[20..22].copy_from_slice(&from.port().to_be_bytes());
        bytes[22..24].copy_from_slice(&to.port().to_be_bytes());
        bytes[24..40].copy_from_slice(&ip(from));
        bytes[40..56].copy_from_slice(&ip(to));
        bytes[80..84].copy_from_slice(&uid.to_ne_bytes());
        bytes[84..88].copy_from_slice(&inode.to_ne_bytes());
        bytes[88..90].copy_from_slice(&8u16.to_ne_bytes());
        bytes[90..92].copy_from_slice(&8u16.to_ne_bytes());
        bytes
    }

    const PEER: &str = "127.0.0.1:50000";
    const LOCAL: &str = "127.0.0.1:8123";
    const SEQUENCE: u32 = 7;

    /// The owner in `bytes` received whole from the kernel, in answer to the
    /// request numbered [`SEQUENCE`].
    fn owner_in(bytes: &[u8]) -> Option<u32> {
        owner_of(&diag::Datagram {
            bytes,
            length: bytes.len(),
            from: kernel(),
            from_len: KERNEL_LEN,
        })
    }

    /// The kernel's address, port id 0.
    fn kernel() -> libc::sockaddr_nl {
        // SAFETY: an all-zero sockaddr_nl is a valid value.
        let mut from: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        from.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        from
    }

    const KERNEL_LEN: libc::socklen_t = std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t;

    fn owner_of(datagram: &diag::Datagram) -> Option<u32> {
        diag::parse(datagram, SEQUENCE, addr(PEER), addr(LOCAL))
    }

    fn whole() -> Vec<u8> {
        reply(libc::AF_INET, addr(PEER), addr(LOCAL), 1000, 4242)
    }

    #[test]
    fn the_reply_about_the_client_names_its_owner() {
        let (peer, local) = (addr(PEER), addr(LOCAL));
        assert_eq!(
            owner_in(&reply(libc::AF_INET, peer, local, 1000, 4242)),
            Some(1000)
        );
        assert_eq!(
            owner_in(&reply(libc::AF_INET6, peer, local, 1000, 4242)),
            Some(1000)
        );
    }

    /// The server's own end has the same addresses the other way round, and
    /// its owner is always this user.
    #[test]
    fn a_reply_about_another_socket_names_no_owner() {
        let (peer, local) = (addr(PEER), addr(LOCAL));
        assert_eq!(
            owner_in(&reply(libc::AF_INET, local, peer, 1000, 4242)),
            None
        );
        let other = addr("127.0.0.1:50001");
        assert_eq!(
            owner_in(&reply(libc::AF_INET, other, local, 1000, 4242)),
            None
        );
    }

    /// When no connection has the four addresses, the kernel looks for a
    /// listener on the client's address and port, and one it finds there
    /// has no remote end.
    #[test]
    fn a_reply_about_another_server_end_names_no_owner() {
        let peer = addr(PEER);
        for server in ["0.0.0.0:0", "127.0.0.1:8124", "127.0.0.2:8123"] {
            assert_eq!(
                owner_in(&reply(libc::AF_INET, peer, addr(server), 1000, 4242)),
                None,
                "server end {server}"
            );
        }
    }

    #[test]
    fn a_socket_without_an_inode_has_no_owner() {
        let (peer, local) = (addr(PEER), addr(LOCAL));
        assert_eq!(owner_in(&reply(libc::AF_INET, peer, local, 0, 0)), None);
        assert_eq!(owner_in(&reply(libc::AF_INET, peer, local, 1000, 0)), None);
    }

    /// The fixed part ends at 88 bytes, so a reply cut there still holds a
    /// uid and an inode while its header declares 96.
    #[test]
    fn a_reply_shorter_than_it_declares_names_no_owner() {
        let whole = whole();
        for cut in [0, 15, 16, 87, 88, 95] {
            assert_eq!(owner_in(&whole[..cut]), None, "{cut} of 96 bytes");
        }
    }

    #[test]
    fn a_reply_declared_shorter_than_its_datagram_names_no_owner() {
        let mut trailed = whole();
        trailed.extend_from_slice(&whole());
        assert_eq!(owner_in(&trailed), None);
        let mut declared = whole();
        declared[0..4].copy_from_slice(&92u32.to_ne_bytes());
        assert_eq!(owner_in(&declared), None);
    }

    #[test]
    fn a_reply_declared_shorter_than_the_fixed_part_names_no_owner() {
        let mut short = whole();
        short.truncate(80);
        short[0..4].copy_from_slice(&80u32.to_ne_bytes());
        assert_eq!(owner_in(&short), None);
    }

    #[test]
    fn a_reply_to_another_request_names_no_owner() {
        let whole = whole();
        let datagram = diag::Datagram {
            bytes: &whole,
            length: whole.len(),
            from: kernel(),
            from_len: KERNEL_LEN,
        };
        assert_eq!(
            diag::parse(&datagram, SEQUENCE + 1, addr(PEER), addr(LOCAL)),
            None
        );
    }

    #[test]
    fn a_reply_not_from_the_kernel_names_no_owner() {
        let whole = whole();
        let from = |from: libc::sockaddr_nl, from_len| {
            owner_of(&diag::Datagram {
                bytes: &whole,
                length: whole.len(),
                from,
                from_len,
            })
        };
        let mut process = kernel();
        process.nl_pid = 4321;
        assert_eq!(from(process, KERNEL_LEN), None, "another process");
        let mut unix = kernel();
        unix.nl_family = libc::AF_UNIX as libc::sa_family_t;
        assert_eq!(from(unix, KERNEL_LEN), None, "another family");
        assert_eq!(from(kernel(), 0), None, "no address");
        assert_eq!(from(kernel(), KERNEL_LEN - 4), None, "a short address");
        assert_eq!(from(kernel(), KERNEL_LEN), Some(1000), "the kernel");
    }

    #[test]
    fn a_truncated_datagram_names_no_owner() {
        let whole = whole();
        assert_eq!(
            owner_of(&diag::Datagram {
                bytes: &whole,
                length: whole.len() + 4,
                from: kernel(),
                from_len: KERNEL_LEN,
            }),
            None
        );
    }

    #[test]
    fn a_multipart_reply_names_no_owner() {
        let mut multi = whole();
        multi[6..8].copy_from_slice(&(libc::NLM_F_MULTI as u16).to_ne_bytes());
        assert_eq!(owner_in(&multi), None);
    }

    #[test]
    fn an_error_or_another_message_names_no_owner() {
        for kind in [libc::NLMSG_ERROR, libc::NLMSG_DONE] {
            let mut other = whole();
            other[4..6].copy_from_slice(&(kind as u16).to_ne_bytes());
            assert_eq!(owner_in(&other), None, "message type {kind}");
        }
        let mut unknown = whole();
        unknown[16] = 99;
        assert_eq!(owner_in(&unknown), None);
    }

    #[test]
    fn the_overflow_uid_is_never_ours() {
        assert_eq!(ownership(Some(1000), 1000, Some(65534)), Peer::Ours);
        assert_eq!(ownership(Some(1001), 1000, Some(65534)), Peer::NotOurs);
        assert_eq!(ownership(None, 1000, Some(65534)), Peer::NotOurs);
        assert_eq!(ownership(Some(65534), 65534, Some(65534)), Peer::NotOurs);
        assert_eq!(ownership(Some(4000), 4000, Some(4000)), Peer::NotOurs);
        assert_eq!(ownership(Some(65534), 65534, Some(4000)), Peer::Ours);
        // The setting could not be read: the uid we share may be the overflow one.
        assert_eq!(ownership(Some(1000), 1000, None), Peer::NotOurs);
    }

    #[test]
    fn this_users_own_connections_pass_the_kernel_check() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let local = listener.local_addr().unwrap();
        let _client = TcpStream::connect(local).unwrap();
        let (_server, peer) = listener.accept().unwrap();
        assert_eq!(check(peer, local), Peer::Ours);

        let mapped = SocketAddr::new("::ffff:127.0.0.1".parse().unwrap(), local.port());
        match TcpStream::connect(mapped) {
            Ok(_client6) => {
                let (_server, peer) = listener.accept().unwrap();
                assert_eq!(check(peer, local), Peer::Ours);
            }
            Err(error) => eprintln!("no IPv6 socket to 127.0.0.1 here: {error}"),
        }
    }

    #[test]
    fn addresses_no_socket_has_are_not_ours() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let local = listener.local_addr().unwrap();
        let _client = TcpStream::connect(local).unwrap();
        let (_server, peer) = listener.accept().unwrap();
        let unused = SocketAddr::new(peer.ip(), peer.port().wrapping_add(1).max(1));
        assert_eq!(check(unused, local), Peer::NotOurs);
    }

    /// End `stream` with a reset, which frees its addresses at once.
    fn reset(stream: TcpStream) {
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: the pointer and length describe `linger`, which outlives
        // the call, and the descriptor is the open stream's.
        let set = unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&raw const linger).cast(),
                std::mem::size_of::<libc::linger>() as libc::socklen_t,
            )
        };
        assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
    }

    /// A connection from the IPv4 address `from` to `to`.
    fn connect_from(from: SocketAddr, to: SocketAddr) -> TcpStream {
        let sockaddr = |addr: SocketAddr| {
            let SocketAddr::V4(addr) = addr else {
                panic!("{addr} is not IPv4");
            };
            libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: addr.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from(*addr.ip()).to_be(),
                },
                sin_zero: [0; 8],
            }
        };
        let len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
        let (from, to) = (sockaddr(from), sockaddr(to));
        // SAFETY: socket takes no pointers; a negative result is checked.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        // SAFETY: fd is a socket just opened that nothing else owns.
        let stream = unsafe { TcpStream::from_raw_fd(fd) };
        // SAFETY: the pointers and lengths describe `from` and `to`, which
        // outlive the calls.
        unsafe {
            let bound = libc::bind(fd, (&raw const from).cast(), len);
            assert_eq!(bound, 0, "{}", std::io::Error::last_os_error());
            let connected = libc::connect(fd, (&raw const to).cast(), len);
            assert_eq!(connected, 0, "{}", std::io::Error::last_os_error());
        }
        stream
    }

    /// A client that resets its accepted connection and connects again from
    /// the same address makes the lookup for the first stream find the new
    /// socket, which is this user's. Nothing crosses between the two: the
    /// reset stream reads none of the new client's bytes and takes no
    /// answer, and the new connection is a stream of its own.
    #[test]
    fn a_reset_stream_reaches_no_connection_that_reuses_its_addresses() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let local = listener.local_addr().unwrap();
        let mut first = TcpStream::connect(local).unwrap();
        let (mut accepted, peer) = listener.accept().unwrap();
        first.write_all(b"first").unwrap();
        reset(first);
        let mut second = connect_from(peer, local);
        assert_eq!(check(peer, local), Peer::Ours);
        second.write_all(b"second").unwrap();

        let wait = Some(Duration::from_millis(300));
        accepted.set_read_timeout(wait).unwrap();
        let mut read = Vec::new();
        let mut chunk = [0; 64];
        let end = loop {
            match accepted.read(&mut chunk) {
                Ok(0) => break None,
                Ok(n) => read.extend_from_slice(&chunk[..n]),
                Err(error) => break Some(error.kind()),
            }
        };
        assert_ne!(end, Some(ErrorKind::WouldBlock), "the stream is still open");
        assert!(!read.windows(6).any(|bytes| bytes == b"second"), "{read:?}");
        assert!(accepted.write_all(b"answer").is_err());

        second.set_read_timeout(wait).unwrap();
        let got = second.read(&mut chunk);
        assert!(
            got.as_ref()
                .is_err_and(|error| error.kind() == ErrorKind::WouldBlock),
            "{got:?}"
        );
        let (mut replacement, again) = listener.accept().unwrap();
        assert_eq!(again, peer);
        let mut head = [0; 6];
        replacement.read_exact(&mut head).unwrap();
        assert_eq!(&head, b"second");
    }
}
