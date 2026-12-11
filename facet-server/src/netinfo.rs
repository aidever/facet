/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! What the kernel knows about a viewer's connection (`TCP_INFO`), and how
//! much unsent data it may hold (`TCP_NOTSENT_LOWAT`).
//!
//! Data the kernel holds can no longer be replaced by a newer picture, so
//! it is kept to ~10 ms of the measured rate: the backlog stays in the log,
//! where `serve_view` can merge it (see `compact::Compactor::delta`).

use std::os::fd::RawFd;
use std::time::Duration;

/// Unsent bytes the kernel may hold before the measured rate is known.
pub const LOWAT_START: u32 = 64 << 10;
const LOWAT_MIN: u32 = 32 << 10;
const LOWAT_MAX: u32 = 192 << 10;
/// Time's worth of data the kernel may hold.
const LOWAT_TIME: f64 = 0.010;

/// The start of Linux's `struct tcp_info` (include/uapi/linux/tcp.h), up to
/// `tcpi_delivery_rate` (kernel 4.9+); older kernels fill in less.
#[repr(C)]
#[derive(Default)]
struct RawTcpInfo {
    u8s: [u8; 8],
    /// rto .. total_retrans
    u32s: [u32; 24],
    pacing_rate: u64,
    max_pacing_rate: u64,
    bytes_acked: u64,
    bytes_received: u64,
    segs_out: u32,
    segs_in: u32,
    notsent_bytes: u32,
    min_rtt: u32,
    data_segs_in: u32,
    data_segs_out: u32,
    delivery_rate: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TcpStats {
    /// Bytes per second over the last round trips; 0 if unknown.
    pub delivery_rate: u64,
    /// The rate was measured while the sender had too little to send, so it
    /// is a lower bound only.
    pub app_limited: bool,
    pub min_rtt: Duration,
    /// Written by the server, not yet sent by the kernel.
    pub notsent: u32,
    /// Smoothed round trip time.
    pub rtt: Duration,
}

pub fn tcp_info(fd: RawFd) -> Option<TcpStats> {
    let mut raw = RawTcpInfo::default();
    let mut len = std::mem::size_of::<RawTcpInfo>() as libc::socklen_t;
    // SAFETY: `raw` is a plain struct of `len` bytes; the kernel writes at most `len`.
    let r = unsafe { libc::getsockopt(fd, libc::IPPROTO_TCP, libc::TCP_INFO, &mut raw as *mut _ as *mut libc::c_void, &mut len) };
    if r != 0 || (len as usize) < std::mem::size_of::<RawTcpInfo>() {
        return None;
    }
    Some(TcpStats {
        delivery_rate: raw.delivery_rate,
        app_limited: raw.u8s[7] & 1 != 0,
        min_rtt: Duration::from_micros(raw.min_rtt as u64),
        notsent: raw.notsent_bytes,
        // u32s: rto, ato, snd_mss, rcv_mss, unacked, sacked, lost, retrans,
        // fackets, last_data_sent, last_ack_sent, last_data_recv,
        // last_ack_recv, pmtu, rcv_ssthresh, rtt, ...
        rtt: Duration::from_micros(raw.u32s[15] as u64),
    })
}

pub fn set_notsent_lowat(fd: RawFd, bytes: u32) -> bool {
    let v = bytes as libc::c_int;
    // SAFETY: passes a c_int by pointer with its size.
    unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_NOTSENT_LOWAT,
            &v as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        ) == 0
    }
}

/// Switches a TCP socket to BBR congestion control when the kernel supports it.
/// Safe no-op if `tcp_bbr` is unavailable.
pub fn enable_bbr(fd: RawFd) -> bool {
    let name = b"bbr";
    // SAFETY: passes a valid byte slice and its length to TCP_CONGESTION.
    unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_CONGESTION,
            name.as_ptr() as *const libc::c_void,
            name.len() as libc::socklen_t,
        ) == 0
    }
}

/// Disables delayed ACK on interactive TCP sockets so small input/control
/// packets are acknowledged immediately rather than waiting 40 ms.
pub fn set_quickack(fd: RawFd) -> bool {
    let v: libc::c_int = 1;
    // SAFETY: passes a c_int by pointer with its size.
    unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_QUICKACK,
            &v as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        ) == 0
    }
}

/// The unsent-data limit for a connection measured at `s`, if the
/// measurement is good enough to go by.
pub fn lowat_for(s: &TcpStats) -> Option<u32> {
    if s.delivery_rate == 0 || s.app_limited {
        return None;
    }
    Some(((s.delivery_rate as f64 * LOWAT_TIME) as u32).clamp(LOWAT_MIN, LOWAT_MAX))
}

/// How long sending `bytes` more takes at the measured rate, counting what
/// the kernel still holds; `None` without a usable measurement.
pub fn send_time(s: &TcpStats, bytes: usize) -> Option<Duration> {
    if s.delivery_rate == 0 || s.app_limited {
        return None;
    }
    Some(Duration::from_secs_f64((bytes as f64 + s.notsent as f64) / s.delivery_rate as f64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_matches_the_kernel() {
        assert_eq!(std::mem::size_of::<RawTcpInfo>(), 168);
        assert_eq!(std::mem::offset_of!(RawTcpInfo, notsent_bytes), 144);
        assert_eq!(std::mem::offset_of!(RawTcpInfo, delivery_rate), 160);
    }

    #[test]
    fn reads_a_live_connection() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (mut s, _) = l.accept().unwrap();
        use std::io::Write;
        use std::os::fd::AsRawFd;
        s.write_all(&[0u8; 100_000]).unwrap();
        assert!(set_notsent_lowat(s.as_raw_fd(), LOWAT_START));
        let info = tcp_info(s.as_raw_fd()).expect("TCP_INFO");
        assert!(info.rtt < Duration::from_secs(1), "{info:?}");
        drop(c);
    }

    #[test]
    fn lowat_follows_the_rate() {
        let s = TcpStats { delivery_rate: 10 << 20, ..Default::default() };
        assert_eq!(lowat_for(&s), Some(((10 << 20) as f64 * 0.010) as u32));
        assert_eq!(lowat_for(&TcpStats { delivery_rate: 1000, ..Default::default() }), Some(LOWAT_MIN));
        assert_eq!(lowat_for(&TcpStats { delivery_rate: 1 << 30, ..Default::default() }), Some(LOWAT_MAX));
        assert_eq!(lowat_for(&TcpStats { delivery_rate: 1 << 20, app_limited: true, ..Default::default() }), None);
    }
}
