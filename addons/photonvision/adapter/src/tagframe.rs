//! The one place that knows how Eidos's AprilTag-family corners sit against the AprilTag
//! library's (and so WPILib's and PhotonVision's).
//!
//! At Eidos rev 13bd9366 the AprilTag families are in OpenCV's marker orientation, a half turn from
//! the AprilTag library's printed orientation: on a tag printed upright, Eidos's corner 0 is the
//! printed bottom-right, and the AprilTag library's corner 0 (`p[0]`, tag coordinates (-1, +1)) is
//! the printed bottom-left, Eidos's corner 1. Eidos is turning its AprilTag families to the AprilTag
//! library's orientation; at that rev [`EIDOS_HALF_TURN`] becomes `false` (or this module calls
//! Eidos's own helper) and nothing else changes.
//!
//! Poses need nothing here: the AprilTag stand-in lays the AprilTag library's corners onto Eidos's
//! object points itself (`apriltag::estimate`), so its poses are in the AprilTag library's frame
//! whatever Eidos's detection orientation. The guard across the move is the truth replay
//! (`tests/replay`): tags rendered by the AprilTag library at known poses, stock PhotonVision and
//! the adapter each checked against the truth.

/// Whether Eidos's AprilTag-family orientation is a half turn from the AprilTag library's.
pub const EIDOS_HALF_TURN: bool = true;

/// The AprilTag library's corner `i` is Eidos's detected corner `EIDOS_CORNER_OF_APRILTAG[i]`.
pub const EIDOS_CORNER_OF_APRILTAG: [usize; 4] = if EIDOS_HALF_TURN { [1, 0, 3, 2] } else { [3, 2, 1, 0] };

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_corner_map_is_a_permutation() {
        let mut seen = [false; 4];
        for j in EIDOS_CORNER_OF_APRILTAG {
            seen[j] = true;
        }
        assert!(seen.iter().all(|s| *s));
    }
}
