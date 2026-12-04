//! ESP32-S3-LCD-1.47B native on-chip USB-OTG Composite (`CDC-NCM` Ethernet + `CDC-ACM` Serial)
//! networking stack running exclusively on Core 1 (`APP_CPU`) via `esp-rtos::start_on_second_core_only`.
//!
//! Architecture & strict invariants:
//! - **Core 0 (`PRO_CPU`)** remains 100% bare-metal (ST7789T LCD + QMI8658 IMU + WS2812 + Eidos)
//!   and NEVER calls any `esp-rtos` or `embassy` API. Cross-core state is exchanged strictly via
//!   `critical_section::Mutex<RefCell<...>>` and atomics.
//! - **Core 1 (`APP_CPU`)** owns `TIMG0::timer0`, `USB_FS` (`GPIO20` D+, `GPIO19` D-),
//!   `embassy-usb` composite `CDC-NCM` + `CDC-ACM`, `embassy-net` (`10.42.<octet>.1/30`),
//!   a zero-`sudo` `#![no_std]` UDP `67 -> 68` DHCPv4 server (NO Option 3 Router / NO Option 6 DNS,
//!   so host default routing is untouched), 4 concurrent TCP port `80` `helios-mcu` HTTP/WS/MJPEG
//!   workers serving `bundled-ui-full`, and zero-button ROM download-mode recovery on `1200`-baud
//!   CDC-ACM line coding or `b"BOOT!"`.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::{
    cell::RefCell,
    fmt::Write as _,
    sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
};

use critical_section::Mutex;
use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_net::{
    Config as NetConfig, Ipv4Address, Ipv4Cidr, Runner as NetRunner, Stack as NetStack,
    StackResources, StaticConfigV4,
    tcp::TcpSocket,
    udp::{PacketMetadata, UdpSocket},
};
use embassy_time::{Duration, Timer};
use embassy_usb::{
    Builder as UsbBuilder, Config as UsbConfig, UsbDevice,
    class::{
        cdc_acm::{
            CdcAcmClass, ControlChanged as AcmControlChanged, Receiver as AcmReceiver,
            Sender as AcmSender, State as AcmState,
        },
        cdc_ncm::{
            CdcNcmClass, State as NcmState,
            embassy_net::{
                Device as NcmNetDevice, Runner as NcmNetRunner, State as NcmNetState,
            },
        },
    },
};
use esp_hal::{
    peripherals::{
        CPU_CTRL, FROM_CPU_INTR1, GPIO19, GPIO20, LPWR, TIMG0, USB_DEVICE, USB_FS, USB_WRAP,
    },
    system::Stack as CoreStack,
    timer::timg::TimerGroup,
    usb::otg::{
        Usb,
        embassy_usb_device::{Config as OtgConfig, Driver as OtgDriver},
    },
};
use helios_mcu::{
    bundled_ui::{BUNDLED_UI, BUNDLED_UI_BYTES},
    engine::{LoopLatency, MAX_DETECTIONS, McuEngine, PipelineLatency, TagObservation},
    node::{McuNode, McuPeripheral, NodeIdentity, PeripheralKind, SystemMetrics},
    tcp::{TcpConnMode, TcpHttpConn},
};
use lab_demo_common::vision::{Btc4WireMeta, UsbBtc4Receiver};
use lemnos_contract_net_link::UsbNcmIdentity;
use static_cell::{ConstStaticCell, StaticCell};
use styx_simd::jpeg::r8_to_jpeg;

/// USB Full-Speed bulk/interrupt packet size.
const USB_MAX_PACKET_SIZE: u16 = 64;
/// Ethernet MTU for CDC-NCM.
const NCM_MTU: usize = 1514;
/// Number of concurrent TCP port 80 HTTP/WebSocket workers (Chromium opens up to 6 HTTP + 2 WS
/// sockets simultaneously, so 10 workers ensures LISTEN slots are always available with 0 RSTs).
const HTTP_WORKERS: usize = 10;
/// Maximum incoming BTC4 wire payload (`640x480` = `76,800 B`).
const MAX_BTC4_PAYLOAD: usize = 76_800;
/// Size of the Core 0 <-> Core 1 CDC-ACM log ring buffer.
const LOG_RING_BYTES: usize = 4096;

/// Espressif VID (`303a` stays allowlisted by `scripts/esp-ports.sh`).
const USB_VID: u16 = 0x303a;
/// Lab composite CDC-NCM + CDC-ACM PID.
const USB_PID: u16 = 0x4001;

/// Core 1 (`APP_CPU`) RTOS stack (`24 KiB` internal SRAM).
static CORE1_STACK: ConstStaticCell<CoreStack<24_576>> = ConstStaticCell::new(CoreStack::new());
static CORE1_EXECUTOR: StaticCell<esp_rtos::embassy::Executor> = StaticCell::new();

static EP_OUT_BUF: ConstStaticCell<[u8; 512]> = ConstStaticCell::new([0u8; 512]);
static CONFIG_DESC: ConstStaticCell<[u8; 256]> = ConstStaticCell::new([0u8; 256]);
static BOS_DESC: ConstStaticCell<[u8; 256]> = ConstStaticCell::new([0u8; 256]);
static MSOS_DESC: ConstStaticCell<[u8; 128]> = ConstStaticCell::new([0u8; 128]);
static CONTROL_BUF: ConstStaticCell<[u8; 128]> = ConstStaticCell::new([0u8; 128]);
static NCM_STATE: StaticCell<NcmState<'static>> = StaticCell::new();
static NCM_NET_STATE: ConstStaticCell<NcmNetState<NCM_MTU, 4, 4>> =
    ConstStaticCell::new(NcmNetState::new());
static ACM_STATE: StaticCell<AcmState<'static>> = StaticCell::new();
static NET_RESOURCES: ConstStaticCell<StackResources<14>> =
    ConstStaticCell::new(StackResources::new());

static SERIAL_BUF: ConstStaticCell<[u8; 17]> = ConstStaticCell::new([0u8; 17]);
static IP_LABEL_BUF: ConstStaticCell<[u8; 24]> = ConstStaticCell::new([0u8; 24]);
static LIVE_LABEL_BUF: ConstStaticCell<[u8; 24]> = ConstStaticCell::new([0u8; 24]);

static ACTIVE_PREVIEW_CLIENTS: AtomicUsize = AtomicUsize::new(0);
static USB_LINK_UP: AtomicBool = AtomicBool::new(false);
static DHCP_LEASES: AtomicU32 = AtomicU32::new(0);
static HTTP_REQUESTS: AtomicU32 = AtomicU32::new(0);

/// Deterministic USB-NCM display labels returned to Core 0.
#[derive(Clone, Copy)]
pub struct NetBootInfo {
    pub ip_label: &'static str,
    pub live_ip_label: &'static str,
}

struct SharedMcuState {
    node: McuNode,
    engine: McuEngine,
    preview_r8: Vec<u8>,
    preview_w: u16,
    preview_h: u16,
    preview_seq: u64,
    preview_ts_ns: u64,
    pending_btc4: Option<(Btc4WireMeta, Vec<u8>)>,
    btc4_frames_ok: u32,
    btc4_crc_errors: u32,
}

struct LogRing {
    buf: [u8; LOG_RING_BYTES],
    head: usize,
    tail: usize,
}

impl LogRing {
    const fn new() -> Self {
        Self {
            buf: [0u8; LOG_RING_BYTES],
            head: 0,
            tail: 0,
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            let next = (self.head + 1) % LOG_RING_BYTES;
            if next == self.tail {
                // Overwrite oldest byte when console is disconnected so logging never blocks.
                self.tail = (self.tail + 1) % LOG_RING_BYTES;
            }
            self.buf[self.head] = b;
            self.head = next;
        }
    }

    fn pop_chunk(&mut self, dst: &mut [u8]) -> usize {
        let mut n = 0;
        while n < dst.len() && self.tail != self.head {
            dst[n] = self.buf[self.tail];
            self.tail = (self.tail + 1) % LOG_RING_BYTES;
            n += 1;
        }
        n
    }
}

static SHARED: Mutex<RefCell<Option<SharedMcuState>>> = Mutex::new(RefCell::new(None));
static LOG_RING: Mutex<RefCell<LogRing>> = Mutex::new(RefCell::new(LogRing::new()));

/// Appends one line (with `\r\n`) to the CDC-ACM log ring.
pub fn log_line(s: &str) {
    critical_section::with(|cs| {
        let mut ring = LOG_RING.borrow_ref_mut(cs);
        ring.push_bytes(s.as_bytes());
        ring.push_bytes(b"\r\n");
    });
}

/// Formats and appends one line (with `\r\n`) to the CDC-ACM log ring using a stack buffer.
pub fn log_fmt(args: core::fmt::Arguments<'_>) {
    struct StackBuf {
        buf: [u8; 320],
        len: usize,
    }
    impl core::fmt::Write for StackBuf {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let avail = self.buf.len().saturating_sub(self.len);
            let take = s.len().min(avail);
            self.buf[self.len..self.len + take].copy_from_slice(&s.as_bytes()[..take]);
            self.len += take;
            Ok(())
        }
    }
    let mut sb = StackBuf {
        buf: [0u8; 320],
        len: 0,
    };
    let _ = sb.write_fmt(args);
    critical_section::with(|cs| {
        let mut ring = LOG_RING.borrow_ref_mut(cs);
        ring.push_bytes(&sb.buf[..sb.len]);
        ring.push_bytes(b"\r\n");
    });
}

/// Clears `RTC_CNTL_OPTION1.FORCE_DOWNLOAD_BOOT` at normal firmware startup so subsequent
/// software resets never stick in ROM download mode.
pub fn clear_download_boot_flag() {
    LPWR::regs()
        .option1()
        .modify(|_, w| w.force_download_boot().clear_bit());
}

/// Forces a clean 60 ms USB SE0 disconnect (dropping D+ pull-up on both `USB_WRAP` and
/// `USB_DEVICE` so Linux `xhci_hcd` tears down `303a:4001`), hands the internal ESP32-S3 USB PHY
/// back to `USB_SERIAL_JTAG`, sets `RTC_CNTL_OPTION1.FORCE_DOWNLOAD_BOOT`, and triggers a software
/// reset so the chip re-enumerates cleanly as `303a:1001` ROM download mode with ZERO buttons.
pub fn reboot_to_rom_download() -> ! {
    // Enter a permanent critical section so Core 0/Core 1 cannot race register writes.
    let _token = unsafe { critical_section::acquire() };

    // 1. Force D+ / D- pull-ups OFF and pull-downs ON so Linux xhci_hcd sees a clean disconnect.
    USB_WRAP::regs().otg_conf().modify(|_, w| {
        w.pad_pull_override().set_bit();
        w.dp_pullup().clear_bit();
        w.dm_pullup().clear_bit();
        w.dp_pulldown().set_bit();
        w.dm_pulldown().set_bit();
        w.usb_pad_enable().clear_bit()
    });
    USB_DEVICE::regs().conf0().modify(|_, w| {
        w.pad_pull_override().set_bit();
        w.dp_pullup().clear_bit();
        w.dm_pullup().clear_bit();
        w.dp_pulldown().set_bit();
        w.dm_pulldown().set_bit();
        w.usb_pad_enable().clear_bit()
    });
    LPWR::regs().usb_conf().modify(|_, w| {
        w.sw_hw_usb_phy_sel().clear_bit();
        w.sw_usb_phy_sel().clear_bit();
        w.usb_pad_pull_override().set_bit();
        w.usb_dp_pullup().clear_bit();
        w.usb_dm_pullup().clear_bit();
        w.usb_dp_pulldown().set_bit();
        w.usb_dm_pulldown().set_bit()
    });

    // Hold SE0 disconnect for 60 ms so Linux xhci_hcd detaches `303a:4001` cleanly.
    esp_hal::rom::ets_delay_us(60_000);

    // 2. Release manual pull overrides and re-enable `USB_DEVICE` pad for ROM `303a:1001`.
    LPWR::regs().usb_conf().modify(|_, w| {
        w.usb_pad_pull_override().clear_bit();
        w.usb_dp_pulldown().clear_bit();
        w.usb_dm_pulldown().clear_bit()
    });
    USB_DEVICE::regs().conf0().modify(|_, w| {
        w.pad_pull_override().clear_bit();
        w.dp_pulldown().clear_bit();
        w.dm_pulldown().clear_bit();
        w.usb_pad_enable().set_bit()
    });

    // 3. Request ROM download boot (`RTC_CNTL_OPTION1.FORCE_DOWNLOAD_BOOT`) and reset SoC.
    LPWR::regs()
        .option1()
        .modify(|_, w| w.force_download_boot().set_bit());
    esp_hal::system::software_reset()
}

/// Returns `true` once the Linux host has brought up the USB CDC-NCM data interface.
#[inline]
pub fn is_link_up() -> bool {
    USB_LINK_UP.load(Ordering::Relaxed)
}

#[inline]
pub fn dhcp_leases() -> u32 {
    DHCP_LEASES.load(Ordering::Relaxed)
}

#[inline]
pub fn http_requests() -> u32 {
    HTTP_REQUESTS.load(Ordering::Relaxed)
}

/// Takes the newest live `BTC4` frame received over CDC-ACM (if any) into `dst_payload`.
/// Returns `(meta, frames_ok, crc_errors)`.
pub fn take_pending_btc4(dst_payload: &mut [u8]) -> Option<(Btc4WireMeta, u32, u32)> {
    critical_section::with(|cs| {
        let mut guard = SHARED.borrow_ref_mut(cs);
        let state = guard.as_mut()?;
        let (meta, data) = state.pending_btc4.take()?;
        let take = data.len().min(dst_payload.len());
        dst_payload[..take].copy_from_slice(&data[..take]);
        Some((meta, state.btc4_frames_ok, state.btc4_crc_errors))
    })
}

/// Publishes live telemetry, detections, and (when a preview client is connected) the latest `R8`
/// grayscale frame from bare-metal Core 0 into `SharedMcuState`.
#[allow(clippy::too_many_arguments)]
pub fn publish_telemetry_and_preview(
    metrics: SystemMetrics,
    frame_ts_ns: u64,
    latency: PipelineLatency,
    loop_latency: LoopLatency,
    dets: &[TagObservation],
    r8_frame: &[u8],
    frame_w: u16,
    frame_h: u16,
) {
    let want_preview = ACTIVE_PREVIEW_CLIENTS.load(Ordering::Relaxed) > 0;
    critical_section::with(|cs| {
        let mut guard = SHARED.borrow_ref_mut(cs);
        let Some(state) = guard.as_mut() else {
            return;
        };
        state.node.metrics = metrics;
        state.engine.set_loop_latency(loop_latency);
        let n = dets.len().min(MAX_DETECTIONS);
        state.engine.publish_tick(frame_ts_ns, latency, &dets[..n]);
        if want_preview && !r8_frame.is_empty() {
            let w = usize::from(frame_w);
            let h = usize::from(frame_h);
            state.preview_r8.clear();
            if w <= 320 && h <= 180 {
                state.preview_r8.extend_from_slice(r8_frame);
                state.preview_w = frame_w;
                state.preview_h = frame_h;
            } else {
                let step = (w.div_ceil(320)).max(h.div_ceil(180)).max(1);
                let pw = (w / step).min(320);
                let ph = (h / step).min(180);
                state.preview_r8.reserve(pw * ph);
                for py in 0..ph {
                    let row = &r8_frame[(py * step) * w..(py * step + 1) * w];
                    for px in 0..pw {
                        state.preview_r8.push(row[px * step]);
                    }
                }
                state.preview_w = pw as u16;
                state.preview_h = ph as u16;
            }
            state.preview_seq = state.preview_seq.wrapping_add(1);
            state.preview_ts_ns = frame_ts_ns;
        }
    });
}

fn format_upper_mac(mac: [u8; 6], out: &mut [u8; 17]) -> &str {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for (i, b) in mac.into_iter().enumerate() {
        let base = i * 3;
        out[base] = HEX[(b >> 4) as usize];
        out[base + 1] = HEX[(b & 0x0F) as usize];
        if i < 5 {
            out[base + 2] = b':';
        }
    }
    core::str::from_utf8(out).unwrap_or("00:00:00:00:00:00")
}

fn format_fixed_str<'a>(buf: &'a mut [u8; 24], args: core::fmt::Arguments<'_>) -> &'a str {
    struct Writer<'b> {
        buf: &'b mut [u8; 24],
        len: usize,
    }
    impl core::fmt::Write for Writer<'_> {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let avail = self.buf.len().saturating_sub(self.len);
            let take = s.len().min(avail);
            self.buf[self.len..self.len + take].copy_from_slice(&s.as_bytes()[..take]);
            self.len += take;
            Ok(())
        }
    }
    let mut w = Writer { buf, len: 0 };
    let _ = w.write_fmt(args);
    let len = w.len;
    core::str::from_utf8(&buf[..len]).unwrap_or("")
}

/// Initializes `SharedMcuState` from hardware eFuse MAC and launches the dedicated Core 1
/// (`APP_CPU`) `esp-rtos` + `embassy-usb` (`CDC-NCM` + `CDC-ACM`) + `embassy-net` + DHCPv4 +
/// `helios-mcu` HTTP/WS server.
///
/// Must be called from Core 0 (`PRO_CPU`) AFTER PSRAM heap initialization.
#[allow(clippy::too_many_arguments)]
pub fn start_usb_net_on_core1(
    cpu_ctrl: CPU_CTRL<'static>,
    from_cpu_intr1: FROM_CPU_INTR1<'static>,
    timg0: TIMG0<'static>,
    usb_fs: USB_FS<'static>,
    gpio20_dp: GPIO20<'static>,
    gpio19_dm: GPIO19<'static>,
    live_w: u16,
    live_h: u16,
) -> NetBootInfo {
    let efuse_mac: [u8; 6] = esp_hal::efuse::base_mac_address()
        .as_bytes()
        .try_into()
        .expect("6-byte eFuse MAC");
    let ident = UsbNcmIdentity::from_efuse_mac(efuse_mac);

    let serial_buf = SERIAL_BUF.take();
    let serial_str: &'static str = format_upper_mac(efuse_mac, serial_buf);

    let dev_ip = ident.device_ip.octets();
    let ip_label_buf = IP_LABEL_BUF.take();
    let ip_label: &'static str = format_fixed_str(
        ip_label_buf,
        format_args!("IP {}.{}.{}.{}", dev_ip[0], dev_ip[1], dev_ip[2], dev_ip[3]),
    );
    let live_label_buf = LIVE_LABEL_BUF.take();
    let live_ip_label: &'static str = format_fixed_str(
        live_label_buf,
        format_args!("P4 {}.{}.{}.{}", dev_ip[0], dev_ip[1], dev_ip[2], dev_ip[3]),
    );

    // Initialize shared HeliOS MCU node + engine before spawning Core 1.
    let mut hostname_buf = [0u8; 32];
    let hostname = ident
        .format_hostname("esp32-s3-147b", &mut hostname_buf)
        .unwrap_or("esp32-s3-147b");
    let mut node = McuNode::new(NodeIdentity::new(
        hostname,
        hostname,
        "Waveshare ESP32-S3-LCD-1.47B",
        serial_str,
        "xtensa-esp32s3",
    ));
    node.register_peripheral(McuPeripheral::new(
        "disp0",
        "ST7789T 172x320 40MHz SPI2",
        "lemnos-st7789",
        PeripheralKind::Display,
        true,
    ));
    node.register_peripheral(McuPeripheral::new(
        "imu0",
        "QMI8658 6-Axis IMU (I2C0)",
        "lemnos-qmi8658",
        PeripheralKind::Imu,
        true,
    ));
    node.register_peripheral(McuPeripheral::new(
        "led0",
        "WS2812B-0807 RGB LED (RMT GPIO38)",
        "lemnos-ws2812",
        PeripheralKind::IoExpander,
        true,
    ));
    node.register_peripheral(McuPeripheral::new(
        "usb0",
        "USB-OTG Composite CDC-NCM + CDC-ACM",
        "esp32s3-usb-ncm",
        PeripheralKind::NetworkPhy,
        true,
    ));
    node.push_log(
        0,
        "info",
        "helios-mcu",
        "ESP32-S3-LCD-1.47B USB-OTG CDC-NCM + bundled-ui-full online",
    );

    let mut engine = McuEngine::new(
        "capture_device_s3_147b_0",
        "ESP32-S3 1.47B Eidos 16h5 Feed",
        live_w,
        live_h,
        "mcu-apriltag-16h5",
        "AprilTag 16h5 (ESP32-S3)",
        "apriltag_16h5",
    );
    engine.mode_label = helios_mcu::json::FixedStr::from_str_trunc("R8-EIDOS");

    critical_section::with(|cs| {
        *SHARED.borrow_ref_mut(cs) = Some(SharedMcuState {
            node,
            engine,
            preview_r8: Vec::new(),
            preview_w: live_w,
            preview_h: live_h,
            preview_seq: 0,
            preview_ts_ns: 0,
            pending_btc4: None,
            btc4_frames_ok: 0,
            btc4_crc_errors: 0,
        });
    });

    log_fmt(format_args!(
        "USB-NCM identity: serial={} dev_ip={}.{}.{}.{}/{} host_ip={}.{}.{}.{} ui_bundle={} files ({} B)",
        serial_str,
        dev_ip[0],
        dev_ip[1],
        dev_ip[2],
        dev_ip[3],
        ident.prefix_len,
        ident.host_ip.octets()[0],
        ident.host_ip.octets()[1],
        ident.host_ip.octets()[2],
        ident.host_ip.octets()[3],
        BUNDLED_UI.len(),
        BUNDLED_UI_BYTES,
    ));

    let timg0_group = TimerGroup::new(timg0);

    esp_rtos::start_on_second_core_only(
        cpu_ctrl,
        from_cpu_intr1,
        timg0_group.timer0,
        CORE1_STACK.take(),
        move || {
            let exec = CORE1_EXECUTOR.init(esp_rtos::embassy::Executor::new());
            exec.run(move |spawner| {
                core1_init(spawner, usb_fs, gpio20_dp, gpio19_dm, ident, serial_str);
            });
        },
    );

    NetBootInfo {
        ip_label,
        live_ip_label,
    }
}

fn core1_init(
    spawner: Spawner,
    usb_fs: USB_FS<'static>,
    gpio20_dp: GPIO20<'static>,
    gpio19_dm: GPIO19<'static>,
    ident: UsbNcmIdentity,
    serial_str: &'static str,
) {
    let usb = Usb::new_fs(usb_fs, gpio20_dp, gpio19_dm);
    let ep_out_buf = EP_OUT_BUF.take();
    let driver = OtgDriver::new(usb, ep_out_buf, OtgConfig::default());

    let mut usb_cfg = UsbConfig::new(USB_VID, USB_PID);
    usb_cfg.manufacturer = Some("HeliOS Waveshare Lab");
    usb_cfg.product = Some("ESP32-S3-LCD-1.47B CDC-NCM+ACM");
    usb_cfg.serial_number = Some(serial_str);
    usb_cfg.max_power = 500;
    usb_cfg.max_packet_size_0 = USB_MAX_PACKET_SIZE as u8;
    usb_cfg.device_class = 0xEF;
    usb_cfg.device_sub_class = 0x02;
    usb_cfg.device_protocol = 0x01;
    usb_cfg.composite_with_iads = true;

    let mut builder = UsbBuilder::new(
        driver,
        usb_cfg,
        CONFIG_DESC.take(),
        BOS_DESC.take(),
        MSOS_DESC.take(),
        CONTROL_BUF.take(),
    );

    // Function 1: USB CDC-NCM Ethernet (reports `host_mac` to Linux host, uses `device_mac` locally).
    let ncm_class = CdcNcmClass::new(
        &mut builder,
        NCM_STATE.init(NcmState::new()),
        ident.host_mac.octets(),
        USB_MAX_PACKET_SIZE,
    );
    let (ncm_runner, net_device) = ncm_class.into_embassy_net_device::<NCM_MTU, 4, 4>(
        NCM_NET_STATE.take(),
        ident.device_mac.octets(),
    );

    // Function 2: USB CDC-ACM Serial (logs + live BTC4 RX + 1200-baud / `BOOT!` download recovery).
    let acm_class = CdcAcmClass::new(&mut builder, ACM_STATE.init(AcmState::new()), USB_MAX_PACKET_SIZE);
    let (acm_tx, acm_rx, acm_ctrl) = acm_class.split_with_control();

    let usb_device = builder.build();

    let dev_ip = ident.device_ip.octets();
    let net_cfg = NetConfig::ipv4_static(StaticConfigV4 {
        address: Ipv4Cidr::new(
            Ipv4Address::new(dev_ip[0], dev_ip[1], dev_ip[2], dev_ip[3]),
            ident.prefix_len,
        ),
        gateway: None,
        dns_servers: Default::default(),
    });
    let seed = u64::from_le_bytes([
        ident.device_mac.octets()[0],
        ident.device_mac.octets()[1],
        ident.device_mac.octets()[2],
        ident.device_mac.octets()[3],
        ident.device_mac.octets()[4],
        ident.device_mac.octets()[5],
        ident.subnet_octet,
        0xA5,
    ]);
    let (net_stack, net_runner) =
        embassy_net::new(net_device, net_cfg, NET_RESOURCES.take(), seed);

    spawner.spawn(usb_task(usb_device).unwrap());
    spawner.spawn(ncm_task(ncm_runner).unwrap());
    spawner.spawn(net_task(net_runner, net_stack).unwrap());
    spawner.spawn(dhcp_task(net_stack, ident).unwrap());
    spawner.spawn(acm_rx_task(acm_rx, acm_ctrl).unwrap());
    spawner.spawn(acm_tx_task(acm_tx).unwrap());

    for worker_id in 0..HTTP_WORKERS {
        spawner.spawn(http_task(worker_id, net_stack).unwrap());
    }
}

#[embassy_executor::task]
async fn usb_task(mut usb: UsbDevice<'static, OtgDriver<'static>>) -> ! {
    usb.run().await
}

#[embassy_executor::task]
async fn ncm_task(runner: NcmNetRunner<'static, OtgDriver<'static>, NCM_MTU>) -> ! {
    runner.run().await
}

#[embassy_executor::task]
async fn net_task(
    mut runner: NetRunner<'static, NcmNetDevice<'static, NCM_MTU>>,
    stack: NetStack<'static>,
) -> ! {
    let link_watch = async move {
        let mut last_up = false;
        loop {
            let up = stack.is_link_up();
            if up != last_up {
                USB_LINK_UP.store(up, Ordering::Relaxed);
                last_up = up;
                log_line(if up {
                    "USB-NCM link UP (DHCPv4 + HTTP :80 ready)"
                } else {
                    "USB-NCM link DOWN"
                });
            }
            Timer::after_millis(250).await;
        }
    };
    match select(runner.run(), link_watch).await {
        Either::First(never) => never,
        Either::Second(never) => never,
    }
}

/// Zero-`sudo` `#![no_std]` RFC 2131 DHCPv4 server (UDP `67 -> 68`).
///
/// Offers/ACKs `ident.host_ip` (`10.42.<octet>.2/30`) with Server ID `ident.device_ip`
/// (`10.42.<octet>.1`) and intentionally omits Option 3 (Router) and Option 6 (DNS) so Linux
/// NetworkManager configures the USB NIC without altering the host's default route or DNS.
#[embassy_executor::task]
async fn dhcp_task(stack: NetStack<'static>, ident: UsbNcmIdentity) -> ! {
    let mut rx_meta = [PacketMetadata::EMPTY; 4];
    let mut tx_meta = [PacketMetadata::EMPTY; 4];
    let mut rx_buf = [0u8; 1024];
    let mut tx_buf = [0u8; 1024];
    let mut pkt = [0u8; 576];
    let mut reply = [0u8; 300];

    let mut socket = UdpSocket::new(stack, &mut rx_meta, &mut rx_buf, &mut tx_meta, &mut tx_buf);
    socket.bind(67).expect("DHCP UDP :67 bind failed");

    let dev_ip = ident.device_ip.octets();
    let host_ip = ident.host_ip.octets();
    let bcast_ip = [dev_ip[0], dev_ip[1], dev_ip[2], 3]; // /30 broadcast: 10.42.<octet>.3

    loop {
        let Ok((n, _meta)) = socket.recv_from(&mut pkt).await else {
            continue;
        };
        if n < 240 || pkt[0] != 1 || pkt[1] != 1 || pkt[2] != 6 {
            continue;
        }
        if pkt[236..240] != [99, 130, 83, 99] {
            continue;
        }

        // Parse Option 53 (DHCP Message Type).
        let mut msg_type: u8 = 0;
        let mut i = 240usize;
        while i < n {
            let opt = pkt[i];
            if opt == 255 {
                break;
            }
            if opt == 0 {
                i += 1;
                continue;
            }
            if i + 1 >= n {
                break;
            }
            let len = usize::from(pkt[i + 1]);
            if i + 2 + len > n {
                break;
            }
            if opt == 53 && len == 1 {
                msg_type = pkt[i + 2];
            }
            i += 2 + len;
        }

        let reply_type = match msg_type {
            1 => 2u8, // DHCPDISCOVER -> DHCPOFFER
            3 => 5u8, // DHCPREQUEST  -> DHCPACK
            _ => continue,
        };

        reply.fill(0);
        reply[0] = 2; // BOOTREPLY
        reply[1] = 1; // Ethernet
        reply[2] = 6; // HLEN
        reply[4..8].copy_from_slice(&pkt[4..8]); // XID
        reply[10..12].copy_from_slice(&[0x80, 0x00]); // Broadcast flag
        reply[16..20].copy_from_slice(&host_ip); // YIADDR = 10.42.<octet>.2
        reply[20..24].copy_from_slice(&dev_ip); // SIADDR = 10.42.<octet>.1
        reply[28..44].copy_from_slice(&pkt[28..44]); // CHADDR
        reply[236..240].copy_from_slice(&[99, 130, 83, 99]); // Magic cookie

        let mut p = 240usize;
        // Option 53: DHCP Message Type (OFFER or ACK)
        reply[p..p + 3].copy_from_slice(&[53, 1, reply_type]);
        p += 3;
        // Option 54: Server Identifier (10.42.<octet>.1)
        reply[p..p + 6].copy_from_slice(&[54, 4, dev_ip[0], dev_ip[1], dev_ip[2], dev_ip[3]]);
        p += 6;
        // Option 1: Subnet Mask (/30 = 255.255.255.252)
        reply[p..p + 6].copy_from_slice(&[1, 4, 255, 255, 255, 252]);
        p += 6;
        // Option 28: Broadcast Address (10.42.<octet>.3)
        reply[p..p + 6].copy_from_slice(&[28, 4, bcast_ip[0], bcast_ip[1], bcast_ip[2], bcast_ip[3]]);
        p += 6;
        // Option 51: IP Address Lease Time (3600 s = 0x00000E10)
        reply[p..p + 6].copy_from_slice(&[51, 4, 0x00, 0x00, 0x0E, 0x10]);
        p += 6;
        // Option 255: End (NO Option 3 Router, NO Option 6 DNS!)
        reply[p] = 255;
        p += 1;

        let _ = socket
            .send_to(&reply[..p], (Ipv4Address::BROADCAST, 68))
            .await;

        if reply_type == 5 {
            let leases = DHCP_LEASES.fetch_add(1, Ordering::Relaxed) + 1;
            log_fmt(format_args!(
                "DHCPv4 ACK #{}: leased {}.{}.{}.{}/30 to host (server {}.{}.{}.{})",
                leases,
                host_ip[0],
                host_ip[1],
                host_ip[2],
                host_ip[3],
                dev_ip[0],
                dev_ip[1],
                dev_ip[2],
                dev_ip[3],
            ));
        }
    }
}

struct PreviewClientGuard {
    active: bool,
}

impl PreviewClientGuard {
    fn new() -> Self {
        Self { active: false }
    }

    fn activate(&mut self) {
        if !self.active {
            ACTIVE_PREVIEW_CLIENTS.fetch_add(1, Ordering::Relaxed);
            self.active = true;
        }
    }
}

impl Drop for PreviewClientGuard {
    fn drop(&mut self) {
        if self.active {
            ACTIVE_PREVIEW_CLIENTS.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

async fn write_all_tcp(socket: &mut TcpSocket<'_>, mut data: &[u8]) -> Result<(), ()> {
    while !data.is_empty() {
        match socket.write(data).await {
            Ok(0) => return Err(()),
            Ok(n) => data = &data[n..],
            Err(_) => return Err(()),
        }
    }
    Ok(())
}

#[embassy_executor::task(pool_size = HTTP_WORKERS)]
async fn http_task(_worker_id: usize, stack: NetStack<'static>) -> ! {
    // Heap-backed per-worker buffers (spills cleanly into 4 MiB OPI PSRAM heap so 10 workers use
    // almost zero Internal SRAM).
    let mut tcp_rx = vec![0u8; 2048];
    let mut tcp_tx = vec![0u8; 4096];
    let mut scratch = vec![0u8; 12 * 1024];
    let mut out_buf: Vec<u8> = Vec::with_capacity(4096);
    let mut read_buf = vec![0u8; 1024];
    let mut conn = Box::new(TcpHttpConn::<2048>::new());

    loop {
        let mut socket = TcpSocket::new(stack, &mut tcp_rx, &mut tcp_tx);
        socket.set_timeout(Some(Duration::from_secs(12)));
        socket.set_keep_alive(Some(Duration::from_secs(5)));

        if socket.accept(80).await.is_err() {
            continue;
        }

        conn.reset();
        let mut preview_guard = PreviewClientGuard::new();
        let mut last_preview_seq: u64 = 0;
        let mut r8_local: Vec<u8> = Vec::new();
        let mut jpeg_buf: Vec<u8> = Vec::new();

        // Phase 1: HTTP/1.1 request accumulation and dispatch (or upgrade to WS/SSE/MJPEG).
        loop {
            match socket.read(&mut read_buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    out_buf.clear();
                    let mode = critical_section::with(|cs| {
                        let mut guard = SHARED.borrow_ref_mut(cs);
                        let Some(state) = guard.as_mut() else {
                            return TcpConnMode::Closed;
                        };
                        conn.feed_rx(
                            &read_buf[..n],
                            &state.node,
                            &mut state.engine,
                            BUNDLED_UI,
                            &mut scratch,
                            &mut |chunk| out_buf.extend_from_slice(chunk),
                        )
                    });
                    if !out_buf.is_empty() {
                        HTTP_REQUESTS.fetch_add(1, Ordering::Relaxed);
                        if write_all_tcp(&mut socket, &out_buf).await.is_err() {
                            break;
                        }
                        if out_buf.capacity() > 16 * 1024 {
                            out_buf.clear();
                            out_buf.shrink_to(4096);
                        }
                    }
                    if mode == TcpConnMode::Closed {
                        let _ = socket.flush().await;
                        break;
                    }
                    if conn.is_streaming() {
                        if matches!(mode, TcpConnMode::WsPreview | TcpConnMode::Mjpeg) {
                            preview_guard.activate();
                        }
                        break;
                    }
                }
            }
        }

        // Phase 2: Streaming mode (`/v1/live/ws`, `/v1/events`, MJPEG, or `SPV1` preview WS).
        if conn.is_streaming() {
            let tick_ms = match conn.mode() {
                TcpConnMode::WsLive => 100,
                TcpConnMode::WsPreview | TcpConnMode::Mjpeg => 80,
                TcpConnMode::Sse => 500,
                _ => 200,
            };

            loop {
                match select(socket.read(&mut read_buf), Timer::after_millis(tick_ms)).await {
                    Either::First(Ok(0)) | Either::First(Err(_)) => break,
                    Either::First(Ok(n)) => {
                        out_buf.clear();
                        let mode = critical_section::with(|cs| {
                            let mut guard = SHARED.borrow_ref_mut(cs);
                            let Some(state) = guard.as_mut() else {
                                return TcpConnMode::Closed;
                            };
                            conn.feed_rx(
                                &read_buf[..n],
                                &state.node,
                                &mut state.engine,
                                BUNDLED_UI,
                                &mut scratch,
                                &mut |chunk| out_buf.extend_from_slice(chunk),
                            )
                        });
                        if !out_buf.is_empty() && write_all_tcp(&mut socket, &out_buf).await.is_err()
                        {
                            break;
                        }
                        if mode == TcpConnMode::Closed {
                            let _ = socket.flush().await;
                            break;
                        }
                    }
                    Either::Second(()) => {
                        out_buf.clear();
                        match conn.mode() {
                            TcpConnMode::WsLive | TcpConnMode::Sse => {
                                critical_section::with(|cs| {
                                    let guard = SHARED.borrow_ref(cs);
                                    if let Some(state) = guard.as_ref() {
                                        conn.push_live_tick(&state.engine, &mut scratch, &mut |c| {
                                            out_buf.extend_from_slice(c);
                                        });
                                    }
                                });
                            }
                            TcpConnMode::WsPreview | TcpConnMode::Mjpeg => {
                                let frame_meta = critical_section::with(|cs| {
                                    let guard = SHARED.borrow_ref(cs);
                                    let state = guard.as_ref()?;
                                    if state.preview_seq == last_preview_seq
                                        || state.preview_r8.is_empty()
                                    {
                                        return None;
                                    }
                                    r8_local.clear();
                                    r8_local.extend_from_slice(&state.preview_r8);
                                    Some((
                                        state.preview_seq,
                                        state.preview_ts_ns,
                                        state.preview_w,
                                        state.preview_h,
                                    ))
                                });
                                if let Some((seq, ts_ns, w, h)) = frame_meta {
                                    last_preview_seq = seq;
                                    if jpeg_buf.is_empty() {
                                        jpeg_buf.resize(16 * 1024, 0);
                                    }
                                    if let Some(jlen) = r8_to_jpeg(
                                        &r8_local,
                                        usize::from(w),
                                        usize::from(h),
                                        usize::from(w),
                                        60,
                                        &mut jpeg_buf,
                                    ) {
                                        conn.push_preview_jpeg(
                                            seq,
                                            ts_ns,
                                            w,
                                            h,
                                            &jpeg_buf[..jlen],
                                            &mut scratch,
                                            &mut |c| out_buf.extend_from_slice(c),
                                        );
                                    }
                                }
                            }
                            _ => break,
                        }
                        if !out_buf.is_empty() && write_all_tcp(&mut socket, &out_buf).await.is_err()
                        {
                            break;
                        }
                    }
                }
            }
        }

        socket.close();
        if embassy_time::with_timeout(Duration::from_millis(250), socket.flush())
            .await
            .is_err()
        {
            socket.abort();
        }
    }
}

/// CDC-ACM RX + Line-Coding Monitor:
/// - `1200`-baud `SET_LINE_CODING` OR `b"BOOT!"` -> immediate zero-button ROM download reboot!
/// - Live `BTC4` camera frames from `usb-camera-relay.py` -> staged into `SHARED.pending_btc4`.
#[embassy_executor::task]
async fn acm_rx_task(
    mut rx: AcmReceiver<'static, OtgDriver<'static>>,
    ctrl: AcmControlChanged<'static>,
) -> ! {
    let mut pkt = [0u8; 64];
    let mut btc4_rx = UsbBtc4Receiver::new();
    let mut payload_buf = vec![0u8; MAX_BTC4_PAYLOAD];
    let mut boot_win = [0u8; 5];

    loop {
        rx.wait_connection().await;
        loop {
            match select(rx.read_packet(&mut pkt), ctrl.control_changed()).await {
                Either::Second(()) => {
                    if rx.line_coding().data_rate() == 1200 {
                        reboot_to_rom_download();
                    }
                }
                Either::First(Err(_)) => break,
                Either::First(Ok(n)) => {
                    for &b in &pkt[..n] {
                        boot_win.copy_within(1..5, 0);
                        boot_win[4] = b;
                        if &boot_win == b"BOOT!" {
                            reboot_to_rom_download();
                        }
                        if let Some(meta) = btc4_rx.push_byte(b, &mut payload_buf) {
                            let ok = btc4_rx.frames_ok;
                            let errs = btc4_rx.crc_errors;
                            let frame_bytes = payload_buf[..meta.payload_len].to_vec();
                            critical_section::with(|cs| {
                                if let Some(state) = SHARED.borrow_ref_mut(cs).as_mut() {
                                    state.pending_btc4 = Some((meta, frame_bytes));
                                    state.btc4_frames_ok = ok;
                                    state.btc4_crc_errors = errs;
                                }
                            });
                        }
                    }
                }
            }
        }
    }
}

/// CDC-ACM TX: drains the `LOG_RING` to the host serial port when DTR is asserted.
#[embassy_executor::task]
async fn acm_tx_task(mut tx: AcmSender<'static, OtgDriver<'static>>) -> ! {
    let mut chunk = [0u8; 64];
    loop {
        tx.wait_connection().await;
        loop {
            if !tx.dtr() {
                Timer::after_millis(50).await;
                continue;
            }
            let n = critical_section::with(|cs| LOG_RING.borrow_ref_mut(cs).pop_chunk(&mut chunk));
            if n == 0 {
                Timer::after_millis(20).await;
                continue;
            }
            if tx.write_packet(&chunk[..n]).await.is_err() {
                break;
            }
            if n == 64 && tx.write_packet(&[]).await.is_err() {
                break;
            }
        }
    }
}
