//! One HeliOS result as the values robot code written for Limelight's library reads: the names, layouts, units and
//! axes are the library's (LimelightHelpers.java and .h), the numbers are HeliOS's.

use serde_json::{Value, json};

use crate::deviations::Mt2;
use crate::math::{FLU_FROM_OPTICAL, Pose, Vec3, length};

/// What a key is on NetworkTables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Number,
    Numbers,
    Text,
}

/// The published keys, in the order of [`values`].
pub const KEYS: [(&str, Kind); 32] = [
    ("tv", Kind::Number),
    ("tx", Kind::Number),
    ("ty", Kind::Number),
    ("txnc", Kind::Number),
    ("tync", Kind::Number),
    ("ta", Kind::Number),
    ("tid", Kind::Number),
    ("tl", Kind::Number),
    ("cl", Kind::Number),
    ("hb", Kind::Number),
    ("getpipe", Kind::Number),
    ("getpipetype", Kind::Text),
    ("t2d", Kind::Numbers),
    ("botpose", Kind::Numbers),
    ("botpose_wpiblue", Kind::Numbers),
    ("botpose_wpired", Kind::Numbers),
    ("botpose_orb", Kind::Numbers),
    ("botpose_orb_wpiblue", Kind::Numbers),
    ("botpose_orb_wpired", Kind::Numbers),
    ("targetpose_cameraspace", Kind::Numbers),
    ("targetpose_robotspace", Kind::Numbers),
    ("camerapose_targetspace", Kind::Numbers),
    ("botpose_targetspace", Kind::Numbers),
    ("camerapose_robotspace", Kind::Numbers),
    ("rawfiducials", Kind::Numbers),
    ("rawdetections", Kind::Numbers),
    ("tdclass", Kind::Text),
    ("tclass", Kind::Text),
    ("tcclass", Kind::Text),
    ("stddevs", Kind::Numbers),
    ("imu", Kind::Numbers),
    ("json", Kind::Text),
];

#[derive(Clone, Debug, PartialEq)]
pub enum Out {
    Number(f64),
    Numbers(Vec<f64>),
    Text(String),
    /// Nothing to say: the key keeps what it had, or was never there.
    None,
}

/// The field robot code gets its poses on: blue's corner is the origin, in metres.
const FIELD: [f64; 2] = [16.541, 8.069];

/// A lens: focal lengths and principal point, in pixels of an image of `size`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Lens {
    pub f: [f64; 2],
    pub c: [f64; 2],
    pub size: [f64; 2],
}

impl Lens {
    /// Where no calibration says: a lens that sees 70 degrees across.
    fn guess(size: [f64; 2]) -> Lens {
        let f = size[0] / (2.0 * 35f64.to_radians().tan());
        Lens {
            f: [f, f],
            c: size.map(|v| v / 2.0),
            size,
        }
    }

    /// The angles to a pixel of an image of `size`, right and up, in degrees.
    fn angles(&self, size: [f64; 2], pixel: [f64; 2]) -> [f64; 2] {
        let k = [self.size[0] / size[0], self.size[1] / size[1]];
        let x = (pixel[0] * k[0] - self.c[0]) / self.f[0];
        let y = (pixel[1] * k[1] - self.c[1]) / self.f[1];
        [x.atan().to_degrees(), (-y).atan().to_degrees()]
    }
}

/// What the translator knows besides the result.
#[derive(Clone, Debug)]
pub struct Setting {
    /// The camera's optical frame in the robot's (x forward, y left, z up).
    pub mount: Pose,
    pub lens: Option<Lens>,
    /// The tag tx and ty aim at when it is seen (`priorityid`).
    pub priority: Option<u32>,
    /// The point beside the tag they aim at, in the tag's frame (`fiducial_offset_set`).
    pub offset: Vec3,
    /// The only tags that count, if any are named (`fiducial_id_filters_set`).
    pub only: Vec<u32>,
    /// The robot's yaw, pitch and roll in degrees, while it says them (`robot_orientation_set`).
    pub robot: Option<Vec3>,
    /// The slot whose pipeline made the result; -1 for none.
    pub slot: i32,
    /// Whether the `json` dump goes out.
    pub json: bool,
    /// The `imu` key, when the board's IMU is read.
    pub imu: Option<Vec<f64>>,
    /// The deviation of MegaTag2's heading (degrees): the robot's gyro's as the page sets it, or the board's.
    pub heading_sigma: f64,
}

impl Default for Setting {
    fn default() -> Self {
        Setting {
            mount: FLU_FROM_OPTICAL,
            lens: None,
            priority: None,
            offset: [0.0; 3],
            only: Vec::new(),
            robot: None,
            slot: -1,
            json: false,
            imu: None,
            heading_sigma: 1.0,
        }
    }
}

struct Tag {
    id: u32,
    /// Degrees right and up of the principal point.
    angles: [f64; 2],
    /// Percent of the image.
    area: f64,
    corners: [[f64; 2]; 4],
    centre: [f64; 2],
    /// The tag in the camera, when it was solved.
    pose: Option<Pose>,
    ambiguity: f64,
    to_camera: f64,
    to_robot: f64,
}

impl Tag {
    /// id, txnc, tync, ta, distance to the camera and to the robot, ambiguity.
    fn raw(&self) -> [f64; 7] {
        [
            f64::from(self.id),
            self.angles[0],
            self.angles[1],
            self.area,
            self.to_camera,
            self.to_robot,
            self.ambiguity,
        ]
    }
}

struct Object {
    class: f64,
    label: String,
    confidence: f64,
    angles: [f64; 2],
    area: f64,
    /// Left, top, right, bottom, in pixels.
    bbox: [f64; 4],
}

impl Object {
    fn corners(&self) -> [[f64; 2]; 4] {
        let [l, t, r, b] = self.bbox;
        [[l, t], [r, t], [r, b], [l, b]]
    }
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64().filter(|v| v.is_finite())
}

fn numbers<const N: usize>(v: &Value) -> Option<[f64; N]> {
    let list = v.as_array()?;
    if list.len() != N {
        return None;
    }
    let mut out = [0.0; N];
    for (out, v) in out.iter_mut().zip(list) {
        *out = number(v)?;
    }
    Some(out)
}

fn area(corners: &[[f64; 2]; 4]) -> f64 {
    let twice: f64 = (0..4)
        .map(|i| {
            let (a, b) = (corners[i], corners[(i + 1) % 4]);
            a[0] * b[1] - a[1] * b[0]
        })
        .sum();
    twice.abs() / 2.0
}

fn tags(result: &Value, set: &Setting, size: [f64; 2], lens: &Lens) -> Vec<Tag> {
    let empty = Vec::new();
    let solved = result["poses"].as_array().unwrap_or(&empty);
    let mut out = Vec::new();
    for seen in result["detections"].as_array().unwrap_or(&empty) {
        let Some(id) = seen["id"].as_u64().and_then(|id| u32::try_from(id).ok()) else {
            continue;
        };
        if !set.only.is_empty() && !set.only.contains(&id) {
            continue;
        }
        let corner = |i: usize| numbers::<2>(&seen["corners"][i]);
        let (Some(a), Some(b), Some(c), Some(d)) = (corner(0), corner(1), corner(2), corner(3))
        else {
            continue;
        };
        let corners = [a, b, c, d];
        let centre =
            std::array::from_fn(|k| corners.iter().map(|corner| corner[k]).sum::<f64>() / 4.0);
        let solved = solved.iter().find(|p| p["id"] == seen["id"]);
        let pose = solved.and_then(|p| {
            Pose::from_quat(numbers::<3>(&p["translation"])?, numbers::<4>(&p["quat"])?)
        });
        // A solved tag's place has the lens's distortion taken out of it already.
        let angles = match pose {
            Some(p) if p.t[2] > 0.0 => direction(p.t),
            _ => lens.angles(size, centre),
        };
        out.push(Tag {
            id,
            angles,
            area: area(&corners) / (size[0] * size[1]) * 100.0,
            corners,
            centre,
            to_camera: pose.map_or(0.0, |p| length(p.t)),
            to_robot: pose.map_or(0.0, |p| length(set.mount.at(p.t))),
            ambiguity: solved.and_then(|p| number(&p["ambiguity"])).unwrap_or(0.0),
            pose,
        });
    }
    out
}

/// The angles to a point in the camera's frame, right and up, in degrees.
fn direction([x, y, z]: Vec3) -> [f64; 2] {
    [x.atan2(z).to_degrees(), (-y).atan2(z).to_degrees()]
}

fn objects(result: &Value, size: [f64; 2], lens: &Lens) -> Vec<Object> {
    let empty = Vec::new();
    let list = result["ml"]["detections"].as_array().unwrap_or(&empty);
    list.iter()
        .filter_map(|found| {
            let bbox = numbers::<4>(&found["bbox"])?;
            let [l, t, r, b] = bbox;
            Some(Object {
                class: number(&found["class_id"])?,
                label: found["label"].as_str().unwrap_or_default().to_owned(),
                confidence: number(&found["confidence"]).unwrap_or(0.0),
                angles: lens.angles(size, [(l + r) / 2.0, (t + b) / 2.0]),
                area: (r - l).abs() * (b - t).abs() / (size[0] * size[1]) * 100.0,
                bbox,
            })
        })
        .collect()
}

/// The pose block robot code reads: the six numbers, then latency (ms), tag count, the widest two tags are apart, their
/// mean distance, their mean area, and each tag.
fn estimate(pose: Option<Pose>, tags: &[Tag], latency: f64, mount: &Pose) -> Vec<f64> {
    let Some(pose) = pose else {
        let mut out = vec![0.0; 11];
        out[6] = latency;
        return out;
    };
    let seen: Vec<&Tag> = tags.iter().filter(|t| t.pose.is_some()).collect();
    let n = seen.len().max(1) as f64;
    let at: Vec<Vec3> = seen
        .iter()
        .filter_map(|t| t.pose.map(|p| mount.at(p.t)))
        .collect();
    let mut span = 0.0_f64;
    for (i, a) in at.iter().enumerate() {
        for b in &at[i + 1..] {
            span = span.max(length(std::array::from_fn(|k| a[k] - b[k])));
        }
    }
    let mut out = Vec::with_capacity(11 + 7 * seen.len());
    out.extend(pose.six());
    out.push(latency);
    out.push(seen.len() as f64);
    out.push(span);
    out.push(seen.iter().map(|t| t.to_camera).sum::<f64>() / n);
    out.push(seen.iter().map(|t| t.area).sum::<f64>() / n);
    out.extend(seen.iter().flat_map(|t| t.raw()));
    out
}

/// A pose on the field from blue's corner, from red's.
fn red(p: Pose) -> Pose {
    let half = Pose::from_six([FIELD[0], FIELD[1], 0.0, 0.0, 0.0, 180.0]);
    half.then(&p)
}

/// From the middle of the field.
fn middle(p: Pose) -> Pose {
    let [x, y, z] = p.t;
    Pose {
        r: p.r,
        t: [x - FIELD[0] / 2.0, y - FIELD[1] / 2.0, z],
    }
}

/// Where the robot is, given its turn: the tags stay where the solve found them on the field, and the robot is put
/// back from them with the turn it says it has. What a single tag leaves in doubt (its tilt, and with it the place)
/// the robot's turn settles.
fn turned(solved: Pose, tags: &[Tag], mount: &Pose, [yaw, pitch, roll]: Vec3) -> Option<Pose> {
    let turn = Pose::from_six([0.0, 0.0, 0.0, roll, pitch, yaw]);
    let mean = centre(tags, mount)?;
    let (on_field, from_robot) = (solved.at(mean), turn.at(mean));
    Some(Pose {
        r: turn.r,
        t: std::array::from_fn(|k| on_field[k] - from_robot[k]),
    })
}

/// The centre of the tags seen, in the robot's frame.
fn centre(tags: &[Tag], mount: &Pose) -> Option<Vec3> {
    let at: Vec<Vec3> = tags
        .iter()
        .filter_map(|t| t.pose.map(|p| mount.at(p.t)))
        .collect();
    if at.is_empty() {
        return None;
    }
    let n = at.len() as f64;
    Some(std::array::from_fn(|k| {
        at.iter().map(|p| p[k]).sum::<f64>() / n
    }))
}

/// The values of one result. `beat` counts them.
pub fn values(result: &Value, set: &Setting, beat: u32) -> Vec<Out> {
    use Out::{None as Nothing, Number, Numbers, Text};
    let size = [
        number(&result["frame_width"]).unwrap_or(640.0).max(1.0),
        number(&result["frame_height"]).unwrap_or(400.0).max(1.0),
    ];
    let lens = set.lens.unwrap_or_else(|| Lens::guess(size));
    let tags = tags(result, set, size, &lens);
    let objects = objects(result, size, &lens);
    let latency = match (result["ready_ns"].as_u64(), result["timestamp_ns"].as_u64()) {
        (Some(ready), Some(taken)) if ready > taken => (ready - taken) as f64 / 1e6,
        _ => 0.0,
    };

    let widest = |a: &&Tag, b: &&Tag| a.area.total_cmp(&b.area);
    let primary = tags
        .iter()
        .find(|t| Some(t.id) == set.priority)
        .or_else(|| tags.iter().max_by(widest));
    let object = objects.iter().max_by(|a, b| a.area.total_cmp(&b.area));
    let seen = primary.is_some() || object.is_some();
    let nc = primary
        .map(|t| t.angles)
        .or(object.map(|o| o.angles))
        .unwrap_or_default();
    let aim = primary
        .and_then(|t| t.pose)
        .filter(|_| set.offset != [0.0; 3])
        .map_or(nc, |p| direction(p.at(set.offset)));
    let wide = primary
        .map(|t| t.area)
        .or(object.map(|o| o.area))
        .unwrap_or(0.0);
    let id = primary.map_or(-1.0, |t| f64::from(t.id));
    let count = if primary.is_some() {
        tags.len()
    } else {
        objects.len()
    };

    let box_of = primary.map(|t| t.corners).or(object.map(Object::corners));
    let [long, short, across, down] = box_of.map_or([0.0; 4], |c| {
        let side = |i: usize| {
            let (a, b) = (c[i], c[(i + 1) % 4]);
            (a[0] - b[0]).hypot(a[1] - b[1])
        };
        let (a, b) = ((side(0) + side(2)) / 2.0, (side(1) + side(3)) / 2.0);
        let extent = |k: usize| {
            let all = c.iter().map(|p| p[k]);
            all.clone().fold(f64::MIN, f64::max) - all.fold(f64::MAX, f64::min)
        };
        [a.max(b), a.min(b), extent(0), extent(1)]
    });
    let t2d = vec![
        f64::from(u8::from(seen)),
        count as f64,
        latency,
        0.0,
        aim[0],
        aim[1],
        nc[0],
        nc[1],
        wide,
        id,
        object.map_or(-1.0, |o| o.class),
        -1.0,
        long,
        short,
        across,
        down,
        0.0,
    ];

    let robot = &result["robot_pose"];
    let solved = (robot["valid"] == true)
        .then(|| Pose::from_quat(numbers(&robot["translation"])?, numbers(&robot["quat"])?))
        .flatten()
        .and_then(|pose| match robot["frame"].as_str()? {
            "rig" => Some(pose),
            // A board with no mount kept says where the camera is.
            "camera" => Some(pose.then(&set.mount.inverse())),
            _ => None,
        })
        .filter(|_| tags.iter().any(|t| t.pose.is_some()));
    let block = |pose: Option<Pose>| estimate(pose, &tags, latency, &set.mount);
    let given = match (solved, set.robot) {
        (Some(solved), Some(robot)) => turned(solved, &tags, &set.mount, robot),
        _ => None,
    };
    let orb = |how: fn(Pose) -> Pose| match set.robot {
        Some(_) => Numbers(block(given.map(how))),
        // No turn given: no estimate, not one that only looks like it.
        None => Numbers(Vec::new()),
    };
    let same: fn(Pose) -> Pose = |p| p;

    // Beside a tag, the robot's frame is turned as the camera's is: x right, y down, z forward.
    let camera = FLU_FROM_OPTICAL.inverse().then(&set.mount);
    let in_camera = primary.and_then(|t| t.pose);
    let in_robot = in_camera.map(|p| camera.then(&p));
    let six = |pose: Option<Pose>| Numbers(pose.map_or([0.0; 6], |p| p.six()).to_vec());

    let raw_objects = objects.iter().flat_map(|o| {
        [o.class, o.angles[0], o.angles[1], o.area]
            .into_iter()
            .chain(o.corners().into_iter().flatten())
            .collect::<Vec<f64>>()
    });
    let class = object.map(|o| o.label.clone()).unwrap_or_default();
    let whole = result["ml"]["classes"][0]["label"].as_str();

    let dump = if set.json {
        Text(dump(&Dump {
            result,
            set,
            tags: &tags,
            objects: &objects,
            t2d: &t2d,
            solved,
            given,
            camera: &camera,
            block: &block,
        }))
    } else {
        Nothing
    };
    vec![
        Number(f64::from(u8::from(seen))),
        Number(aim[0]),
        Number(aim[1]),
        Number(nc[0]),
        Number(nc[1]),
        Number(wide),
        Number(id),
        Number(latency),
        Number(0.0),
        Number(f64::from(beat)),
        Number(f64::from(set.slot)),
        Text(kind_of(result).into()),
        Numbers(t2d.clone()),
        Numbers(block(solved.map(middle))),
        Numbers(block(solved)),
        Numbers(block(solved.map(red))),
        orb(middle),
        orb(same),
        orb(red),
        six(in_camera),
        six(in_robot),
        six(in_camera.map(|p| p.inverse())),
        six(in_robot.map(|p| p.inverse())),
        Numbers(mount_six(&set.mount).to_vec()),
        Numbers(
            tags.iter()
                .filter(|t| t.pose.is_some())
                .flat_map(Tag::raw)
                .collect(),
        ),
        Numbers(raw_objects.collect()),
        Text(class.clone()),
        Text(class),
        Text(whole.unwrap_or_default().to_owned()),
        // The solve's own uncertainty, when the board gives it (Eidos's `robot_pose.covariance`), and MegaTag2's
        // heading's.
        solved
            .zip(numbers::<36>(&robot["covariance"]))
            .and_then(|(pose, c)| {
                let mt2 = given.and(centre(&tags, &set.mount)).map(|m| Mt2 {
                    centre: pose.at(m),
                    heading: set.heading_sigma,
                });
                crate::deviations::stddevs(&pose, &c, mt2)
            })
            .map_or(Nothing, |d| Numbers(d.to_vec())),
        set.imu.clone().map_or(Nothing, Numbers),
        dump,
    ]
}

/// The kind of pipeline a result came from, as `getpipetype` says it.
fn kind_of(result: &Value) -> &'static str {
    if result["ml"].is_object() {
        "pipe_neuraldetector"
    } else {
        "pipe_fiducial"
    }
}

/// The mount as `camerapose_robotspace` gives and takes it: forward, right and up in metres; roll, pitch (up is more)
/// and yaw (left is more) in degrees.
pub fn mount_six(mount: &Pose) -> [f64; 6] {
    let [x, y, z, roll, pitch, yaw] = mount.then(&FLU_FROM_OPTICAL.inverse()).six();
    [x, -y, z, roll, -pitch, yaw]
}

/// The mount from those six numbers.
pub fn mount_from([x, right, z, roll, up, yaw]: [f64; 6]) -> Pose {
    Pose::from_six([x, -right, z, roll, -up, yaw]).then(&FLU_FROM_OPTICAL)
}

struct Dump<'a> {
    result: &'a Value,
    set: &'a Setting,
    tags: &'a [Tag],
    objects: &'a [Object],
    t2d: &'a [f64],
    solved: Option<Pose>,
    given: Option<Pose>,
    camera: &'a Pose,
    block: &'a dyn Fn(Option<Pose>) -> Vec<f64>,
}

/// The `json` dump: the fields the library's classes read.
fn dump(d: &Dump) -> String {
    let six = |pose: Option<Pose>| pose.map_or([0.0; 6], |p| p.six());
    let block = (d.block)(d.solved);
    let tags: Vec<Value> = d
        .tags
        .iter()
        .map(|t| {
            let in_robot = t.pose.map(|p| d.camera.then(&p));
            json!({
                "fID": t.id,
                "fam": d.result["family"].as_str().unwrap_or("apriltag_36h11"),
                "ta": t.area / 100.0,
                "tx": t.angles[0], "ty": t.angles[1],
                "tx_nocross": t.angles[0], "ty_nocross": t.angles[1],
                "txp": t.centre[0], "typ": t.centre[1],
                "t6t_cs": six(t.pose), "t6t_rs": six(in_robot),
                "t6c_ts": six(t.pose.map(|p| p.inverse())),
                "t6r_ts": six(in_robot.map(|p| p.inverse())),
                "t6r_fs": six(d.solved.map(middle)),
            })
        })
        .collect();
    let objects: Vec<Value> = d
        .objects
        .iter()
        .map(|o| {
            let [l, t, r, b] = o.bbox;
            json!({
                "class": o.label, "classID": o.class, "conf": o.confidence, "ta": o.area / 100.0,
                "tx": o.angles[0], "ty": o.angles[1],
                "tx_nocross": o.angles[0], "ty_nocross": o.angles[1],
                "txp": (l + r) / 2.0, "typ": (t + b) / 2.0, "pts": o.corners(),
            })
        })
        .collect();
    let us = d.result["ready_ns"].as_u64().unwrap_or(0) / 1000;
    json!({
        "pID": d.set.slot, "pTYPE": kind_of(d.result),
        // A whole number, as a Limelight writes it: LimelightHelpers reads `v` as a boolean, which Jackson takes from 1
        // and 0 but not from 1.0.
        "v": u8::from(d.t2d[0] > 0.5),
        "tl": d.t2d[2], "cl": d.t2d[3],
        "ts": us as f64 / 1000.0, "ts_us": us,
        "tx": d.t2d[4], "ty": d.t2d[5], "txnc": d.t2d[6], "tync": d.t2d[7], "ta": d.t2d[8] / 100.0,
        "botpose": six(d.solved.map(middle)),
        "botpose_wpiblue": six(d.solved),
        "botpose_wpired": six(d.solved.map(red)),
        "botpose_tagcount": block[7], "botpose_span": block[8],
        "botpose_avgdist": block[9], "botpose_avgarea": block[10],
        "botpose_orb": six(d.given.map(middle)),
        "botpose_orb_wpiblue": six(d.given),
        "botpose_orb_wpired": six(d.given.map(red)),
        "t6c_rs": mount_six(&d.set.mount),
        "Fiducial": tags, "Detector": objects, "Classifier": [], "Retro": [], "Barcode": [],
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::near;

    /// A tag's frame as the detector gives it (x right, y down, z into the tag, seen from the front), in a tag's
    /// frame on the field (x out of the tag).
    const FIELD_TAG: Pose = Pose {
        r: [[0.0, 0.0, -1.0], [1.0, 0.0, 0.0], [0.0, -1.0, 0.0]],
        t: [0.0; 3],
    };
    const MOUNT: [f64; 6] = [0.30, 0.10, 0.50, 0.0, 15.0, 5.0];
    const ROBOT: [f64; 6] = [3.0, 4.0, 0.0, 0.0, 0.0, 10.0];
    /// Two tags on a wall ahead that face the robot.
    const TAGS: [(u32, [f64; 6]); 2] = [
        (9, [6.0, 4.6, 1.1, 0.0, 0.0, 180.0]),
        (10, [6.0, 4.1, 1.1, 0.0, 0.0, 180.0]),
    ];
    const SIZE: [f64; 2] = [640.0, 400.0];
    const LENS: Lens = Lens {
        f: [450.0, 450.0],
        c: [322.0, 198.0],
        size: SIZE,
    };

    /// What HeliOS says of that scene, the camera where `mount` puts it.
    fn scene() -> (Value, Setting) {
        let mount = mount_from(MOUNT);
        let robot = Pose::from_six(ROBOT);
        let (mut seen, mut poses) = (Vec::new(), Vec::new());
        for (id, at) in TAGS {
            let on_field = Pose::from_six(at).then(&FIELD_TAG);
            let tag = robot.then(&mount).inverse().then(&on_field);
            let corners = [[-1.0, -1.0], [1.0, -1.0], [1.0, 1.0], [-1.0, 1.0]].map(|[x, y]| {
                let [x, y, z] = tag.at([x * 0.08, y * 0.08, 0.0]);
                assert!(z > 1.0, "in front of the camera");
                [LENS.f[0] * x / z + LENS.c[0], LENS.f[1] * y / z + LENS.c[1]]
            });
            seen.push(json!({"id": id, "corners": corners, "decision_margin": 80.0}));
            poses.push(
                json!({"id": id, "translation": tag.t, "quat": tag.quat(), "ambiguity": 0.1}),
            );
        }
        let result = json!({
            "frame_width": SIZE[0], "frame_height": SIZE[1], "family": "apriltag_36h11",
            "timestamp_ns": 1_000_000_000u64, "ready_ns": 1_012_500_000u64,
            "detections": seen, "poses": poses,
            "robot_pose": {"valid": true, "frame": "rig", "translation": robot.t, "quat": robot.quat()},
            "ml": null,
        });
        let set = Setting {
            mount,
            lens: Some(LENS),
            slot: 2,
            ..Setting::default()
        };
        (result, set)
    }

    fn all(result: &Value, set: &Setting) -> Vec<Out> {
        let out = values(result, set, 7);
        assert_eq!(out.len(), KEYS.len());
        for ((name, kind), out) in KEYS.iter().zip(&out) {
            let fits = match out {
                Out::Number(v) => *kind == Kind::Number && v.is_finite(),
                Out::Numbers(v) => *kind == Kind::Numbers && v.iter().all(|v| v.is_finite()),
                Out::Text(_) => *kind == Kind::Text,
                Out::None => true,
            };
            assert!(fits, "{name}: {out:?}");
        }
        out
    }

    fn get<'a>(out: &'a [Out], name: &str) -> &'a Out {
        &out[KEYS.iter().position(|k| k.0 == name).unwrap()]
    }

    fn one(out: &[Out], name: &str) -> f64 {
        match get(out, name) {
            Out::Number(v) => *v,
            other => panic!("{name}: {other:?}"),
        }
    }

    fn list<'a>(out: &'a [Out], name: &str) -> &'a [f64] {
        match get(out, name) {
            Out::Numbers(v) => v,
            other => panic!("{name}: {other:?}"),
        }
    }

    #[test]
    fn a_target_is_aimed_at() {
        let (result, set) = scene();
        let out = all(&result, &set);
        assert_eq!(one(&out, "tv"), 1.0);
        assert_eq!(one(&out, "hb"), 7.0);
        assert_eq!(one(&out, "getpipe"), 2.0);
        assert!((one(&out, "tl") - 12.5).abs() < 1e-9);
        assert_eq!(list(&out, "t2d").len(), 17);
        assert_eq!(list(&out, "t2d")[1], 2.0);

        // Which way the tag is, worked out on the field: to the left, and up, of where the camera looks.
        let camera = Pose::from_six(ROBOT).then(&set.mount);
        let tag = |id: u32| TAGS.iter().find(|t| t.0 == id).unwrap().1;
        let [x, y, z, ..] = tag(one(&out, "tid") as u32);
        let p = camera.inverse().at([x, y, z]);
        let want = [
            (p[0] / p[2]).atan().to_degrees(),
            (-p[1] / p[2]).atan().to_degrees(),
        ];
        assert!(
            near(&[one(&out, "tx"), one(&out, "ty")], &want, 1e-3),
            "{want:?}"
        );

        // A tag the robot asks for wins over the larger one, and a point beside it can be aimed at.
        for id in [9, 10] {
            let asked = Setting {
                priority: Some(id),
                ..set.clone()
            };
            assert_eq!(one(&all(&result, &asked), "tid"), f64::from(id));
        }
        let beside = Setting {
            offset: [0.5, 0.0, 0.0],
            ..set.clone()
        };
        let aside = all(&result, &beside);
        assert!(
            one(&aside, "tx") > one(&out, "tx") + 5.0,
            "right of the tag"
        );
        assert_eq!(one(&aside, "txnc"), one(&out, "txnc"));
        // One that is filtered out is not there.
        let only = Setting {
            only: vec![10],
            ..set.clone()
        };
        let one_tag = all(&result, &only);
        assert_eq!(one(&one_tag, "tid"), 10.0);
        assert_eq!(list(&one_tag, "botpose_wpiblue")[7], 1.0);
    }

    #[test]
    fn a_pose_is_the_robots_on_each_field() {
        let (result, set) = scene();
        let out = all(&result, &set);
        let blue = list(&out, "botpose_wpiblue");
        assert_eq!(blue.len(), 11 + 7 * 2, "or the library drops the tags");
        assert!(near(&blue[..6], &ROBOT, 1e-6), "{blue:?}");
        assert!(near(&blue[6..8], &[12.5, 2.0], 1e-9));
        assert!(
            (blue[8] - 0.5).abs() < 1e-6,
            "the tags are half a metre apart"
        );
        assert!(blue[9] > 2.5 && blue[9] < 3.0, "{}", blue[9]);
        assert_eq!([blue[11], blue[18]], [9.0, 10.0]);
        assert!(
            blue[15] < blue[16],
            "the camera is ahead of the robot's middle"
        );
        assert_eq!(list(&out, "rawfiducials"), &blue[11..]);
        // A board that knows no mount gives the camera's place: the robot is the same.
        let mut bare = result.clone();
        let camera = Pose::from_six(ROBOT).then(&set.mount);
        bare["robot_pose"] = json!({
            "valid": true, "frame": "camera", "translation": camera.t, "quat": camera.quat(),
        });
        assert!(near(
            &list(&all(&bare, &set), "botpose_wpiblue")[..6],
            &ROBOT,
            1e-6
        ));
        // Red's corner is the far one; its x runs the other way.
        let red = list(&out, "botpose_wpired");
        let want = [16.541 - 3.0, 8.069 - 4.0, 0.0, 0.0, 0.0, -170.0];
        assert!(near(&red[..6], &want, 1e-6), "{red:?}");
        let mid = list(&out, "botpose");
        assert!(near(&mid[..2], &[3.0 - 8.2705, 4.0 - 4.0345], 1e-6));

        // Nothing seen: zeros and a count of none, which the library reads as no estimate.
        let mut nothing = result.clone();
        nothing["detections"] = json!([]);
        nothing["poses"] = json!([]);
        nothing["robot_pose"] = Value::Null;
        let out = all(&nothing, &set);
        assert_eq!(one(&out, "tv"), 0.0);
        assert_eq!(one(&out, "tid"), -1.0);
        assert_eq!(list(&out, "botpose_wpiblue").len(), 11);
        assert_eq!(list(&out, "botpose_wpiblue")[7], 0.0);
    }

    #[test]
    fn the_robots_turn_rights_a_pose_that_is_wrong() {
        let (mut result, mut set) = scene();
        assert!(
            list(&all(&result, &set), "botpose_orb_wpiblue").is_empty(),
            "no turn, no pose"
        );
        set.robot = Some([10.0, 0.0, 0.0]);
        let right = all(&result, &set);
        assert!(near(
            &list(&right, "botpose_orb_wpiblue")[..6],
            &ROBOT,
            1e-6
        ));

        // The solve takes the tag's tilt the wrong way, so the robot is turned 25 degrees too far and stands where
        // that would put it. The tag is still seen where it is: the robot's own turn rights both.
        let tag = result["poses"][0].clone();
        result["poses"] = json!([tag.clone()]);
        result["detections"] = json!([result["detections"][0]]);
        let seen = set.mount.at(numbers::<3>(&tag["translation"]).unwrap());
        let wrong = Pose::from_six([0.0, 0.0, 0.0, 0.0, 0.0, 35.0]);
        let on_field = Pose::from_six(TAGS[0].1).t;
        let wrong = Pose {
            t: std::array::from_fn(|k| on_field[k] - wrong.at(seen)[k]),
            ..wrong
        };
        result["robot_pose"]["translation"] = json!(wrong.t);
        result["robot_pose"]["quat"] = json!(wrong.quat());
        let out = all(&result, &set);
        assert!(
            !near(&list(&out, "botpose_wpiblue")[..2], &ROBOT[..2], 0.5),
            "far off"
        );
        assert!(near(&list(&out, "botpose_orb_wpiblue")[..6], &ROBOT, 1e-6));
    }

    #[test]
    fn poses_beside_a_tag() {
        // Square on to the tag, 2 m away, the camera at the robot's middle.
        let tag = Pose {
            t: [0.3, -0.1, 2.0],
            ..Pose::from_six([0.0; 6])
        };
        let result = json!({
            "frame_width": 640, "frame_height": 400,
            "detections": [{"id": 4, "corners": [[1, 1], [9, 1], [9, 9], [1, 9]]}],
            "poses": [{"id": 4, "translation": tag.t, "quat": tag.quat(), "ambiguity": 0.0}],
        });
        let out = all(&result, &Setting::default());
        assert!(near(
            list(&out, "targetpose_cameraspace"),
            &[0.3, -0.1, 2.0, 0.0, 0.0, 0.0],
            1e-9
        ));
        assert!(near(
            list(&out, "targetpose_robotspace"),
            &[0.3, -0.1, 2.0, 0.0, 0.0, 0.0],
            1e-9
        ));
        // In front of the tag is behind its face: z is negative, as teams' code has it.
        let back = [-0.3, 0.1, -2.0, 0.0, 0.0, 0.0];
        assert!(near(list(&out, "botpose_targetspace"), &back, 1e-9));
        assert!(near(list(&out, "camerapose_targetspace"), &back, 1e-9));
        // The camera 0.2 m ahead of the robot's middle: the robot is further from the tag than the camera.
        let set = Setting {
            mount: mount_from([0.2, 0.0, 0.0, 0.0, 0.0, 0.0]),
            ..Setting::default()
        };
        let out = all(&result, &set);
        assert!(near(
            list(&out, "targetpose_robotspace"),
            &[0.3, -0.1, 2.2, 0.0, 0.0, 0.0],
            1e-9
        ));
    }

    #[test]
    fn a_mount_goes_out_as_it_came_in() {
        let (result, set) = scene();
        let out = all(&result, &set);
        assert!(near(list(&out, "camerapose_robotspace"), &MOUNT, 1e-9));
        // Pitched up, the camera's ahead goes up; a camera on the right is at -y.
        let mount = mount_from([0.0, 0.2, 0.0, 0.0, 30.0, 0.0]);
        let ahead = mount.at([0.0, 0.0, 1.0]);
        assert!(ahead[2] > 0.4 && (ahead[1] + 0.2).abs() < 1e-9, "{ahead:?}");
    }

    #[test]
    fn objects_a_model_found() {
        let result = json!({
            "frame_width": 640, "frame_height": 400,
            "ml": {
                "detections": [
                    {"class_id": 3, "label": "ball", "confidence": 0.8, "bbox": [320.0, 100.0, 420.0, 200.0]},
                    {"class_id": 1, "label": "cone", "confidence": 0.9, "bbox": [0.0, 0.0, 40.0, 40.0]},
                ],
                "classes": [{"class_id": 5, "label": "field", "confidence": 0.7}],
            },
        });
        let out = all(
            &result,
            &Setting {
                lens: Some(LENS),
                ..Setting::default()
            },
        );
        assert_eq!(get(&out, "tdclass"), &Out::Text("ball".into()));
        assert_eq!(get(&out, "tcclass"), &Out::Text("field".into()));
        assert_eq!(one(&out, "tv"), 1.0);
        assert!(
            one(&out, "tx") > 0.0 && one(&out, "ty") > 0.0,
            "right of and above the middle"
        );
        assert!((one(&out, "ta") - 100.0 * 100.0 * 100.0 / (640.0 * 400.0)).abs() < 1e-9);
        let raw = list(&out, "rawdetections");
        assert_eq!(raw.len(), 24);
        assert_eq!(
            &raw[4..12],
            &[320.0, 100.0, 420.0, 100.0, 420.0, 200.0, 320.0, 200.0]
        );
        assert_eq!(list(&out, "t2d")[10], 3.0);
    }

    #[test]
    fn stddevs_come_from_the_solves_covariance() {
        let (mut result, set) = scene();
        assert_eq!(
            *get(&all(&result, &set), "stddevs"),
            Out::None,
            "none said, none made up"
        );
        let mut c = [0.0; 36];
        for i in 3..6 {
            c[7 * i] = 0.01 * 0.01;
        }
        result["robot_pose"]["covariance"] = json!(c.to_vec());
        let devs = list(&all(&result, &set), "stddevs").to_vec();
        assert_eq!(devs.len(), 12);
        for (i, d) in devs.iter().enumerate() {
            let want = if i % 6 < 3 { 0.01 } else { 0.0 };
            assert!((d - want).abs() < 1e-9, "{devs:?}");
        }
        // With the robot's heading, 2° off at most as it is said: MegaTag2 swings about the tags by as much.
        let [_, _, _, roll, pitch, yaw] = ROBOT;
        let set = Setting {
            robot: Some([yaw, pitch, roll]),
            heading_sigma: 2.0,
            ..set
        };
        let devs = list(&all(&result, &set), "stddevs").to_vec();
        assert!((devs[11] - 2.0).abs() < 1e-12, "{devs:?}");
        let across = devs[6].hypot(devs[7]);
        assert!(across > 0.02 && across < 0.4, "{devs:?}");
    }

    #[test]
    fn the_dump_has_what_the_library_reads() {
        let (result, set) = scene();
        assert_eq!(get(&all(&result, &set), "json"), &Out::None);
        let set = Setting { json: true, ..set };
        let Out::Text(text) = get(&all(&result, &set), "json").clone() else {
            panic!("no dump");
        };
        let dump: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(dump["Fiducial"].as_array().unwrap().len(), 2);
        assert_eq!(dump["Fiducial"][1]["fID"], 10);
        assert_eq!(dump["pID"], 2);
        // LimelightHelpers reads `v` as a boolean: Jackson takes it from a whole number only.
        assert_eq!(dump["v"], 1);
        assert!(near(
            &numbers::<6>(&dump["botpose_wpiblue"]).unwrap(),
            &ROBOT,
            1e-6
        ));
    }

    #[test]
    fn what_is_not_a_result_is_not_a_panic() {
        for odd in [
            json!(null),
            json!({"detections": [{"id": -4}, {"id": 1, "corners": [[1]]}, 7]}),
            json!({"frame_width": 0, "detections": "none", "robot_pose": {"valid": true}}),
            json!({"ml": {"detections": [{"bbox": [1, 2]}]}}),
        ] {
            assert_eq!(one(&all(&odd, &Setting::default()), "tv"), 0.0, "{odd}");
        }
    }
}
