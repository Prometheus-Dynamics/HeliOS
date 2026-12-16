//! Clock agreement between this board and a peer: several methods, one estimate.
//!
//! Each method measures the peer's clock against this board's CLOCK_MONOTONIC and says how sure it is:
//! PTP over Ethernet, Orion's clock exchange (`orion.peers.clock`), and the two motion methods Eidos estimates
//! (the boards' gyro series, and each camera's own rotation). One filter keeps the offset and the drift between
//! the two clocks, takes every method's measurement weighted by its own sigma, refuses a measurement that
//! disagrees with the rest by more than [`GATE_SIGMAS`], and says which method it leans on.
//! `docs/two-board-sync.md` has the methods and their figures.
//!
//! Offsets follow Orion: `offset_ns` is this board's clock less the peer's, so a peer time plus the offset is a
//! time on this board.

use std::collections::BTreeMap;

/// A measurement further from the estimate than this many of its combined sigmas is refused.
pub(crate) const GATE_SIGMAS: f64 = 4.0;
/// After this many refusals in a row, with nothing accepted between, the clocks are taken to have stepped (a peer
/// restarted, or a clock was set) and the filter starts again from the newest measurement.
pub(crate) const STEP_AFTER: u32 = 5;
/// A method counts as in use while it has had a measurement accepted within this long.
pub(crate) const IN_USE_NS: i64 = 5_000_000_000;
/// How much the drift between two crystal clocks wanders: (ns/s)² per second. Two board crystals of a few ppm
/// that warm up over minutes move their difference well under 1 ppb a second.
const DRIFT_WALK: f64 = 1.0;
/// Clock noise that no drift model covers: ns² per second.
const OFFSET_WALK: f64 = 1.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "PTP and Eidos's motion estimators feed these next (docs/two-board-sync.md)"
    )
)]
pub(crate) enum Method {
    /// PTP over Ethernet with hardware timestamps.
    Ptp,
    /// Orion's least-delay clock exchange over the link the boards share.
    OrionExchange,
    /// Cross-correlation of the two boards' gyro series.
    Gyro,
    /// Cross-correlation of the two cameras' own rotation rates.
    Visual,
}

/// One method's measurement of the peer's clock.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Measurement {
    pub(crate) method: Method,
    /// This board's CLOCK_MONOTONIC when the offset held.
    pub(crate) at_ns: i64,
    /// This board's clock less the peer's.
    pub(crate) offset_ns: i64,
    /// The method's own one-sigma error.
    pub(crate) sigma_ns: f64,
    /// The drift, when the method measures it: parts per billion (this board's clock gains on the peer's), and its
    /// sigma.
    pub(crate) drift_ppb: Option<(f64, f64)>,
}

/// What a measurement did to the estimate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Accepted,
    Refused,
    /// Refused too often in a row: the filter started again from this measurement.
    Restarted,
}

/// The offset at a time, as the filter has it.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub(crate) struct Estimate {
    pub(crate) at_ns: i64,
    pub(crate) offset_ns: i64,
    pub(crate) sigma_ns: f64,
    pub(crate) drift_ppb: f64,
    pub(crate) drift_sigma_ppb: f64,
    /// The method with the most weight among those accepted within [`IN_USE_NS`]; none when no method is.
    pub(crate) using: Option<Method>,
}

#[derive(Clone, Copy, Debug, Default)]
struct MethodState {
    last_accepted_ns: Option<i64>,
    sigma_ns: f64,
    refused: u64,
    accepted: u64,
}

/// Offset in ns (relative to `base_ns`) and drift in ns per s (which is ppb), with their covariance.
#[derive(Clone, Copy, Debug)]
struct Filter {
    at_ns: i64,
    base_ns: i64,
    offset: f64,
    drift: f64,
    p: [[f64; 2]; 2],
}

impl Filter {
    fn start(m: &Measurement) -> Self {
        let (drift, drift_var) = m.drift_ppb.map_or((0.0, 1.0e10), |(d, s)| (d, s * s));
        Self {
            at_ns: m.at_ns,
            base_ns: m.offset_ns,
            offset: 0.0,
            drift,
            p: [[m.sigma_ns.powi(2), 0.0], [0.0, drift_var]],
        }
    }

    /// Moves the filter forward to `at_ns`; an earlier time leaves it where it is.
    fn advance(&mut self, at_ns: i64) {
        let dt = (at_ns - self.at_ns) as f64 / 1.0e9;
        if dt <= 0.0 {
            return;
        }
        self.offset += self.drift * dt;
        let [[p00, p01], [p10, p11]] = self.p;
        let p00 = p00 + dt * (p01 + p10) + dt * dt * p11;
        let p01 = p01 + dt * p11;
        let q = DRIFT_WALK;
        self.p = [
            [
                p00 + q * dt.powi(3) / 3.0 + OFFSET_WALK * dt,
                p01 + q * dt * dt / 2.0,
            ],
            [p01 + q * dt * dt / 2.0, p11 + q * dt],
        ];
        self.at_ns = at_ns;
    }

    fn offset_at(&self, at_ns: i64) -> (f64, f64) {
        let dt = (at_ns - self.at_ns) as f64 / 1.0e9;
        let [[p00, p01], [_, p11]] = self.p;
        (
            self.offset + self.drift * dt,
            (p00 + 2.0 * dt * p01 + dt * dt * p11).max(0.0),
        )
    }

    /// A scalar update: `h` picks the state (0 offset, 1 drift), `z` and `r` the measurement and its variance.
    fn update(&mut self, h: usize, z: f64, r: f64) {
        let x = if h == 0 { self.offset } else { self.drift };
        let s = self.p[h][h] + r;
        let k = [self.p[0][h] / s, self.p[1][h] / s];
        let y = z - x;
        self.offset += k[0] * y;
        self.drift += k[1] * y;
        let ph = [self.p[h][0], self.p[h][1]];
        for (i, ki) in k.iter().enumerate() {
            for (j, phj) in ph.iter().enumerate() {
                self.p[i][j] -= ki * phj;
            }
        }
    }
}

/// The clock agreement with one peer.
#[derive(Debug, Default)]
pub(crate) struct ClockSync {
    filter: Option<Filter>,
    methods: BTreeMap<Method, MethodState>,
    refused_in_a_row: u32,
}

impl ClockSync {
    pub(crate) fn add(&mut self, m: &Measurement) -> Outcome {
        if !(m.sigma_ns.is_finite() && m.sigma_ns > 0.0) {
            self.methods.entry(m.method).or_default().refused += 1;
            return Outcome::Refused;
        }
        let Some(filter) = self.filter.as_mut() else {
            self.restart(m);
            return Outcome::Accepted;
        };
        filter.advance(m.at_ns);
        // A measurement older than the filter is carried to the filter's time along the drift; the drift's own
        // uncertainty over that gap joins its variance.
        let gap = (filter.at_ns - m.at_ns) as f64 / 1.0e9;
        let z = (m.offset_ns - filter.base_ns) as f64 + filter.drift * gap;
        let r = m.sigma_ns.powi(2) + filter.p[1][1] * gap * gap;
        let y = z - filter.offset;
        if y * y > GATE_SIGMAS * GATE_SIGMAS * (filter.p[0][0] + r) {
            self.refused_in_a_row += 1;
            self.methods.entry(m.method).or_default().refused += 1;
            if self.refused_in_a_row >= STEP_AFTER {
                self.restart(m);
                return Outcome::Restarted;
            }
            return Outcome::Refused;
        }
        filter.update(0, z, r);
        if let Some((drift_ppb, sigma_ppb)) = m.drift_ppb {
            filter.update(1, drift_ppb, sigma_ppb * sigma_ppb);
        }
        self.refused_in_a_row = 0;
        let state = self.methods.entry(m.method).or_default();
        state.last_accepted_ns = Some(state.last_accepted_ns.map_or(m.at_ns, |t| t.max(m.at_ns)));
        state.sigma_ns = m.sigma_ns;
        state.accepted += 1;
        Outcome::Accepted
    }

    fn restart(&mut self, m: &Measurement) {
        self.filter = Some(Filter::start(m));
        self.refused_in_a_row = 0;
        for state in self.methods.values_mut() {
            state.last_accepted_ns = None;
        }
        let state = self.methods.entry(m.method).or_default();
        state.last_accepted_ns = Some(m.at_ns);
        state.sigma_ns = m.sigma_ns;
        state.accepted += 1;
    }

    /// The offset at `at_ns` on this board's clock; none before the first measurement.
    pub(crate) fn estimate(&self, at_ns: i64) -> Option<Estimate> {
        let filter = self.filter.as_ref()?;
        let (offset, var) = filter.offset_at(at_ns);
        let using = self
            .methods
            .iter()
            .filter(|(_, s)| s.last_accepted_ns.is_some_and(|t| at_ns - t <= IN_USE_NS))
            .min_by(|a, b| a.1.sigma_ns.total_cmp(&b.1.sigma_ns))
            .map(|(m, _)| *m);
        Some(Estimate {
            at_ns,
            offset_ns: filter.base_ns + offset.round() as i64,
            sigma_ns: var.sqrt(),
            drift_ppb: filter.drift,
            drift_sigma_ppb: filter.p[1][1].sqrt(),
            using,
        })
    }

    /// Each method's counts: accepted and refused.
    pub(crate) fn counts(&self) -> impl Iterator<Item = (Method, u64, u64)> + '_ {
        self.methods
            .iter()
            .map(|(m, s)| (*m, s.accepted, s.refused))
    }
}

/// The topic Orion publishes each comparison of this board's clock with a peer's on (Orion's
/// `orion_topic_peers::CLOCK_TOPIC`): `node`, `offset_ns`, `delay_ns`, `spread_ns` and `probes`, one sample time.
pub(crate) const ORION_CLOCK_TOPIC: &str = "orion.peers.clock";

/// Gathers the fields of `orion.peers.clock` into one measurement per comparison. The fields of one comparison share
/// a sample time; a comparison is complete at its last field (`probes`) or when the next one's time begins.
#[derive(Debug, Default)]
pub(crate) struct OrionClockTopic {
    at_ns: i64,
    node: Option<String>,
    offset_ns: Option<i64>,
    delay_ns: Option<i64>,
    probes: Option<i64>,
}

impl OrionClockTopic {
    /// One field's sample: its declared name, its time on this board's clock and its payload (text as UTF-8, a number
    /// as 8 little-endian bytes, as Orion encodes them). The comparison it completes, if it does.
    pub(crate) fn feed(
        &mut self,
        field: &str,
        at_ns: i64,
        payload: &[u8],
    ) -> Option<(String, Measurement)> {
        let mut done = None;
        if at_ns != self.at_ns {
            done = self.take();
            self.at_ns = at_ns;
        }
        let int = || payload.try_into().ok().map(i64::from_le_bytes);
        match field {
            "node" => self.node = std::str::from_utf8(payload).ok().map(str::to_owned),
            "offset_ns" => self.offset_ns = int(),
            "delay_ns" => self.delay_ns = int(),
            "probes" => {
                self.probes = int();
                return self.take().or(done);
            }
            _ => {}
        }
        done
    }

    /// The comparison gathered so far, when it is whole and usable: answered probes and a delay. Its offset is
    /// wrong by at most half the kept probe's delay, which is taken as its sigma.
    fn take(&mut self) -> Option<(String, Measurement)> {
        let at_ns = self.at_ns;
        let (node, offset_ns, delay_ns, probes) = (
            self.node.take()?,
            self.offset_ns.take()?,
            self.delay_ns.take()?,
            self.probes.take()?,
        );
        (probes > 0 && delay_ns > 0 && !node.is_empty()).then(|| {
            let m = Measurement {
                method: Method::OrionExchange,
                at_ns,
                offset_ns,
                sigma_ns: delay_ns as f64 / 2.0,
                drift_ppb: None,
            };
            (node, m)
        })
    }
}

/// The clock agreement with every peer this board hears, by node name.
#[derive(Debug, Default)]
pub(crate) struct Peers {
    peers: BTreeMap<String, (ClockSync, i64)>,
}

impl Peers {
    pub(crate) fn add(&mut self, node: &str, m: &Measurement) -> Outcome {
        let (sync, newest) = self
            .peers
            .entry(node.to_owned())
            .or_insert_with(|| (ClockSync::default(), m.at_ns));
        *newest = (*newest).max(m.at_ns);
        sync.add(m)
    }

    /// `board.clock.peers`: each peer's estimate at its newest measurement.
    pub(crate) fn answer(&self) -> serde_json::Value {
        let list: Vec<_> = self
            .peers
            .iter()
            .filter_map(|(node, (sync, newest))| {
                let e = sync.estimate(*newest)?;
                let methods: Vec<_> = sync
                    .counts()
                    .map(|(m, accepted, refused)| serde_json::json!({ "method": m, "accepted": accepted, "refused": refused }))
                    .collect();
                Some(serde_json::json!({
                    "node": node,
                    "at_ns": e.at_ns.max(0),
                    "offset_ns": e.offset_ns,
                    "sigma_ns": e.sigma_ns,
                    "drift_ppb": e.drift_ppb,
                    "drift_sigma_ppb": e.drift_sigma_ppb,
                    "using": e.using,
                    "methods": methods,
                }))
            })
            .collect();
        serde_json::Value::Array(list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixed sequence of normal deviates (splitmix64 and Box-Muller), so every run is the same.
    struct Noise(u64);
    impl Noise {
        fn uniform(&mut self) -> f64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
        }
        fn normal(&mut self) -> f64 {
            let (u, v) = (self.uniform().max(1e-300), self.uniform());
            (-2.0 * u.ln()).sqrt() * (2.0 * std::f64::consts::PI * v).cos()
        }
    }

    /// A peer whose clock is behind by `offset0` and runs `drift_ppb` slow against this board.
    struct Truth {
        offset0: i64,
        drift_ppb: f64,
    }
    impl Truth {
        fn at(&self, t_ns: i64) -> i64 {
            self.offset0 + (t_ns as f64 * self.drift_ppb / 1.0e9).round() as i64
        }
    }

    fn measure(
        truth: &Truth,
        noise: &mut Noise,
        method: Method,
        t_ns: i64,
        sigma_ns: f64,
    ) -> Measurement {
        Measurement {
            method,
            at_ns: t_ns,
            offset_ns: truth.at(t_ns) + (noise.normal() * sigma_ns) as i64,
            sigma_ns,
            drift_ppb: None,
        }
    }

    const S: i64 = 1_000_000_000;

    #[test]
    fn the_exchange_alone_settles_within_its_sigma_and_learns_the_drift() {
        let truth = Truth {
            offset0: 3_214_000_123_456,
            drift_ppb: 40_000.0,
        };
        let mut noise = Noise(7);
        let mut sync = ClockSync::default();
        let mut worst_late = 0.0f64;
        for k in 0..600 {
            let t = 1_000 * S + k * S;
            assert_ne!(
                sync.add(&measure(
                    &truth,
                    &mut noise,
                    Method::OrionExchange,
                    t,
                    25_000.0
                )),
                Outcome::Restarted
            );
            let e = sync.estimate(t).unwrap();
            let err = (e.offset_ns - truth.at(t)) as f64;
            assert!(
                err.abs() < 4.0 * e.sigma_ns + 1.0,
                "second {k}: error {err} ns against sigma {}",
                e.sigma_ns
            );
            if k >= 60 {
                worst_late = worst_late.max(err.abs());
            }
        }
        let e = sync.estimate(1_599 * S).unwrap();
        assert!(
            e.sigma_ns < 10_000.0,
            "sigma {} after ten minutes",
            e.sigma_ns
        );
        assert!(
            worst_late < 25_000.0,
            "worst error after the first minute {worst_late} ns"
        );
        assert!(
            (e.drift_ppb - 40_000.0).abs() < 4.0 * e.drift_sigma_ppb,
            "drift {} ± {}",
            e.drift_ppb,
            e.drift_sigma_ppb
        );
        assert_eq!(e.using, Some(Method::OrionExchange));
    }

    #[test]
    fn the_sharpest_method_in_use_leads_and_the_estimate_follows_it() {
        let truth = Truth {
            offset0: -88_000_000_000,
            drift_ppb: -12_000.0,
        };
        let mut noise = Noise(11);
        let mut sync = ClockSync::default();
        for k in 0..120 {
            let t = k * S;
            sync.add(&measure(
                &truth,
                &mut noise,
                Method::OrionExchange,
                t,
                25_000.0,
            ));
            sync.add(&measure(&truth, &mut noise, Method::Ptp, t + S / 2, 800.0));
        }
        let t = 120 * S;
        let e = sync.estimate(t).unwrap();
        assert_eq!(e.using, Some(Method::Ptp));
        assert!(e.sigma_ns < 1_000.0, "sigma {}", e.sigma_ns);
        assert!(((e.offset_ns - truth.at(t)) as f64).abs() < 3_000.0);
        // PTP stops (the cable is pulled): after IN_USE_NS the exchange leads, and sigma grows only as the drift
        // estimate allows.
        for k in 120..140 {
            sync.add(&measure(
                &truth,
                &mut noise,
                Method::OrionExchange,
                k * S,
                25_000.0,
            ));
        }
        let e = sync.estimate(140 * S).unwrap();
        assert_eq!(e.using, Some(Method::OrionExchange));
        assert!(((e.offset_ns - truth.at(140 * S)) as f64).abs() < 4.0 * e.sigma_ns);
    }

    #[test]
    fn a_stray_measurement_is_refused_and_a_real_step_restarts() {
        let truth = Truth {
            offset0: 5_000_000_000,
            drift_ppb: 0.0,
        };
        let mut noise = Noise(3);
        let mut sync = ClockSync::default();
        for k in 0..30 {
            sync.add(&measure(
                &truth,
                &mut noise,
                Method::OrionExchange,
                k * S,
                25_000.0,
            ));
        }
        let before = sync.estimate(30 * S).unwrap();
        // A probe the network held up by 5 ms, claiming a sigma it does not have.
        let stray = Measurement {
            offset_ns: truth.at(30 * S) + 5_000_000,
            ..measure(&truth, &mut noise, Method::Gyro, 30 * S, 30_000.0)
        };
        assert_eq!(sync.add(&stray), Outcome::Refused);
        assert_eq!(sync.estimate(30 * S).unwrap().offset_ns, before.offset_ns);
        assert_eq!(
            sync.add(&measure(
                &truth,
                &mut noise,
                Method::OrionExchange,
                30 * S,
                25_000.0
            )),
            Outcome::Accepted
        );
        // The peer restarts: its clock now reads 2 s further behind, and stays there.
        let stepped = Truth {
            offset0: truth.offset0 + 2 * S,
            drift_ppb: 0.0,
        };
        let outcomes: Vec<_> = (31..31 + i64::from(STEP_AFTER))
            .map(|k| {
                sync.add(&measure(
                    &stepped,
                    &mut noise,
                    Method::OrionExchange,
                    k * S,
                    25_000.0,
                ))
            })
            .collect();
        assert_eq!(outcomes.last(), Some(&Outcome::Restarted));
        assert!(
            outcomes[..outcomes.len() - 1]
                .iter()
                .all(|o| *o == Outcome::Refused)
        );
        let t = (31 + i64::from(STEP_AFTER)) * S;
        assert!(((sync.estimate(t).unwrap().offset_ns - stepped.at(t)) as f64).abs() < 100_000.0);
        assert!(
            sync.counts()
                .any(|(m, _, refused)| m == Method::Gyro && refused == 1)
        );
    }

    #[test]
    fn motion_methods_come_and_go_with_the_robot_turning() {
        // The gyro method is valid only while the robot turns (10 s turning, 20 s still); its few-µs sigma
        // sharpens the estimate while it lasts, and the exchange carries it between.
        let truth = Truth {
            offset0: 1_234_567_890,
            drift_ppb: 25_000.0,
        };
        let mut noise = Noise(5);
        let mut sync = ClockSync::default();
        let mut sharp = Vec::new();
        for k in 0..300 {
            let t = k * S;
            sync.add(&measure(
                &truth,
                &mut noise,
                Method::OrionExchange,
                t,
                25_000.0,
            ));
            if k % 30 < 10 {
                let mut m = measure(&truth, &mut noise, Method::Gyro, t + S / 3, 5_000.0);
                m.drift_ppb = Some((25_000.0 + noise.normal() * 500.0, 500.0));
                sync.add(&m);
            }
            if k >= 60 && k % 30 == 9 {
                sharp.push(sync.estimate(t + S / 3).unwrap());
            }
        }
        for e in &sharp {
            assert_eq!(e.using, Some(Method::Gyro));
            assert!(e.sigma_ns < 5_000.0, "sigma {} while turning", e.sigma_ns);
            assert!(((e.offset_ns - truth.at(e.at_ns)) as f64).abs() < 4.0 * e.sigma_ns);
        }
        let still = sync.estimate(299 * S).unwrap();
        assert_eq!(still.using, Some(Method::OrionExchange));
        assert!(((still.offset_ns - truth.at(299 * S)) as f64).abs() < 4.0 * still.sigma_ns);
    }

    #[test]
    fn a_late_measurement_is_carried_along_the_drift() {
        let truth = Truth {
            offset0: 0,
            drift_ppb: 50_000.0,
        };
        let mut noise = Noise(9);
        let mut sync = ClockSync::default();
        for k in 0..60 {
            sync.add(&measure(
                &truth,
                &mut noise,
                Method::OrionExchange,
                k * S,
                25_000.0,
            ));
        }
        // The visual method reports a second late.
        assert_eq!(
            sync.add(&measure(
                &truth,
                &mut noise,
                Method::Visual,
                58 * S,
                10_000.0
            )),
            Outcome::Accepted
        );
        let e = sync.estimate(60 * S).unwrap();
        assert!(((e.offset_ns - truth.at(60 * S)) as f64).abs() < 4.0 * e.sigma_ns);
    }

    #[test]
    fn a_measurement_without_a_usable_sigma_is_refused() {
        let mut sync = ClockSync::default();
        let m = Measurement {
            method: Method::Ptp,
            at_ns: 0,
            offset_ns: 0,
            sigma_ns: f64::NAN,
            drift_ppb: None,
        };
        assert_eq!(sync.add(&m), Outcome::Refused);
        assert!(sync.estimate(0).is_none());
    }

    #[test]
    fn orion_clock_topic_samples_make_one_measurement_per_comparison() {
        // As orion.peers.clock carries two comparisons, with two peers, field by field.
        let mut topic = OrionClockTopic::default();
        let mut peers = Peers::default();
        let mut got = Vec::new();
        for (at, node, offset, delay, probes) in [
            (10 * S, "raze-b", 4_000_000_i64, 60_000_i64, 8_i64),
            (10 * S + 1, "raze-c", -9_000, 40_000, 7),
            (11 * S, "raze-b", 4_000_100, 50_000, 8),
        ] {
            for (field, payload) in [
                ("node", node.as_bytes().to_vec()),
                ("offset_ns", offset.to_le_bytes().to_vec()),
                ("delay_ns", delay.to_le_bytes().to_vec()),
                ("spread_ns", 1_000_i64.to_le_bytes().to_vec()),
                ("probes", probes.to_le_bytes().to_vec()),
            ] {
                if let Some((node, m)) = topic.feed(field, at, &payload) {
                    assert_eq!(peers.add(&node, &m), Outcome::Accepted);
                    got.push((node, m.at_ns, m.offset_ns, m.sigma_ns));
                }
            }
        }
        assert_eq!(
            got,
            [
                ("raze-b".to_owned(), 10 * S, 4_000_000, 30_000.0),
                ("raze-c".to_owned(), 10 * S + 1, -9_000, 20_000.0),
                ("raze-b".to_owned(), 11 * S, 4_000_100, 25_000.0)
            ]
        );
        // A comparison with no probe answered says nothing.
        for (field, payload) in [
            ("node", b"raze-b".to_vec()),
            ("offset_ns", 0_i64.to_le_bytes().to_vec()),
            ("delay_ns", 0_i64.to_le_bytes().to_vec()),
        ] {
            assert!(topic.feed(field, 12 * S, &payload).is_none());
        }
        assert!(topic.feed("probes", 12 * S, &0_i64.to_le_bytes()).is_none());

        let answer = peers.answer();
        let api_check = crate::api_check::conforms(&answer, "[clock_peer]");
        assert!(api_check.is_ok(), "{api_check:?}");
        assert_eq!(answer[0]["node"], "raze-b");
        assert_eq!(answer[0]["using"], "orion_exchange");
        assert_eq!(answer[0]["methods"][0]["accepted"], 2);
        assert_eq!(answer[1]["node"], "raze-c");
    }
}
