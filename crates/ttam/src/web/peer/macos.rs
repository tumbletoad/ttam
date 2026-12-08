//! macOS names no socket's owner to a program without Apple's private
//! entitlements (docs/design.md, "The owner check on macOS"). The kernel
//! names the process that last used the client's socket, which is only a
//! candidate: the connection is this user's when that process runs as this
//! user and holds the client end of this exact connection, established. A
//! stranger's connection costs one refused read.

use super::Peer;
use std::net::{SocketAddr, TcpStream};
use std::os::fd::AsRawFd;

/// `TCP_PEER_PID` of xnu's private `<netinet/tcp_private.h>`: on a loopback
/// connection, the process that last used the socket at the other end.
const TCP_PEER_PID: libc::c_int = 0x204;
/// `TCPS_ESTABLISHED` of `<netinet/tcp_fsm.h>`.
const TCPS_ESTABLISHED: u8 = 4;

/// Whether the client end of `stream`, the connection from `peer` to
/// `local`, belongs to this user.
pub(super) fn check(stream: &TcpStream, peer: SocketAddr, local: SocketAddr) -> Peer {
    let (SocketAddr::V4(peer), SocketAddr::V4(local)) = (peer, local) else {
        return Peer::NotOurs;
    };
    let held = candidate(stream)
        .is_some_and(|pid| ttam_core::platform::holds_client_end(pid, peer, local));
    // The client's end was read established; the server's end must still
    // be, or the stream goes nowhere the client reads.
    if held && established(stream) {
        Peer::Ours
    } else {
        Peer::NotOurs
    }
}

/// The process the kernel names for the client's socket.
fn candidate(stream: &TcpStream) -> Option<u32> {
    let mut pid: libc::pid_t = 0;
    let mut length = size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: the pointers and length describe `pid` and `length`, which
    // outlive the call, and the descriptor is the open stream's.
    let got = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::IPPROTO_TCP,
            TCP_PEER_PID,
            (&raw mut pid).cast(),
            &raw mut length,
        )
    };
    if got != 0 || length as usize != size_of::<libc::pid_t>() {
        return None;
    }
    u32::try_from(pid).ok().filter(|pid| *pid != 0)
}

/// Whether the server's end is an established connection. The kernel's
/// `struct tcp_connection_info` differs in length between versions (112
/// bytes on macOS 27, 176 in `libc`); its first byte is the state.
fn established(stream: &TcpStream) -> bool {
    let mut info = [0u8; 512];
    let mut length = info.len() as libc::socklen_t;
    // SAFETY: the pointers and length describe `info` and `length`, which
    // outlive the call, and the descriptor is the open stream's.
    let got = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_CONNECTION_INFO,
            info.as_mut_ptr().cast(),
            &raw mut length,
        )
    };
    got == 0 && length > 0 && info[0] == TCPS_ESTABLISHED
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    /// A client in a child process: `nc`, connected and silent until its
    /// input closes.
    fn child_client(local: SocketAddr) -> std::process::Child {
        Command::new("/usr/bin/nc")
            .args(["127.0.0.1", &local.port().to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("nc")
    }

    #[test]
    fn a_client_in_a_child_process_of_this_user_is_ours_while_it_holds_its_end() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let local = listener.local_addr().unwrap();
        let mut child = child_client(local);
        let (mut stream, peer) = listener.accept().unwrap();
        assert_eq!(candidate(&stream), Some(child.id()));
        assert_eq!(check(&stream, peer, local), Peer::Ours);
        let unused = SocketAddr::new(peer.ip(), peer.port().wrapping_add(1).max(1));
        assert_eq!(check(&stream, unused, local), Peer::NotOurs);

        child.kill().unwrap();
        child.wait().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(
            stream.read(&mut [0; 1]).unwrap(),
            0,
            "the client's end closed"
        );
        assert_eq!(check(&stream, peer, local), Peer::NotOurs);
    }

    #[test]
    fn this_processs_own_client_is_ours() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let local = listener.local_addr().unwrap();
        let _client = TcpStream::connect(local).unwrap();
        let (stream, peer) = listener.accept().unwrap();
        assert_eq!(candidate(&stream), Some(std::process::id()));
        assert_eq!(check(&stream, peer, local), Peer::Ours);
    }
}
