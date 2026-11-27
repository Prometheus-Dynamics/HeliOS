//! `#![no_std]` HeliOS MCU node state: the MCU counterpart to `orion-node` + `lemnosd`
//! device inventory + host telemetry + structured log ring.

use crate::json::FixedStr;

/// Maximum MCU peripherals tracked in a fixed-capacity node registry.
pub const MAX_PERIPHERALS: usize = 12;
/// Maximum structured log entries kept in the zero-alloc ring buffer.
pub const MAX_LOGS: usize = 32;

/// Peripheral class exposed by the `#![no_std]` Lemnos MCU inventory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeripheralKind {
    Camera,
    Imu,
    Display,
    Touch,
    TempSensor,
    NetworkPhy,
    IoExpander,
}

impl PeripheralKind {
    #[inline]
    pub const fn resource_type(self) -> &'static str {
        match self {
            Self::Camera => "camera.device",
            Self::Imu => "lemnos.imu",
            Self::Display => "lemnos.display",
            Self::Touch => "lemnos.touch",
            Self::TempSensor => "lemnos.temp",
            Self::NetworkPhy => "lemnos.network",
            Self::IoExpander => "lemnos.gpio",
        }
    }

    #[inline]
    pub const fn label_kind(self) -> &'static str {
        match self {
            Self::Camera => "capture_device",
            Self::Imu => "imu",
            Self::Display => "display",
            Self::Touch => "touch",
            Self::TempSensor => "temp_sensor",
            Self::NetworkPhy => "network_phy",
            Self::IoExpander => "io_expander",
        }
    }
}

/// One hardware peripheral registered with the MCU node (Lemnos MCU driver entry).
#[derive(Clone, Copy, Debug)]
pub struct McuPeripheral {
    pub id: FixedStr<40>,
    pub name: FixedStr<40>,
    pub driver: FixedStr<24>,
    pub kind: PeripheralKind,
    pub healthy: bool,
}

impl McuPeripheral {
    pub fn new(id: &str, name: &str, driver: &str, kind: PeripheralKind, healthy: bool) -> Self {
        Self { id: FixedStr::from_str_trunc(id), name: FixedStr::from_str_trunc(name), driver: FixedStr::from_str_trunc(driver), kind, healthy }
    }
}

/// One MCU log entry for `/v1/logs`.
#[derive(Clone, Copy, Debug)]
pub struct McuLogEntry {
    pub at_ms: u64,
    pub level: &'static str,
    pub unit: &'static str,
    pub message: FixedStr<96>,
}

/// Live MCU system telemetry snapshot (strictly zero-float fixed-point).
#[derive(Clone, Copy, Debug)]
pub struct SystemMetrics {
    pub at_ms: u64,
    pub uptime_s: u32,
    /// Per-core CPU utilization in permille (`0..=1000`, e.g. `750` = `75.0%`).
    pub core_permille: [u16; 2],
    pub core_count: u8,
    pub sram_total_bytes: u32,
    pub sram_used_bytes: u32,
    pub psram_total_bytes: u32,
    pub psram_used_bytes: u32,
    /// Die temperature in tenths of °C (e.g. `670` = `67.0 °C`), or `None`.
    pub temp_c_x10: Option<i16>,
    pub orion_peers_ready: u16,
    pub orion_revision: u32,
}

impl Default for SystemMetrics {
    fn default() -> Self {
        Self {
            at_ms: 0,
            uptime_s: 0,
            core_permille: [0, 0],
            core_count: 1,
            sram_total_bytes: 512 * 1024,
            sram_used_bytes: 0,
            psram_total_bytes: 0,
            psram_used_bytes: 0,
            temp_c_x10: None,
            orion_peers_ready: 0,
            orion_revision: 1,
        }
    }
}

/// Static + live node metadata for a `#![no_std]` HeliOS MCU node.
#[derive(Clone, Copy, Debug)]
pub struct NodeIdentity {
    pub node_id: FixedStr<32>,
    pub hostname: FixedStr<32>,
    pub model: FixedStr<32>,
    pub serial: FixedStr<32>,
    pub architecture: FixedStr<24>,
    pub firmware_version: FixedStr<24>,
}

impl NodeIdentity {
    pub fn new(node_id: &str, hostname: &str, model: &str, serial: &str, architecture: &str) -> Self {
        Self {
            node_id: FixedStr::from_str_trunc(node_id),
            hostname: FixedStr::from_str_trunc(hostname),
            model: FixedStr::from_str_trunc(model),
            serial: FixedStr::from_str_trunc(serial),
            architecture: FixedStr::from_str_trunc(architecture),
            firmware_version: FixedStr::from_str_trunc("1.0.1-mcu"),
        }
    }
}

/// `#![no_std]` HeliOS MCU node state (`orion-node` + `lemnosd` MCU counterpart).
pub struct McuNode {
    pub identity: NodeIdentity,
    pub metrics: SystemMetrics,
    peripherals: [Option<McuPeripheral>; MAX_PERIPHERALS],
    peripheral_count: usize,
    logs: [Option<McuLogEntry>; MAX_LOGS],
    log_head: usize,
    log_count: usize,
}

impl McuNode {
    pub fn new(identity: NodeIdentity) -> Self {
        Self { identity, metrics: SystemMetrics::default(), peripherals: [None; MAX_PERIPHERALS], peripheral_count: 0, logs: [None; MAX_LOGS], log_head: 0, log_count: 0 }
    }

    /// Registers a Lemnos MCU peripheral; returns `false` if the fixed table is full.
    pub fn register_peripheral(&mut self, p: McuPeripheral) -> bool {
        if self.peripheral_count >= MAX_PERIPHERALS {
            return false;
        }
        self.peripherals[self.peripheral_count] = Some(p);
        self.peripheral_count += 1;
        true
    }

    pub fn peripherals(&self) -> impl Iterator<Item = &McuPeripheral> {
        self.peripherals[..self.peripheral_count].iter().flatten()
    }

    pub fn push_log(&mut self, at_ms: u64, level: &'static str, unit: &'static str, msg: &str) {
        self.logs[self.log_head] = Some(McuLogEntry { at_ms, level, unit, message: FixedStr::from_str_trunc(msg) });
        self.log_head = (self.log_head + 1) % MAX_LOGS;
        if self.log_count < MAX_LOGS {
            self.log_count += 1;
        }
    }

    /// Iterates retained logs in oldest-to-newest order.
    pub fn logs_ordered(&self, mut f: impl FnMut(&McuLogEntry)) {
        if self.log_count == 0 {
            return;
        }
        let start = if self.log_count < MAX_LOGS { 0 } else { self.log_head };
        for i in 0..self.log_count {
            let idx = (start + i) % MAX_LOGS;
            if let Some(entry) = &self.logs[idx] {
                f(entry);
            }
        }
    }
}
