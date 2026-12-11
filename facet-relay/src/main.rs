/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! facet-relay: runs near the users (or where their route to the server is
//! good) and forwards Facet's TCP connections and UDP datagrams to
//! facet-server. Clients use the relay's address in the link; TLS stays end
//! to end (the link pins the server's certificate), the relay sees only
//! encrypted bytes.
//!
//! It holds no more than it must: towards a client it writes only when
//! little is unsent (`TCP_NOTSENT_LOWAT`), and it reads from the server
//! only as fast as it writes, so the server still sees how fast each client
//! takes its pictures (and sends the newest instead of every one).
//!
//!   facet-relay --listen 0.0.0.0:7878 --to SERVER:7878

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Unsent bytes towards a client before the relay stops reading.
const LOWAT: i32 = 128 << 10;
/// Receive buffer towards the server (what the relay may hold from it).
const UPSTREAM_RCVBUF: i32 = 256 << 10;
/// Kernel UDP socket buffer (4 MiB) so QUIC bursts + XOR FEC fragments never
/// drop in the relay's socket queue.
const UDP_BUF: i32 = 4 << 20;
/// A UDP mapping without traffic for this long goes away.
const UDP_IDLE: Duration = Duration::from_secs(60);
/// Upstream DNS cache TTL so new TCP/UDP mappings don't stall on resolution.
const DNS_TTL: Duration = Duration::from_secs(60);

fn usage() -> ! {
    eprintln!("usage: facet-relay --listen ADDR:PORT --to SERVER:PORT");
    std::process::exit(2);
}

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut listen, mut to) = (None, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--listen" => listen = args.next(),
            "--to" => to = args.next(),
            _ => usage(),
        }
    }
    let (Some(listen), Some(to)) = (listen, to) else { usage() };
    let tcp = TcpListener::bind(&listen).unwrap_or_else(|e| {
        eprintln!("facet-relay: listen on {listen} (TCP): {e}");
        std::process::exit(1)
    });
    let udp = UdpSocket::bind(&listen).unwrap_or_else(|e| {
        eprintln!("facet-relay: listen on {listen} (UDP): {e}");
        std::process::exit(1)
    });
    sock::set_int(&udp, libc::SOL_SOCKET, libc::SO_RCVBUF, UDP_BUF);
    sock::set_int(&udp, libc::SOL_SOCKET, libc::SO_SNDBUF, UDP_BUF);
    eprintln!("facet-relay: {listen} (TCP and UDP) -> {to}");
    let to2 = to.clone();
    thread::spawn(move || udp_relay(udp, &to2));
    for c in tcp.incoming() {
        let Ok(client) = c else { continue };
        let to = to.clone();
        thread::spawn(move || {
            if let Err(e) = tcp_relay(client, &to) {
                eprintln!("facet-relay: {e}");
            }
        });
    }
}

fn resolve(to: &str) -> std::io::Result<SocketAddr> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<String, (SocketAddr, Instant)>>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(&(addr, at)) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(to) {
        if at.elapsed() < DNS_TTL {
            return Ok(addr);
        }
    }
    let addr = to.to_socket_addrs()?.next().ok_or_else(|| std::io::Error::other(format!("{to} has no address")))?;
    cache.lock().unwrap_or_else(|e| e.into_inner()).insert(to.to_owned(), (addr, Instant::now()));
    Ok(addr)
}

fn tcp_relay(client: TcpStream, to: &str) -> std::io::Result<()> {
    let peer = client.peer_addr()?;
    let addr = resolve(to)?;
    let server = connect_small(addr)?;
    client.set_nodelay(true)?;
    server.set_nodelay(true)?;
    sock::enable_bbr(&client);
    sock::enable_bbr(&server);
    sock::set_int(&client, libc::IPPROTO_TCP, sock::NOTSENT_LOWAT, LOWAT);
    let (c2, s2) = (client.try_clone()?, server.try_clone()?);
    let up = thread::spawn(move || pipe(c2, s2));
    pipe(server, client);
    let _ = up.join();
    eprintln!("facet-relay: {peer}: closed");
    Ok(())
}

/// A connection to `addr` with a small receive buffer.
fn connect_small(addr: SocketAddr) -> std::io::Result<TcpStream> {
    sock::connect_with_rcvbuf(addr, UPSTREAM_RCVBUF)
}

/// Copies until `from` ends; writes only when `to` has room.
fn pipe(mut from: TcpStream, mut to: TcpStream) {
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        sock::wait_writable(&to);
        if to.write_all(&buf[..n]).is_err() {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Write);
    let _ = from.shutdown(Shutdown::Read);
}

/// Each client address gets its own socket towards the server (like NAT),
/// whose answers go back to that address.
fn udp_relay(udp: UdpSocket, to: &str) {
    let udp = Arc::new(udp);
    let map: Arc<Mutex<HashMap<SocketAddr, (Arc<UdpSocket>, Instant)>>> = Arc::default();
    let mut buf = vec![0u8; 65536];
    loop {
        let Ok((n, from)) = udp.recv_from(&mut buf) else { continue };
        let up = {
            let mut m = map.lock().unwrap();
            if let Some(e) = m.get_mut(&from) {
                e.1 = Instant::now();
                Some(e.0.clone())
            } else {
                match new_mapping(to) {
                    Ok(s) => {
                        let s = Arc::new(s);
                        m.insert(from, (s.clone(), Instant::now()));
                        let (udp, map, s2) = (udp.clone(), map.clone(), s.clone());
                        thread::spawn(move || udp_back(s2, udp, from, map));
                        Some(s)
                    }
                    Err(e) => {
                        eprintln!("facet-relay: UDP to {to}: {e}");
                        None
                    }
                }
            }
        };
        if let Some(up) = up {
            let _ = up.send(&buf[..n]);
        }
    }
}

fn new_mapping(to: &str) -> std::io::Result<UdpSocket> {
    let addr = resolve(to)?;
    let s = UdpSocket::bind(if addr.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" })?;
    sock::set_int(&s, libc::SOL_SOCKET, libc::SO_RCVBUF, UDP_BUF);
    sock::set_int(&s, libc::SOL_SOCKET, libc::SO_SNDBUF, UDP_BUF);
    s.connect(addr)?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    Ok(s)
}

fn udp_back(up: Arc<UdpSocket>, udp: Arc<UdpSocket>, client: SocketAddr, map: Arc<Mutex<HashMap<SocketAddr, (Arc<UdpSocket>, Instant)>>>) {
    let mut buf = vec![0u8; 65536];
    loop {
        match up.recv(&mut buf) {
            Ok(n) => {
                if let Some(e) = map.lock().unwrap().get_mut(&client) {
                    e.1 = Instant::now();
                }
                let _ = udp.send_to(&buf[..n], client);
            }
            Err(_) => {
                let mut m = map.lock().unwrap();
                if m.get(&client).is_some_and(|e| e.1.elapsed() > UDP_IDLE) {
                    m.remove(&client);
                    return;
                }
            }
        }
    }
}

#[cfg(unix)]
mod sock {
    use std::net::{SocketAddr, TcpStream};
    use std::os::fd::{AsRawFd, FromRawFd};

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub const NOTSENT_LOWAT: libc::c_int = libc::TCP_NOTSENT_LOWAT;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    pub const NOTSENT_LOWAT: libc::c_int = 0x201; // macOS: TCP_NOTSENT_LOWAT

    pub fn set_int(s: &impl AsRawFd, level: libc::c_int, opt: libc::c_int, v: libc::c_int) -> bool {
        // SAFETY: a c_int by pointer with its size.
        unsafe { libc::setsockopt(s.as_raw_fd(), level, opt, &v as *const _ as *const libc::c_void, 4) == 0 }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn enable_bbr(s: &impl AsRawFd) {
        let name = b"bbr";
        unsafe {
            let _ = libc::setsockopt(
                s.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_CONGESTION,
                name.as_ptr() as *const libc::c_void,
                name.len() as libc::socklen_t,
            );
        }
        set_int(s, libc::IPPROTO_TCP, libc::TCP_QUICKACK, 1);
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    pub fn enable_bbr(_s: &impl AsRawFd) {}

    /// Waits until the socket takes more (with NOTSENT_LOWAT: little unsent).
    pub fn wait_writable(s: &TcpStream) {
        let mut p = libc::pollfd { fd: s.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
        // SAFETY: one valid pollfd.
        unsafe {
            libc::poll(&mut p, 1, -1);
        }
    }

    pub fn connect_with_rcvbuf(addr: SocketAddr, rcvbuf: libc::c_int) -> std::io::Result<TcpStream> {
        let family = if addr.is_ipv6() { libc::AF_INET6 } else { libc::AF_INET };
        // SAFETY: a new socket, owned by the TcpStream below.
        let fd = unsafe { libc::socket(family, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let s = unsafe { TcpStream::from_raw_fd(fd) };
        // Before connecting, so the window the server is offered stays small.
        set_int(&s, libc::SOL_SOCKET, libc::SO_RCVBUF, rcvbuf);
        let std_addr = socket2_addr(addr);
        // SAFETY: a sockaddr of the right size for its family.
        let r = unsafe { libc::connect(fd, std_addr.0.as_ptr() as *const libc::sockaddr, std_addr.1) };
        if r != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(s)
    }

    fn socket2_addr(addr: SocketAddr) -> (Vec<u8>, libc::socklen_t) {
        match addr {
            SocketAddr::V4(a) => {
                let sin = libc::sockaddr_in {
                    sin_family: libc::AF_INET as libc::sa_family_t,
                    sin_port: a.port().to_be(),
                    sin_addr: libc::in_addr { s_addr: u32::from_ne_bytes(a.ip().octets()) },
                    sin_zero: [0; 8],
                    #[cfg(target_os = "macos")]
                    sin_len: std::mem::size_of::<libc::sockaddr_in>() as u8,
                };
                let b = unsafe { std::slice::from_raw_parts(&sin as *const _ as *const u8, std::mem::size_of_val(&sin)) }.to_vec();
                (b, std::mem::size_of_val(&sin) as libc::socklen_t)
            }
            SocketAddr::V6(a) => {
                let sin6 = libc::sockaddr_in6 {
                    sin6_family: libc::AF_INET6 as libc::sa_family_t,
                    sin6_port: a.port().to_be(),
                    sin6_flowinfo: a.flowinfo(),
                    sin6_addr: libc::in6_addr { s6_addr: a.ip().octets() },
                    sin6_scope_id: a.scope_id(),
                    #[cfg(target_os = "macos")]
                    sin6_len: std::mem::size_of::<libc::sockaddr_in6>() as u8,
                };
                let b = unsafe { std::slice::from_raw_parts(&sin6 as *const _ as *const u8, std::mem::size_of_val(&sin6)) }.to_vec();
                (b, std::mem::size_of_val(&sin6) as libc::socklen_t)
            }
        }
    }
}

#[cfg(not(unix))]
compile_error!("facet-relay runs on Linux or macOS servers");
