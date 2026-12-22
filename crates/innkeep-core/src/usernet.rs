// SPDX-License-Identifier: GPL-2.0-or-later
//! User-mode networking: the guest gets a private network with a NAT
//! gateway inside Innkeep, so it reaches the host's network with no root,
//! TAP device or bridge (like QEMU's `-netdev user`).
//!
//! - 10.0.2.0/24; the guest gets 10.0.2.15 by DHCP;
//! - 10.0.2.2 is the gateway, and also the host itself (its 127.0.0.1);
//! - 10.0.2.3 answers DNS, relaying to the host's resolver;
//! - TCP connections are ended in a userspace TCP/IP stack (smoltcp) and
//!   relayed through ordinary host sockets; UDP is relayed per flow;
//! - port forwards (`hostfwd`) accept on the host and connect to the guest.
//!
//! Ping beyond the gateway isn't supported (it needs raw sockets).

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{
    Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream, ToSocketAddrs, UdpSocket,
};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant as StdInstant};

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{
    DhcpMessageType, DhcpPacket, DhcpRepr, EthernetAddress, EthernetFrame, EthernetProtocol,
    EthernetRepr, HardwareAddress, IpAddress, IpCidr, IpListenEndpoint, IpProtocol, Ipv4Address,
    Ipv4Packet, Ipv4Repr, TcpPacket, UdpPacket, UdpRepr,
};

use crate::virtio::NetBackend;

pub const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
pub const DNS: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);
pub const GUEST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const NETMASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);
const GATEWAY_MAC: [u8; 6] = [0x52, 0x55, 0x0A, 0x00, 0x02, 0x02];
const MTU: usize = 1500;
const TCP_BUFFER: usize = 256 * 1024;
/// UDP flows with no traffic for this long are forgotten.
const UDP_IDLE: Duration = Duration::from_secs(120);
const DHCP_LEASE: u32 = 86400;

// smoltcp's IPv4 address type is the standard one.
fn v4(a: Ipv4Addr) -> Ipv4Address {
    a
}

fn std4(a: Ipv4Address) -> Ipv4Addr {
    a
}

/// A port forward: connections to `host` are passed to the guest's
/// `guest_port`.
#[derive(Debug, Clone)]
pub struct HostForward {
    pub host: SocketAddr,
    pub guest_port: u16,
}

#[derive(Debug, Clone, Default)]
pub struct UserNetConfig {
    pub forwards: Vec<HostForward>,
}

impl UserNetConfig {
    /// Parses `user` options: `hostfwd=tcp:[ADDR:]PORT-:GUESTPORT`, comma
    /// separated (repeatable).
    pub fn parse(opts: &str) -> Result<Self, String> {
        let mut cfg = Self::default();
        for opt in opts.split(',').filter(|o| !o.is_empty()) {
            let fwd = opt
                .strip_prefix("hostfwd=tcp:")
                .ok_or_else(|| format!("unknown user network option `{opt}`"))?;
            let (host, guest) = fwd.split_once("-:").ok_or_else(|| {
                format!("hostfwd should be tcp:[ADDR:]PORT-:GUESTPORT, not `{fwd}`")
            })?;
            let host = if host.contains(':') {
                host.to_string()
            } else {
                format!("127.0.0.1:{host}")
            };
            let host: SocketAddr = host
                .parse()
                .map_err(|_| format!("bad host address in hostfwd `{fwd}`"))?;
            let guest_port = guest
                .parse()
                .map_err(|_| format!("bad guest port in hostfwd `{fwd}`"))?;
            cfg.forwards.push(HostForward { host, guest_port });
        }
        Ok(cfg)
    }
}

/// The guest side of the network: frames the guest sends go here.
pub struct UserNetSender(Sender<Vec<u8>>);

impl NetBackend for UserNetSender {
    fn send(&mut self, frame: &[u8]) -> io::Result<()> {
        self.0
            .send(frame.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "network stopped"))
    }
}

/// Frames for the guest.
pub struct UserNetReceiver(Receiver<Vec<u8>>);

impl UserNetReceiver {
    /// Waits for the next frame for the guest; returns its length.
    pub fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let frame = self
            .0
            .recv()
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "network stopped"))?;
        let n = frame.len().min(buf.len());
        buf[..n].copy_from_slice(&frame[..n]);
        Ok(n)
    }
}

/// Starts the network's thread.
pub fn start(cfg: UserNetConfig) -> io::Result<(UserNetSender, UserNetReceiver)> {
    let (to_net, from_guest) = mpsc::channel();
    let (to_guest, for_guest) = mpsc::channel();
    let mut listeners = Vec::new();
    for f in &cfg.forwards {
        let l = TcpListener::bind(f.host)
            .map_err(|e| io::Error::new(e.kind(), format!("hostfwd {}: {e}", f.host)))?;
        l.set_nonblocking(true)?;
        listeners.push((l, f.guest_port));
    }
    let resolver = host_resolver();
    std::thread::Builder::new()
        .name("user-net".into())
        .spawn(move || Nat::new(from_guest, to_guest, listeners, resolver).run())?;
    Ok((UserNetSender(to_net), UserNetReceiver(for_guest)))
}

/// The first nameserver in /etc/resolv.conf, else a public resolver.
fn host_resolver() -> SocketAddr {
    std::fs::read_to_string("/etc/resolv.conf")
        .ok()
        .and_then(|t| {
            t.lines().find_map(|l| {
                let mut w = l.split_whitespace();
                (w.next() == Some("nameserver"))
                    .then(|| w.next())
                    .flatten()
                    .and_then(|a| a.parse::<std::net::IpAddr>().ok())
            })
        })
        .map(|ip| SocketAddr::new(ip, 53))
        .unwrap_or_else(|| "1.1.1.1:53".parse().expect("valid address"))
}

/// The smoltcp device: frames from the guest in, frames for the guest out.
#[derive(Default)]
struct Wire {
    rx: VecDeque<Vec<u8>>,
    tx: Vec<Vec<u8>>,
}

struct RxToken(Vec<u8>);
struct TxToken<'a>(&'a mut Vec<Vec<u8>>);

impl phy::RxToken for RxToken {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl phy::TxToken for TxToken<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut buf = vec![0u8; len];
        let r = f(&mut buf);
        self.0.push(buf);
        r
    }
}

impl Device for Wire {
    type RxToken<'a> = RxToken;
    type TxToken<'a> = TxToken<'a>;

    fn receive(&mut self, _t: Instant) -> Option<(RxToken, TxToken<'_>)> {
        let frame = self.rx.pop_front()?;
        Some((RxToken(frame), TxToken(&mut self.tx)))
    }

    fn transmit(&mut self, _t: Instant) -> Option<TxToken<'_>> {
        Some(TxToken(&mut self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = MTU + 14;
        caps
    }
}

/// One relayed TCP connection.
struct Conn {
    socket: SocketHandle,
    /// None while the host connection is being made.
    host: Option<TcpStream>,
    connecting: Option<Receiver<io::Result<TcpStream>>>,
    /// Guest data waiting for the host to take it.
    to_host: Vec<u8>,
    host_eof: bool,
    guest_eof_sent: bool,
}

struct UdpFlow {
    socket: UdpSocket,
    /// The address the guest sent to (replies come from it).
    guest_dst: SocketAddrV4,
    last_used: StdInstant,
}

struct Nat {
    from_guest: Receiver<Vec<u8>>,
    to_guest: Sender<Vec<u8>>,
    wire: Wire,
    iface: Interface,
    sockets: SocketSet<'static>,
    conns: Vec<Conn>,
    udp: HashMap<(u16, SocketAddrV4), UdpFlow>,
    listeners: Vec<(TcpListener, u16)>,
    resolver: SocketAddr,
    guest_mac: Option<EthernetAddress>,
    next_port: u16,
    start: StdInstant,
}

impl Nat {
    fn new(
        from_guest: Receiver<Vec<u8>>,
        to_guest: Sender<Vec<u8>>,
        listeners: Vec<(TcpListener, u16)>,
        resolver: SocketAddr,
    ) -> Self {
        let mut wire = Wire::default();
        let config = Config::new(HardwareAddress::Ethernet(EthernetAddress(GATEWAY_MAC)));
        let mut iface = Interface::new(config, &mut wire, Instant::from_millis(0));
        iface.update_ip_addrs(|a| {
            let _ = a.push(IpCidr::new(IpAddress::Ipv4(v4(GATEWAY)), 24));
            let _ = a.push(IpCidr::new(IpAddress::Ipv4(v4(DNS)), 24));
        });
        // Accept connections to any address: they're relayed to the host.
        iface
            .routes_mut()
            .add_default_ipv4_route(v4(GATEWAY))
            .expect("route table has room");
        iface.set_any_ip(true);
        Self {
            from_guest,
            to_guest,
            wire,
            iface,
            sockets: SocketSet::new(Vec::new()),
            conns: Vec::new(),
            udp: HashMap::new(),
            listeners,
            resolver,
            guest_mac: None,
            next_port: 49152,
            start: StdInstant::now(),
        }
    }

    fn now(&self) -> Instant {
        Instant::from_millis(self.start.elapsed().as_millis() as i64)
    }

    fn run(mut self) {
        loop {
            // Wait briefly for guest traffic; host sockets are polled too.
            let wait = if self.conns.is_empty() && self.udp.is_empty() {
                Duration::from_millis(50)
            } else {
                Duration::from_millis(2)
            };
            match self.from_guest.recv_timeout(wait) {
                Ok(frame) => self.guest_frame(frame),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            while let Ok(frame) = self.from_guest.try_recv() {
                self.guest_frame(frame);
            }
            self.accept_forwards();
            self.poll_udp();
            self.poll_stack();
            self.relay_tcp();
            self.poll_stack();
        }
    }

    fn poll_stack(&mut self) {
        let now = self.now();
        self.iface.poll(now, &mut self.wire, &mut self.sockets);
        for frame in self.wire.tx.drain(..) {
            let _ = self.to_guest.send(frame);
        }
    }

    /// Sorts a guest frame: UDP is handled here (DHCP, DNS, relaying);
    /// everything else goes to the TCP/IP stack.
    fn guest_frame(&mut self, frame: Vec<u8>) {
        let Ok(eth) = EthernetFrame::new_checked(&frame[..]) else {
            return;
        };
        if !eth.src_addr().is_broadcast() {
            self.guest_mac = Some(eth.src_addr());
        }
        if eth.ethertype() == EthernetProtocol::Ipv4 {
            if let Ok(ip) = Ipv4Packet::new_checked(eth.payload()) {
                match ip.next_header() {
                    IpProtocol::Udp => {
                        if let Ok(udp) = UdpPacket::new_checked(ip.payload()) {
                            let (src, dst) = (std4(ip.src_addr()), std4(ip.dst_addr()));
                            self.guest_udp(src, dst, udp.src_port(), udp.dst_port(), udp.payload());
                        }
                        return;
                    }
                    IpProtocol::Tcp => {
                        if let Ok(tcp) = TcpPacket::new_checked(ip.payload()) {
                            if tcp.syn() && !tcp.ack() {
                                self.guest_connect(
                                    SocketAddrV4::new(std4(ip.src_addr()), tcp.src_port()),
                                    SocketAddrV4::new(std4(ip.dst_addr()), tcp.dst_port()),
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        self.wire.rx.push_back(frame);
    }

    /// Where a guest destination really is: the gateway means the host.
    fn host_target(dst: SocketAddrV4) -> SocketAddr {
        if *dst.ip() == GATEWAY {
            SocketAddr::from((Ipv4Addr::LOCALHOST, dst.port()))
        } else {
            SocketAddr::V4(dst)
        }
    }

    /// A guest SYN: listen for it in the stack and connect on the host.
    fn guest_connect(&mut self, src: SocketAddrV4, dst: SocketAddrV4) {
        // Already have this connection (a retransmitted SYN)?
        for c in &self.conns {
            let s = self.sockets.get::<tcp::Socket>(c.socket);
            let remote = s.remote_endpoint();
            let local = s.local_endpoint();
            if remote.map(|e| e.port) == Some(src.port())
                && local.map(|e| e.port) == Some(dst.port())
                && local.map(|e| e.addr) == Some(IpAddress::Ipv4(v4(*dst.ip())))
            {
                return;
            }
            if s.state() == tcp::State::Listen && s.listen_endpoint().port == dst.port() {
                return;
            }
        }
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; TCP_BUFFER]),
            tcp::SocketBuffer::new(vec![0; TCP_BUFFER]),
        );
        if socket
            .listen(IpListenEndpoint {
                addr: Some(IpAddress::Ipv4(v4(*dst.ip()))),
                port: dst.port(),
            })
            .is_err()
        {
            return;
        }
        let handle = self.sockets.add(socket);
        let target = Self::host_target(dst);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let r = TcpStream::connect_timeout(&target, Duration::from_secs(20));
            let _ = tx.send(r);
        });
        self.conns.push(Conn {
            socket: handle,
            host: None,
            connecting: Some(rx),
            to_host: Vec::new(),
            host_eof: false,
            guest_eof_sent: false,
        });
    }

    /// Incoming host connections for port forwards.
    fn accept_forwards(&mut self) {
        let mut accepted = Vec::new();
        for (l, guest_port) in &self.listeners {
            while let Ok((stream, _)) = l.accept() {
                accepted.push((stream, *guest_port));
            }
        }
        for (stream, guest_port) in accepted {
            if stream.set_nonblocking(true).is_err() {
                continue;
            }
            let mut socket = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; TCP_BUFFER]),
                tcp::SocketBuffer::new(vec![0; TCP_BUFFER]),
            );
            self.next_port = if self.next_port >= 65000 {
                49152
            } else {
                self.next_port + 1
            };
            let local = (IpAddress::Ipv4(v4(GATEWAY)), self.next_port);
            let remote = (IpAddress::Ipv4(v4(GUEST)), guest_port);
            if socket.connect(self.iface.context(), remote, local).is_err() {
                continue;
            }
            let handle = self.sockets.add(socket);
            self.conns.push(Conn {
                socket: handle,
                host: Some(stream),
                connecting: None,
                to_host: Vec::new(),
                host_eof: false,
                guest_eof_sent: false,
            });
        }
    }

    /// Moves data between each guest connection and its host socket.
    fn relay_tcp(&mut self) {
        let mut done = Vec::new();
        for (i, c) in self.conns.iter_mut().enumerate() {
            let s = self.sockets.get_mut::<tcp::Socket>(c.socket);
            if let Some(rx) = &c.connecting {
                match rx.try_recv() {
                    Ok(Ok(stream)) => {
                        let _ = stream.set_nonblocking(true);
                        let _ = stream.set_nodelay(true);
                        c.host = Some(stream);
                        c.connecting = None;
                    }
                    Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => {
                        // The host couldn't connect: refuse the guest's connection.
                        s.abort();
                        c.connecting = None;
                        done.push(i);
                        continue;
                    }
                    Err(mpsc::TryRecvError::Empty) => continue,
                }
            }
            let Some(host) = c.host.as_mut() else {
                continue;
            };
            // Host to guest.
            while !c.host_eof && s.can_send() {
                let r = s.send(|buf| match host.read(buf) {
                    Ok(0) => (0, Ok(0)),
                    Ok(n) => (n, Ok(n)),
                    Err(e) => (0, Err(e)),
                });
                match r {
                    Ok(Ok(0)) => {
                        c.host_eof = true;
                        s.close();
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => break,
                    _ => {
                        c.host_eof = true;
                        s.abort();
                    }
                }
            }
            // Guest to host.
            if c.to_host.is_empty() && s.can_recv() {
                let _ = s.recv(|buf| {
                    c.to_host.extend_from_slice(buf);
                    (buf.len(), ())
                });
            }
            while !c.to_host.is_empty() {
                match host.write(&c.to_host) {
                    Ok(0) => break,
                    Ok(n) => {
                        c.to_host.drain(..n);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        s.abort();
                        c.to_host.clear();
                        break;
                    }
                }
            }
            // The guest finished sending: pass that on.
            if !s.may_recv()
                && c.to_host.is_empty()
                && !c.guest_eof_sent
                && s.state() != tcp::State::Listen
                && s.state() != tcp::State::SynReceived
                && s.state() != tcp::State::SynSent
            {
                let _ = host.shutdown(Shutdown::Write);
                c.guest_eof_sent = true;
            }
            if matches!(s.state(), tcp::State::Closed | tcp::State::TimeWait)
                && c.to_host.is_empty()
            {
                done.push(i);
            }
        }
        for i in done.into_iter().rev() {
            let c = self.conns.remove(i);
            self.sockets.remove(c.socket);
        }
    }

    /// A UDP datagram from the guest.
    fn guest_udp(&mut self, src: Ipv4Addr, dst: Ipv4Addr, sport: u16, dport: u16, payload: &[u8]) {
        if dport == 67 {
            self.dhcp(payload);
            return;
        }
        let guest_dst = SocketAddrV4::new(dst, dport);
        let target = if dst == DNS && dport == 53 {
            self.resolver
        } else if dst == DNS {
            return;
        } else {
            Self::host_target(guest_dst)
        };
        let _ = src;
        let key = (sport, guest_dst);
        let flow = match self.udp.entry(key) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let bind: SocketAddr = if target.is_ipv4() {
                    "0.0.0.0:0".parse().expect("valid")
                } else {
                    "[::]:0".parse().expect("valid")
                };
                let Ok(sock) = UdpSocket::bind(bind) else {
                    return;
                };
                if sock.connect(target).is_err() || sock.set_nonblocking(true).is_err() {
                    return;
                }
                e.insert(UdpFlow {
                    socket: sock,
                    guest_dst,
                    last_used: StdInstant::now(),
                })
            }
        };
        flow.last_used = StdInstant::now();
        let _ = flow.socket.send(payload);
    }

    /// Replies on UDP flows, back to the guest.
    fn poll_udp(&mut self) {
        let mut buf = vec![0u8; 65536];
        let mut replies = Vec::new();
        self.udp.retain(|(guest_port, _), flow| {
            while let Ok(n) = flow.socket.recv(&mut buf) {
                flow.last_used = StdInstant::now();
                replies.push((flow.guest_dst, *guest_port, buf[..n].to_vec()));
            }
            flow.last_used.elapsed() < UDP_IDLE
        });
        for (from, guest_port, data) in replies {
            self.send_udp_to_guest(from, SocketAddrV4::new(GUEST, guest_port), &data);
        }
    }

    fn send_udp_to_guest(&mut self, from: SocketAddrV4, to: SocketAddrV4, payload: &[u8]) {
        let dst_mac = self.guest_mac.unwrap_or(EthernetAddress::BROADCAST);
        let frame = udp_frame(dst_mac, from, to, payload);
        let _ = self.to_guest.send(frame);
    }

    /// A small DHCP server: everyone gets 10.0.2.15.
    fn dhcp(&mut self, payload: &[u8]) {
        let Ok(pkt) = DhcpPacket::new_checked(payload) else {
            return;
        };
        let Ok(req) = DhcpRepr::parse(&pkt) else {
            return;
        };
        let reply_type = match req.message_type {
            DhcpMessageType::Discover => DhcpMessageType::Offer,
            DhcpMessageType::Request => DhcpMessageType::Ack,
            _ => return,
        };
        self.guest_mac = Some(req.client_hardware_address);
        let mut dns = heapless::Vec::new();
        let _ = dns.push(v4(DNS));
        let reply = DhcpRepr {
            message_type: reply_type,
            transaction_id: req.transaction_id,
            secs: 0,
            client_hardware_address: req.client_hardware_address,
            client_ip: Ipv4Address::UNSPECIFIED,
            your_ip: v4(GUEST),
            server_ip: v4(GATEWAY),
            router: Some(v4(GATEWAY)),
            subnet_mask: Some(v4(NETMASK)),
            relay_agent_ip: Ipv4Address::UNSPECIFIED,
            broadcast: req.broadcast,
            requested_ip: None,
            client_identifier: None,
            server_identifier: Some(v4(GATEWAY)),
            parameter_request_list: None,
            dns_servers: Some(dns),
            max_size: None,
            lease_duration: Some(DHCP_LEASE),
            renew_duration: None,
            rebind_duration: None,
            additional_options: &[],
        };
        let mut out = vec![0u8; reply.buffer_len()];
        let mut p = DhcpPacket::new_unchecked(&mut out[..]);
        if reply.emit(&mut p).is_err() {
            return;
        }
        let frame = udp_frame(
            EthernetAddress::BROADCAST,
            SocketAddrV4::new(GATEWAY, 67),
            SocketAddrV4::new(Ipv4Addr::BROADCAST, 68),
            &out,
        );
        let _ = self.to_guest.send(frame);
    }
}

/// An Ethernet frame carrying a UDP datagram from the gateway's side.
fn udp_frame(
    dst_mac: EthernetAddress,
    from: SocketAddrV4,
    to: SocketAddrV4,
    payload: &[u8],
) -> Vec<u8> {
    let udp = UdpRepr {
        src_port: from.port(),
        dst_port: to.port(),
    };
    let ip = Ipv4Repr {
        src_addr: v4(*from.ip()),
        dst_addr: v4(*to.ip()),
        next_header: IpProtocol::Udp,
        payload_len: udp.header_len() + payload.len(),
        hop_limit: 64,
    };
    let eth = EthernetRepr {
        src_addr: EthernetAddress(GATEWAY_MAC),
        dst_addr: dst_mac,
        ethertype: EthernetProtocol::Ipv4,
    };
    let mut buf = vec![0u8; eth.buffer_len() + ip.buffer_len() + ip.payload_len];
    let mut f = EthernetFrame::new_unchecked(&mut buf[..]);
    eth.emit(&mut f);
    let mut ipp = Ipv4Packet::new_unchecked(f.payload_mut());
    ip.emit(&mut ipp, &smoltcp::phy::ChecksumCapabilities::default());
    let mut u = UdpPacket::new_unchecked(ipp.payload_mut());
    udp.emit(
        &mut u,
        &IpAddress::Ipv4(ip.src_addr),
        &IpAddress::Ipv4(ip.dst_addr),
        payload.len(),
        |b| b.copy_from_slice(payload),
        &smoltcp::phy::ChecksumCapabilities::default(),
    );
    buf
}

/// Resolves a host name (used by tests).
#[allow(dead_code)]
fn resolve(name: &str) -> Option<SocketAddr> {
    name.to_socket_addrs().ok()?.next()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

    /// The guest's side, as a second TCP/IP stack.
    struct GuestWire {
        tx: UserNetSender,
        rx: UserNetReceiver,
    }

    impl GuestWire {
        fn take(&mut self) -> Option<Vec<u8>> {
            self.rx.0.recv_timeout(Duration::from_millis(1)).ok()
        }
    }

    struct GuestTx<'a>(&'a mut UserNetSender);
    impl phy::TxToken for GuestTx<'_> {
        fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
            let mut buf = vec![0u8; len];
            let r = f(&mut buf);
            let _ = self.0.send(&buf);
            r
        }
    }

    impl Device for GuestWire {
        type RxToken<'a> = RxToken;
        type TxToken<'a> = GuestTx<'a>;
        fn receive(&mut self, _t: Instant) -> Option<(RxToken, GuestTx<'_>)> {
            let f = self.take()?;
            Some((RxToken(f), GuestTx(&mut self.tx)))
        }
        fn transmit(&mut self, _t: Instant) -> Option<GuestTx<'_>> {
            Some(GuestTx(&mut self.tx))
        }
        fn capabilities(&self) -> DeviceCapabilities {
            let mut caps = DeviceCapabilities::default();
            caps.medium = Medium::Ethernet;
            caps.max_transmission_unit = MTU + 14;
            caps
        }
    }

    fn guest(cfg: UserNetConfig) -> (GuestWire, Interface) {
        let (tx, rx) = start(cfg).unwrap();
        let mut wire = GuestWire { tx, rx };
        let config = Config::new(HardwareAddress::Ethernet(EthernetAddress(GUEST_MAC)));
        let mut iface = Interface::new(config, &mut wire, Instant::from_millis(0));
        iface.update_ip_addrs(|a| {
            let _ = a.push(IpCidr::new(IpAddress::Ipv4(GUEST), 24));
        });
        iface.routes_mut().add_default_ipv4_route(GATEWAY).unwrap();
        (wire, iface)
    }

    fn pump(
        wire: &mut GuestWire,
        iface: &mut Interface,
        sockets: &mut SocketSet,
        start: StdInstant,
    ) {
        let now = Instant::from_millis(start.elapsed().as_millis() as i64);
        iface.poll(now, wire, sockets);
    }

    #[test]
    fn dhcp_offers_the_guest_address() {
        let (tx, mut rx) = start(UserNetConfig::default()).unwrap();
        let mut tx = tx;
        let discover = DhcpRepr {
            message_type: DhcpMessageType::Discover,
            transaction_id: 0x1234,
            secs: 0,
            client_hardware_address: EthernetAddress(GUEST_MAC),
            client_ip: Ipv4Address::UNSPECIFIED,
            your_ip: Ipv4Address::UNSPECIFIED,
            server_ip: Ipv4Address::UNSPECIFIED,
            router: None,
            subnet_mask: None,
            relay_agent_ip: Ipv4Address::UNSPECIFIED,
            broadcast: true,
            requested_ip: None,
            client_identifier: Some(EthernetAddress(GUEST_MAC)),
            server_identifier: None,
            parameter_request_list: None,
            dns_servers: None,
            max_size: None,
            lease_duration: None,
            renew_duration: None,
            rebind_duration: None,
            additional_options: &[],
        };
        let mut payload = vec![0u8; discover.buffer_len()];
        discover
            .emit(&mut DhcpPacket::new_unchecked(&mut payload[..]))
            .unwrap();
        let mut frame = udp_frame(
            EthernetAddress::BROADCAST,
            SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 68),
            SocketAddrV4::new(Ipv4Addr::BROADCAST, 67),
            &payload,
        );
        frame[6..12].copy_from_slice(&GUEST_MAC);
        tx.send(&frame).unwrap();
        let mut buf = vec![0u8; 2048];
        let n = rx.recv(&mut buf).unwrap();
        let eth = EthernetFrame::new_checked(&buf[..n]).unwrap();
        let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
        let udp = UdpPacket::new_checked(ip.payload()).unwrap();
        let pkt = DhcpPacket::new_checked(udp.payload()).unwrap();
        let offer = DhcpRepr::parse(&pkt).unwrap();
        assert_eq!(offer.message_type, DhcpMessageType::Offer);
        assert_eq!(offer.your_ip, GUEST);
        assert_eq!(offer.router, Some(GATEWAY));
        assert_eq!(offer.dns_servers.unwrap()[0], DNS);
    }

    #[test]
    fn tcp_to_the_host_and_back() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let host = std::thread::spawn(move || {
            let (mut s, _) = server.accept().unwrap();
            s.write_all(b"hello guest").unwrap();
            let mut got = [0u8; 10];
            s.read_exact(&mut got).unwrap();
            got
        });
        let (mut wire, mut iface) = guest(UserNetConfig::default());
        let mut sockets = SocketSet::new(Vec::new());
        let mut sock = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 65536]),
            tcp::SocketBuffer::new(vec![0; 65536]),
        );
        sock.connect(iface.context(), (IpAddress::Ipv4(GATEWAY), port), 40000)
            .unwrap();
        let h = sockets.add(sock);
        let start = StdInstant::now();
        let mut received = Vec::new();
        let mut sent = false;
        while start.elapsed() < Duration::from_secs(10) && (received.len() < 11 || !sent) {
            pump(&mut wire, &mut iface, &mut sockets, start);
            let s = sockets.get_mut::<tcp::Socket>(h);
            if s.can_recv() {
                s.recv(|b| {
                    received.extend_from_slice(b);
                    (b.len(), ())
                })
                .unwrap();
            }
            if !sent && s.can_send() {
                s.send_slice(b"hello host").unwrap();
                sent = true;
            }
        }
        for _ in 0..200 {
            pump(&mut wire, &mut iface, &mut sockets, start);
        }
        assert_eq!(received, b"hello guest");
        assert_eq!(&host.join().unwrap(), b"hello host");
    }

    #[test]
    fn port_forward_reaches_the_guest() {
        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let fwd_port = probe.local_addr().unwrap().port();
        drop(probe);
        let cfg = UserNetConfig::parse(&format!("hostfwd=tcp:{fwd_port}-:8080")).unwrap();
        let (mut wire, mut iface) = guest(cfg);
        let mut sockets = SocketSet::new(Vec::new());
        let mut sock = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 65536]),
            tcp::SocketBuffer::new(vec![0; 65536]),
        );
        sock.listen(8080).unwrap();
        let h = sockets.add(sock);
        let client = std::thread::spawn(move || {
            let mut s = TcpStream::connect(("127.0.0.1", fwd_port)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut got = [0u8; 9];
            s.read_exact(&mut got).unwrap();
            got
        });
        let start = StdInstant::now();
        let mut sent = false;
        while start.elapsed() < Duration::from_secs(10) && !client.is_finished() {
            pump(&mut wire, &mut iface, &mut sockets, start);
            let s = sockets.get_mut::<tcp::Socket>(h);
            if !sent && s.can_send() {
                s.send_slice(b"from vm!!").unwrap();
                sent = true;
            }
        }
        assert_eq!(&client.join().unwrap(), b"from vm!!");
    }

    #[test]
    fn udp_to_the_host_and_back() {
        let echo = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = echo.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut b = [0u8; 100];
            let (n, from) = echo.recv_from(&mut b).unwrap();
            echo.send_to(&b[..n], from).unwrap();
        });
        let (mut tx, mut rx) = start(UserNetConfig::default()).unwrap();
        let mut frame = udp_frame(
            EthernetAddress(GATEWAY_MAC),
            SocketAddrV4::new(GUEST, 5000),
            SocketAddrV4::new(GATEWAY, port),
            b"ping",
        );
        frame[6..12].copy_from_slice(&GUEST_MAC);
        tx.send(&frame).unwrap();
        let mut buf = vec![0u8; 2048];
        let n = rx.recv(&mut buf).unwrap();
        let eth = EthernetFrame::new_checked(&buf[..n]).unwrap();
        assert_eq!(eth.dst_addr(), EthernetAddress(GUEST_MAC));
        let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
        assert_eq!(ip.src_addr(), GATEWAY);
        let udp = UdpPacket::new_checked(ip.payload()).unwrap();
        assert_eq!((udp.src_port(), udp.dst_port()), (port, 5000));
        assert_eq!(udp.payload(), b"ping");
    }

    #[test]
    fn parses_forwards() {
        let c = UserNetConfig::parse("hostfwd=tcp:2222-:22,hostfwd=tcp:0.0.0.0:8080-:80").unwrap();
        assert_eq!(c.forwards.len(), 2);
        assert_eq!(c.forwards[0].host, "127.0.0.1:2222".parse().unwrap());
        assert_eq!(c.forwards[1].guest_port, 80);
        assert!(UserNetConfig::parse("bogus").is_err());
    }
}
