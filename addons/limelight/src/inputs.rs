//! What robot code asks for: the keys it writes, as the last values written.

use std::collections::VecDeque;

use crate::math::Vec3;

/// The keys taken, their NetworkTables types, in the order the table's `-in` topic has them.
pub const TAKEN: [(&str, &str); 9] = [
    ("pipeline", "double"),
    ("ledMode", "double"),
    ("priorityid", "double"),
    ("fiducial_id_filters_set", "double[]"),
    ("fiducial_offset_set", "double[]"),
    ("camerapose_robotspace_set", "double[]"),
    ("robot_orientation_set", "double[]"),
    ("imumode_set", "double"),
    ("imuassistalpha_set", "double"),
];

/// How many of the robot's turns are kept, to find the one a frame was taken at.
const TURNS: usize = 64;

#[derive(Debug, Default)]
pub struct Inputs {
    pub pipeline: Option<usize>,
    pub led: Option<u8>,
    pub priority: Option<u32>,
    pub only: Option<Vec<u32>>,
    pub offset: Vec3,
    pub mount: Option<[f64; 6]>,
    /// MegaTag2's heading source and how fast an assist draws it (`imumode_set`, `imuassistalpha_set`).
    pub imu_mode: Option<crate::imu::Mode>,
    pub alpha: Option<f64>,
    turns: VecDeque<(u64, Vec3)>,
    /// The last thing asked, for people.
    pub last: Option<String>,
}

impl Inputs {
    /// Takes a value written: field `at` of [`TAKEN`], at `time` (ns).
    pub fn take(&mut self, at: usize, time: u64, payload: &[u8]) {
        let Some((key, _)) = TAKEN.get(at) else {
            return;
        };
        let values: Vec<f64> = payload
            .as_chunks::<8>()
            .0
            .iter()
            .map(|b| f64::from_le_bytes(*b))
            .collect();
        if values.iter().any(|v| !v.is_finite()) {
            return;
        }
        let first = values.first().copied();
        let whole = first.filter(|v| *v >= 0.0).map(|v| v.round());
        let three = || -> Option<Vec3> { values.get(..3)?.try_into().ok() };
        match *key {
            "pipeline" => self.pipeline = whole.map(|v| v as usize).or(self.pipeline),
            "ledMode" => self.led = whole.map(|v| v.min(8.0) as u8).or(self.led),
            // Below 0 is none.
            "priorityid" => self.priority = whole.map(|v| v as u32),
            "fiducial_id_filters_set" => {
                let ids = values.iter().filter(|v| **v >= 0.0);
                self.only = Some(ids.map(|v| v.round() as u32).collect());
            }
            "fiducial_offset_set" => self.offset = three().unwrap_or(self.offset),
            "imumode_set" => self.imu_mode = first.and_then(crate::imu::Mode::of).or(self.imu_mode),
            "imuassistalpha_set" => self.alpha = first.filter(|v| *v >= 0.0).or(self.alpha),
            "camerapose_robotspace_set" => {
                let six = values.get(..6).and_then(|v| v.try_into().ok());
                self.mount = six.or(self.mount);
            }
            // Yaw, its rate, pitch, its rate, roll, its rate.
            "robot_orientation_set" => {
                if let [yaw, _, pitch, _, roll, _] = values[..] {
                    if self.turns.len() == TURNS {
                        self.turns.pop_front();
                    }
                    self.turns.push_back((time, [yaw, pitch, roll]));
                }
                return;
            }
            _ => {}
        }
        self.last = Some(format!("{key} {values:?}"));
    }

    /// The newest heading the robot said, and when.
    pub fn newest(&self) -> Option<(u64, f64)> {
        self.turns.back().map(|(at, turn)| (*at, turn[0]))
    }

    /// The robot's yaw, pitch and roll when the frame of `time` (ns) was taken, once it has said them: the last it
    /// said by then, or the first after. However old: NetworkTables does not send a value again that has not changed.
    pub fn turn(&self, time: u64) -> Option<Vec3> {
        let before = self.turns.iter().rev().find(|(at, _)| *at <= time);
        before.or(self.turns.front()).map(|(_, turn)| *turn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(values: &[f64]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    fn field(key: &str) -> usize {
        TAKEN.iter().position(|t| t.0 == key).unwrap()
    }

    #[test]
    fn what_robot_code_writes_is_taken() {
        let mut inputs = Inputs::default();
        inputs.take(field("pipeline"), 0, &bytes(&[3.0]));
        inputs.take(field("ledMode"), 0, &bytes(&[2.0]));
        inputs.take(field("priorityid"), 0, &bytes(&[7.0]));
        inputs.take(field("fiducial_id_filters_set"), 0, &bytes(&[1.0, 2.0]));
        inputs.take(field("camerapose_robotspace_set"), 0, &bytes(&[1.0; 6]));
        inputs.take(field("imumode_set"), 0, &bytes(&[4.0]));
        inputs.take(field("imuassistalpha_set"), 0, &bytes(&[0.01]));
        assert_eq!(inputs.imu_mode, Some(crate::imu::Mode::AssistExternal));
        assert_eq!(inputs.alpha, Some(0.01));
        inputs.take(field("imumode_set"), 0, &bytes(&[9.0]));
        assert_eq!(
            inputs.imu_mode,
            Some(crate::imu::Mode::AssistExternal),
            "no such mode"
        );
        assert_eq!(
            (inputs.pipeline, inputs.led, inputs.priority),
            (Some(3), Some(2), Some(7))
        );
        assert_eq!(inputs.only.as_deref(), Some(&[1, 2][..]));
        assert_eq!(inputs.mount, Some([1.0; 6]));
        // No such thing is asked: nothing changes; below 0 is no tag.
        inputs.take(field("pipeline"), 0, &bytes(&[-1.0]));
        inputs.take(field("pipeline"), 0, &bytes(&[f64::NAN]));
        inputs.take(field("camerapose_robotspace_set"), 0, &bytes(&[2.0; 5]));
        inputs.take(99, 0, b"");
        inputs.take(field("priorityid"), 0, &bytes(&[-1.0]));
        assert_eq!((inputs.pipeline, inputs.priority), (Some(3), None));
        assert_eq!(inputs.mount, Some([1.0; 6]));
    }

    #[test]
    fn a_frame_gets_the_turn_it_was_taken_at() {
        let mut inputs = Inputs::default();
        assert_eq!(inputs.turn(100), None);
        for (time, yaw) in [(100, 10.0), (120, 12.0), (140, 14.0)] {
            let six = bytes(&[yaw, 1.0, 0.0, 0.0, 0.0, 0.0]);
            inputs.take(field("robot_orientation_set"), time, &six);
        }
        assert_eq!(inputs.turn(125), Some([12.0, 0.0, 0.0]));
        assert_eq!(inputs.turn(90), Some([10.0, 0.0, 0.0]));
        assert_eq!(inputs.turn(900), Some([14.0, 0.0, 0.0]));
        assert_eq!(inputs.last, None, "the robot's turn is not a command");
    }
}
