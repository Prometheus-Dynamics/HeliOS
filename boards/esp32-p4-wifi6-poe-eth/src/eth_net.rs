//! Native 100 Mbps RMII Ethernet (`IP101GRI` PHY) + zero-executor IPv4/HTTP/WS stack for
//! Waveshare `ESP32-P4-WIFI6-POE-ETH` (SKU 32834).
//!
//! Pin map verified from `coord/boards.md` & `ESP32-P4-WIFI6-POE-ETH-Schematic.pdf`:
//! - `RMII_CLK = GPIO50` (50 MHz external REF_CLK input from IP101GRI oscillator)
//! - `RXD0 = GPIO29`, `RXD1 = GPIO30`, `CRS_DV = GPIO28`
//! - `TXD0 = GPIO34`, `TXD1 = GPIO35`, `TX_EN = GPIO49`
//! - `MDC = GPIO31`, `MDIO = GPIO52`, `PHY_RST = GPIO51`
//!
//! Protocol stack (all `#![no_std]`, zero background executor overhead):
//! - `esp_hal::ethernet::Ethernet<'d, Blocking, GenericPhy>` with static L2MEM
//!   `EthernetDmaStorage<6, 6>` (~19.2 KiB).
//! - `lemnos-contract-net-link`: `AutoIpManager` (RFC 2131 DHCPv4 client + automatic RFC 3927
//!   `169.254.x.x` link-local fallback + ARP + ICMPv4 Echo `ping` + RFC 6762 `.local` mDNS) and
//!   `MdnsAnnounceScheduler` advertising `esp32-p4-01.local` (`_http._tcp`, port 80).
//! - `smoltcp 0.13.1` (`Interface` + `SocketSet` with 6 concurrent TCP port 80 sockets in Hex
//!   PSRAM) driving `helios-mcu::tcp::TcpHttpConn<2048>` (`bundled-ui-full`, `/v1/*`, `/v1/live/ws`,
//!   and `/v1/cameras/{id}/preview` MJPEG/WS) seamlessly alongside the existing `HMCU` v1 USB-UART
//!   tunnel.

use alloc::{boxed::Box, collections::VecDeque, vec, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use daedalus_cpu::chip::StrBuf;
use embedded_hal::delay::DelayNs;
use esp_hal::{
    Blocking,
    delay::Delay,
    efuse,
    ethernet::{
        Ethernet, EthernetDmaStorage, RmiiPinBundle,
        clock::ExternalRefClock,
        mac::Speed,
        phy::generic::GenericPhy,
    },
    gpio::{Level, Output, OutputConfig},
    peripherals::{
        ETH, GPIO28, GPIO29, GPIO30, GPIO31, GPIO34, GPIO35, GPIO49, GPIO50, GPIO51, GPIO52,
    },
};
use esp_println::println;
use helios_mcu::{
    bundled_ui::BUNDLED_UI,
    tcp::TcpHttpConn,
};
use lab_demo_common::Clock;
use lemnos_contract_net_link::{
    AutoIpManager, AutoIpMode, Ipv4Addr, MacAddr, MdnsAnnounceScheduler, MdnsServiceConfig,
    ResponderAction,
};
use smoltcp::{
    iface::{Config as IfaceConfig, Interface, SocketHandle, SocketSet},
    phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken},
    socket::tcp::{self, State as TcpState},
    time::Instant as SmolInstant,
    wire::{EthernetAddress, HardwareAddress, IpCidr, Ipv4Address, Ipv4Cidr},
};

use crate::mcu_host::P4HeliosMcu;

/// Number of concurrent HTTP/1.1 + WebSocket TCP port 80 sockets hosted in Hex PSRAM.
const ETH_HTTP_SOCKETS: usize = 6;
const TCP_RX_BUF_BYTES: usize = 4 * 1024;
const TCP_TX_BUF_BYTES: usize = 16 * 1024;
const HTTP_SCRATCH_BYTES: usize = 32 * 1024;
const MAX_PENDING_TX_BYTES: usize = 768 * 1024;
const MAX_RING_FRAMES: usize = 24;
const MAX_ETH_FRAME_BYTES: usize = 1536;

const MDNS_TXT: [&str; 3] = [
    "board=esp32-p4-wifi6-poe-eth",
    "api=v1",
    "runtime=no_std",
];

static mut ETH_DMA_STORAGE: EthernetDmaStorage<6, 6> = EthernetDmaStorage::new();
static ETH_STORAGE_TAKEN: AtomicBool = AtomicBool::new(false);

fn take_eth_dma_storage() -> Option<&'static mut EthernetDmaStorage<6, 6>> {
    if ETH_STORAGE_TAKEN.swap(true, Ordering::AcqRel) {
        return None;
    }
    // SAFETY: guarded by `ETH_STORAGE_TAKEN`, claimed at most once on boot.
    Some(unsafe { &mut *core::ptr::addr_of_mut!(ETH_DMA_STORAGE) })
}

/// All GPIO + EMAC peripherals required for Waveshare ESP32-P4-WIFI6-POE-ETH RMII `IP101GRI`.
pub struct P4EthPins<'d> {
    pub eth: ETH<'d>,
    pub rmii_clk: GPIO50<'d>,
    pub rxd0: GPIO29<'d>,
    pub rxd1: GPIO30<'d>,
    pub crs_dv: GPIO28<'d>,
    pub txd0: GPIO34<'d>,
    pub txd1: GPIO35<'d>,
    pub tx_en: GPIO49<'d>,
    pub mdc: GPIO31<'d>,
    pub mdio: GPIO52<'d>,
    pub phy_rst: GPIO51<'d>,
}

/// Pre-allocated fixed-slot Ethernet frame ring (allocated once in PSRAM heap on boot ->
/// **zero** heap allocations/frees per packet in steady state!).
struct FrameRing {
    slots: Box<[[u8; MAX_ETH_FRAME_BYTES]]>,
    lens: Box<[u16]>,
    head: usize,
    count: usize,
}

impl FrameRing {
    #[inline(never)]
    fn new(cap: usize) -> Self {
        Self {
            slots: vec![[0u8; MAX_ETH_FRAME_BYTES]; cap].into_boxed_slice(),
            lens: vec![0u16; cap].into_boxed_slice(),
            head: 0,
            count: 0,
        }
    }

    #[inline]
    fn cap(&self) -> usize {
        self.slots.len()
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    fn is_full(&self) -> bool {
        self.count >= self.cap()
    }

    #[inline]
    fn push_copy(&mut self, frame: &[u8]) {
        if self.is_full() || frame.len() > MAX_ETH_FRAME_BYTES {
            return;
        }
        let tail = (self.head + self.count) % self.cap();
        self.slots[tail][..frame.len()].copy_from_slice(frame);
        self.lens[tail] = frame.len() as u16;
        self.count += 1;
    }

    #[inline]
    fn front_slice(&self) -> Option<&[u8]> {
        if self.is_empty() {
            return None;
        }
        let n = usize::from(self.lens[self.head]);
        Some(&self.slots[self.head][..n])
    }

    #[inline]
    fn pop_front_discard(&mut self) {
        if self.count > 0 {
            self.head = (self.head + 1) % self.cap();
            self.count -= 1;
        }
    }
}

/// Zero-executor, zero-allocation in-memory `smoltcp` bridge device fed from
/// `Ethernet<'d, Blocking, GenericPhy>`.
struct EthBridgeDevice {
    rx_ring: FrameRing,
    tx_ring: FrameRing,
}

impl EthBridgeDevice {
    fn new() -> Self {
        Self {
            rx_ring: FrameRing::new(MAX_RING_FRAMES),
            tx_ring: FrameRing::new(MAX_RING_FRAMES * 2),
        }
    }

    #[inline]
    fn push_rx(&mut self, frame: &[u8]) {
        self.rx_ring.push_copy(frame);
    }
}

struct BridgeRxToken<'a>(&'a mut FrameRing);

impl RxToken for BridgeRxToken<'_> {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        let idx = self.0.head;
        let len = usize::from(self.0.lens[idx]);
        let res = f(&self.0.slots[idx][..len]);
        self.0.pop_front_discard();
        res
    }
}

struct BridgeTxToken<'a>(&'a mut FrameRing);

impl TxToken for BridgeTxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let n = len.min(MAX_ETH_FRAME_BYTES);
        let tail = (self.0.head + self.0.count) % self.0.cap();
        let res = f(&mut self.0.slots[tail][..n]);
        if !self.0.is_full() && len <= MAX_ETH_FRAME_BYTES {
            self.0.lens[tail] = n as u16;
            self.0.count += 1;
        }
        res
    }
}

impl Device for EthBridgeDevice {
    type RxToken<'a> = BridgeRxToken<'a> where Self: 'a;
    type TxToken<'a> = BridgeTxToken<'a> where Self: 'a;

    fn receive(&mut self, _timestamp: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        if self.rx_ring.is_empty() || self.tx_ring.is_full() {
            return None;
        }
        Some((BridgeRxToken(&mut self.rx_ring), BridgeTxToken(&mut self.tx_ring)))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        if !self.tx_ring.is_full() {
            Some(BridgeTxToken(&mut self.tx_ring))
        } else {
            None
        }
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        caps.max_burst_size = Some(6);
        caps.checksum = ChecksumCapabilities::default();
        caps
    }
}

struct EthHttpSlot {
    handle: SocketHandle,
    conn: Box<TcpHttpConn<4096>>,
    pending_tx: VecDeque<u8>,
}

/// Complete native ESP32-P4 RMII Ethernet + `AutoIpManager` + mDNS + TCP/HTTP/WS server.
pub struct P4EthNet<'d> {
    _phy_rst: Output<'d>,
    eth: Ethernet<'d, Blocking, GenericPhy>,
    auto_ip: AutoIpManager<'static>,
    mdns_sched: MdnsAnnounceScheduler<'static>,
    dev: EthBridgeDevice,
    iface: Interface,
    sockets: SocketSet<'static>,
    slots: Vec<EthHttpSlot>,
    tx_buf: Vec<u8>,
    http_scratch: Vec<u8>,
    rx_tmp: Vec<u8>,
    link_up: bool,
    speed_mbps: u16,
    full_duplex: bool,
    active_ip: Option<Ipv4Addr>,
    last_link_poll_us: u64,
    preview_seq: u64,
    pub rx_frames: u32,
    pub tx_frames: u32,
}

#[inline(never)]
fn alloc_tcp_conn() -> Box<TcpHttpConn<4096>> {
    Box::new(TcpHttpConn::new())
}

impl<'d> P4EthNet<'d> {
    /// Resets `IP101GRI` (`GPIO51`), initializes ESP32-P4 EMAC + RMII (`GPIO50` 50 MHz REF_CLK),
    /// probes MDIO for the PHY, and prepares `AutoIpManager` + mDNS + 6 TCP port 80 slots.
    #[inline(never)]
    pub fn init<C: Clock>(pins: P4EthPins<'d>, delay: &mut Delay, clock: &C) -> Option<Box<Self>> {
        let storage = take_eth_dma_storage()?;

        // Hardware reset `IP101GRI` via `PHY_RST = GPIO51` (20 ms low -> 30 ms settle).
        let mut phy_rst = Output::new(pins.phy_rst, Level::Low, OutputConfig::default());
        delay.delay_ms(20);
        phy_rst.set_high();
        delay.delay_ms(30);

        let mac: [u8; 6] = efuse::base_mac_address()
            .as_bytes()
            .try_into()
            .unwrap_or([0xe8, 0xf6, 0x0a, 0xe8, 0x84, 0xdf]);
        let mut eth = match Ethernet::new(
            pins.eth,
            storage,
            mac,
            GenericPhy::new_auto(),
            RmiiPinBundle {
                clock: ExternalRefClock::new(pins.rmii_clk),
                rxd0: pins.rxd0,
                rxd1: pins.rxd1,
                rx_dv: pins.crs_dv,
                txd0: pins.txd0,
                txd1: pins.txd1,
                tx_en: pins.tx_en,
                mdc: pins.mdc,
                mdio: pins.mdio,
            },
        ) {
            Ok(e) => e,
            Err(err) => {
                println!(
                    "ETH RMII IP101GRI init skipped (err={:?}); continuing on HMCU USB-UART",
                    err
                );
                return None;
            }
        };

        let link = eth.poll_link(None);
        if link.up {
            eth.set_speed(link.speed);
            eth.set_duplex(link.duplex);
        }
        let speed_mbps = match link.speed {
            Speed::_10M => 10,
            _ => 100,
        };
        let full_duplex = matches!(link.duplex, esp_hal::ethernet::mac::Duplex::Full);

        let now_us = clock.now_us();
        let now_ms = now_us / 1_000;
        let lemnos_mac = MacAddr::new(mac);
        let mdns_cfg = MdnsServiceConfig::new(
            "esp32-p4-01",
            "_http._tcp",
            80,
            Ipv4Addr::UNSPECIFIED,
        )
        .with_txt(&MDNS_TXT);
        let mut auto_ip = AutoIpManager::new(lemnos_mac).with_mdns(mdns_cfg);
        if link.up {
            auto_ip.set_link_up(true, now_ms);
        }
        let mdns_sched = MdnsAnnounceScheduler::new(lemnos_mac, mdns_cfg);

        let mut dev = EthBridgeDevice::new();
        let mut iface_cfg = IfaceConfig::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
        iface_cfg.random_seed = now_us ^ 0x5034_4554_4830_0001;
        let iface = Interface::new(
            iface_cfg,
            &mut dev,
            SmolInstant::from_millis(now_ms as i64),
        );

        let mut sockets = SocketSet::new(vec![]);
        let mut slots = Vec::with_capacity(ETH_HTTP_SOCKETS);
        for _ in 0..ETH_HTTP_SOCKETS {
            let mut sock = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0u8; TCP_RX_BUF_BYTES]),
                tcp::SocketBuffer::new(vec![0u8; TCP_TX_BUF_BYTES]),
            );
            let _ = sock.listen(80);
            let handle = sockets.add(sock);
            slots.push(EthHttpSlot {
                handle,
                conn: alloc_tcp_conn(),
                pending_tx: VecDeque::with_capacity(4096),
            });
        }

        println!(
            "ETH RMII IP101GRI ONLINE [PASS]: mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} link={} ({}Mbps {}) mDNS=esp32-p4-01.local sockets={}",
            mac[0],
            mac[1],
            mac[2],
            mac[3],
            mac[4],
            mac[5],
            if link.up { "UP" } else { "DOWN" },
            speed_mbps,
            if full_duplex { "FD" } else { "HD" },
            ETH_HTTP_SOCKETS
        );

        Some(Box::new(Self {
            _phy_rst: phy_rst,
            eth,
            auto_ip,
            mdns_sched,
            dev,
            iface,
            sockets,
            slots,
            tx_buf: vec![0u8; 1536],
            http_scratch: vec![0u8; HTTP_SCRATCH_BYTES],
            rx_tmp: vec![0u8; 2048],
            link_up: link.up,
            speed_mbps,
            full_duplex,
            active_ip: None,
            last_link_poll_us: now_us,
            preview_seq: 0,
            rx_frames: 0,
            tx_frames: 0,
        }))
    }

    #[inline]
    pub fn has_streaming_clients(&self) -> bool {
        self.active_ip.is_some() && self.slots.iter().any(|s| s.conn.is_streaming())
    }

    /// Returns the currently active IPv4 address (DHCPv4 or RFC 3927 Link-Local), if assigned.
    #[inline]
    pub fn active_ip(&self) -> Option<[u8; 4]> {
        self.active_ip.map(|ip| ip.octets())
    }

    fn flush_smoltcp_tx(&mut self) {
        while let Some(pkt) = self.dev.tx_ring.front_slice() {
            if self.eth.transmit(pkt).is_ok() {
                self.dev.tx_ring.pop_front_discard();
                self.tx_frames = self.tx_frames.wrapping_add(1);
            } else {
                // TX ring momentarily full; keep packet at front for next poll.
                break;
            }
        }
    }

    /// Non-blocking per-frame Ethernet poll (runs cleanly inside PPA SRM shadow: `< 50 us` idle).
    /// Returns `true` on frames where MDIO `poll_link` ran (every 250 ms).
    pub fn poll<C: Clock>(&mut self, clock: &C, mcu: &mut P4HeliosMcu, can_print_text: bool) -> bool {
        let now_us = clock.now_us();
        let now_ms = now_us / 1_000;
        let mut link_polled = false;

        // 1. Poll IP101GRI MDIO link state every 250 ms.
        if now_us.saturating_sub(self.last_link_poll_us) >= 250_000 {
            self.last_link_poll_us = now_us;
            link_polled = true;
            let link = self.eth.poll_link(None);
            if link.up != self.link_up {
                self.link_up = link.up;
                if link.up {
                    self.eth.set_speed(link.speed);
                    self.eth.set_duplex(link.duplex);
                    self.speed_mbps = match link.speed {
                        Speed::_10M => 10,
                        _ => 100,
                    };
                    self.full_duplex = matches!(link.duplex, esp_hal::ethernet::mac::Duplex::Full);
                    self.auto_ip.set_link_up(true, now_ms);
                    if can_print_text {
                        println!(
                            "ETH link UP ({}Mbps {}): starting DHCPv4 -> Link-Local auto-IP",
                            self.speed_mbps,
                            if self.full_duplex { "FD" } else { "HD" }
                        );
                    }
                    mcu.node.push_log(
                        now_ms,
                        "info",
                        "eth0",
                        "IP101GRI RMII link UP; starting DHCPv4 + Link-Local",
                    );
                } else {
                    self.auto_ip.set_link_up(false, now_ms);
                    self.mdns_sched.on_link_down(now_ms);
                    self.active_ip = None;
                    if can_print_text {
                        println!("ETH link DOWN");
                    }
                    mcu.node.push_log(now_ms, "warn", "eth0", "IP101GRI RMII link DOWN");
                }
            }
        }

        if !self.link_up {
            return link_polled;
        }

        // 2. Drain up to 16 incoming Ethernet frames from EMAC DMA ring.
        for _ in 0..16 {
            let Ok(frame) = self.eth.receive() else {
                break;
            };
            self.rx_frames = self.rx_frames.wrapping_add(1);

            // Inspect EtherType / IP proto before releasing DMA descriptor.
            let forward_to_smoltcp = if self.auto_ip.active_ip().is_some() && frame.len() >= 28 {
                let et = u16::from_be_bytes([frame[12], frame[13]]);
                if et == 0x0800 {
                    // IPv4 TCP (`proto == 6`): forward to smoltcp TCP stack.
                    frame[23] == 6
                } else if et == 0x0806 {
                    // ARP Reply (`opcode == 2`): feed smoltcp neighbor cache without duplicate reply.
                    u16::from_be_bytes([frame[20], frame[21]]) == 2
                } else {
                    false
                }
            } else {
                false
            };

            if forward_to_smoltcp {
                self.dev.push_rx(frame);
            }

            let action = self.auto_ip.handle_ethernet_frame(
                frame,
                now_us,
                now_ms,
                &mut self.tx_buf,
            );
            self.eth.pop_rx();

            if let ResponderAction::Reply(n) = action {
                if self.eth.transmit(&self.tx_buf[..n]).is_ok() {
                    self.tx_frames = self.tx_frames.wrapping_add(1);
                }
            }
        }

        // 3. Advance `AutoIpManager` timers (DHCPv4 discover/renew + RFC 3927 ARP probes).
        for _ in 0..4 {
            if let Some(n) = self.auto_ip.poll_tx(now_ms, &mut self.tx_buf) {
                if self.eth.transmit(&self.tx_buf[..n]).is_ok() {
                    self.tx_frames = self.tx_frames.wrapping_add(1);
                }
            } else {
                break;
            }
        }

        // 4. Sync IPv4 address transitions into `smoltcp` + `MdnsAnnounceScheduler`.
        let cur_ip = self.auto_ip.active_ip();
        if cur_ip != self.active_ip {
            self.active_ip = cur_ip;
            if let Some(ip) = cur_ip {
                let oct = ip.octets();
                let (prefix, gw, mode_str) = match self.auto_ip.mode() {
                    AutoIpMode::DhcpBound(lease) => (lease.prefix_len(), lease.router, "DHCP"),
                    AutoIpMode::LinkLocalActive(_) => (16, None, "LINK-LOCAL"),
                    _ => (16, None, "AUTO"),
                };
                self.iface.update_ip_addrs(|addrs| {
                    addrs.clear();
                    let _ = addrs.push(IpCidr::Ipv4(Ipv4Cidr::new(
                        Ipv4Address::new(oct[0], oct[1], oct[2], oct[3]),
                        prefix,
                    )));
                });
                if let Some(r) = gw {
                    let ro = r.octets();
                    let _ = self
                        .iface
                        .routes_mut()
                        .add_default_ipv4_route(Ipv4Address::new(ro[0], ro[1], ro[2], ro[3]));
                } else {
                    self.iface.routes_mut().remove_default_ipv4_route();
                }
                self.mdns_sched.on_ipv4_ready(ip, now_ms);

                let mut msg = StrBuf::<64>::new();
                let _ = msg.push_str("ETH ");
                let _ = msg.push_str(mode_str);
                let _ = msg.push_str(" http://");
                let _ = msg.push_u32(u32::from(oct[0]));
                let _ = msg.push_byte(b'.');
                let _ = msg.push_u32(u32::from(oct[1]));
                let _ = msg.push_byte(b'.');
                let _ = msg.push_u32(u32::from(oct[2]));
                let _ = msg.push_byte(b'.');
                let _ = msg.push_u32(u32::from(oct[3]));
                let _ = msg.push_str("/ (esp32-p4-01.local)");
                mcu.node.push_log(now_ms, "info", "eth0", msg.as_str());
                if can_print_text {
                    println!(
                        "ETH IPv4 READY [{}]: http://{}.{}.{}.{}/{}, http://esp32-p4-01.local/",
                        mode_str, oct[0], oct[1], oct[2], oct[3], prefix
                    );
                }
            }
        }

        // 5. Emit any due `.local` mDNS startup / refresh announcements.
        if let Some((_kind, n)) = self.mdns_sched.poll_tx(now_ms, &mut self.tx_buf) {
            if self.eth.transmit(&self.tx_buf[..n]).is_ok() {
                self.tx_frames = self.tx_frames.wrapping_add(1);
            }
        }

        // 6. Pump `smoltcp` TCP stack + 6 `helios-mcu` HTTP/WS slots.
        if self.active_ip.is_none() {
            return link_polled;
        }
        let smol_now = SmolInstant::from_millis(now_ms as i64);
        let _ = self.iface.poll(smol_now, &mut self.dev, &mut self.sockets);
        self.flush_smoltcp_tx();

        let node = &*mcu.node;
        let engine = &mut *mcu.engine;
        let scratch = &mut self.http_scratch;
        let rx_tmp = &mut self.rx_tmp;

        for slot in &mut self.slots {
            let sock = self.sockets.get_mut::<tcp::Socket<'_>>(slot.handle);

            if !sock.is_open() {
                slot.conn.reset();
                slot.pending_tx.clear();
                let _ = sock.listen(80);
                continue;
            }

            if sock.state() == TcpState::CloseWait && slot.pending_tx.is_empty() {
                sock.close();
                continue;
            }

            if sock.can_recv() {
                if let Ok(n) = sock.recv_slice(rx_tmp) {
                    if n > 0 {
                        let pending = &mut slot.pending_tx;
                        slot.conn.feed_rx(
                            &rx_tmp[..n],
                            node,
                            engine,
                            BUNDLED_UI,
                            scratch,
                            &mut |bytes| {
                                if pending.len() + bytes.len() <= MAX_PENDING_TX_BYTES {
                                    pending.extend(bytes.iter().copied());
                                }
                            },
                        );
                    }
                }
            }

            while sock.can_send() && !slot.pending_tx.is_empty() {
                let (s0, _) = slot.pending_tx.as_slices();
                if s0.is_empty() {
                    break;
                }
                match sock.send_slice(s0) {
                    Ok(sent) if sent > 0 => {
                        slot.pending_tx.drain(..sent);
                    }
                    _ => break,
                }
            }

            if slot.conn.is_closed() && slot.pending_tx.is_empty() && sock.is_active() {
                sock.close();
            }
        }

        let _ = self.iface.poll(smol_now, &mut self.dev, &mut self.sockets);
        self.flush_smoltcp_tx();
        link_polled
    }

    /// Pushes one live telemetry tick to any Ethernet `/v1/live/ws` or `/v1/events` client.
    pub fn maybe_push_live_tick(&mut self, mcu: &P4HeliosMcu) {
        if self.active_ip.is_none() {
            return;
        }
        let engine = &*mcu.engine;
        let scratch = &mut self.http_scratch;
        for slot in &mut self.slots {
            if !slot.conn.is_streaming() || slot.pending_tx.len() > 32 * 1024 {
                continue;
            }
            let pending = &mut slot.pending_tx;
            slot.conn.push_live_tick(engine, scratch, &mut |bytes| {
                if pending.len() + bytes.len() <= MAX_PENDING_TX_BYTES {
                    pending.extend(bytes.iter().copied());
                }
            });
        }
    }

    /// Pushes one encoded JPEG preview frame to any Ethernet `/preview` MJPEG or `/preview/ws` client.
    pub fn maybe_push_preview_jpeg(&mut self, jpeg: &[u8], w: u16, h: u16, timestamp_ns: u64) {
        if self.active_ip.is_none() || jpeg.is_empty() {
            return;
        }
        let has_stream = self.slots.iter().any(|s| s.conn.is_streaming());
        if !has_stream {
            return;
        }
        self.preview_seq = self.preview_seq.wrapping_add(1);
        let seq = self.preview_seq;
        let scratch = &mut self.http_scratch;
        for slot in &mut self.slots {
            if !slot.conn.is_streaming() || slot.pending_tx.len() > 32 * 1024 {
                continue;
            }
            let pending = &mut slot.pending_tx;
            slot.conn.push_preview_jpeg(
                seq,
                timestamp_ns,
                w,
                h,
                jpeg,
                scratch,
                &mut |bytes| {
                    if pending.len() + bytes.len() <= MAX_PENDING_TX_BYTES {
                        pending.extend(bytes.iter().copied());
                    }
                },
            );
        }
    }
}
