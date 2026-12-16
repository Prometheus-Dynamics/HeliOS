package org.photonvision.addon;

import java.util.ArrayList;
import java.util.List;
import org.opencv.calib3d.Calib3d;
import org.opencv.core.CvType;
import org.opencv.core.Mat;
import org.opencv.core.MatOfDouble;
import org.opencv.core.MatOfPoint2f;
import org.opencv.core.MatOfPoint3f;
import org.opencv.core.Point;
import org.opencv.core.Point3;
import org.photonvision.common.LoadJNI;
import org.photonvision.estimation.OpenCVHelp;
import org.photonvision.vision.calibration.JsonMatOfDouble;
import org.wpilib.vision.apriltag.AprilTagPoseEstimate;
import org.wpilib.vision.apriltag.AprilTagPoseEstimator;

/**
 * A wide lens through PhotonVision's own calls, on whichever OpenCV the classpath loads: the release jar's ("stock") or
 * the adapter. The lens is the boards' nominal one, an equal-angle fisheye (f 576.6 px at 1280 x 800, centre 639.5,
 * 399.5, about 150 degrees across), given to PhotonVision as OpenCV's rational model, a 1 x 8 row, as an imported or
 * page-made calibration is. Tags of 0.1651 m at 0.64 m and 2 m, across the picture out to its edges, some turned.
 *
 * <ul>
 *   <li>the model: the calibration reproduces the lens (projectPoints with it as a column, which OpenCV's Java reads);
 *   <li>the 3D box: where PhotonVision draws a tag's box floor (Draw3dTargetsPipe for AprilTags: projectPoints with the
 *       calibration's row, then OpenCVHelp.distortPoints), against where the lens puts the tag's corners;
 *   <li>the pose: PhotonVision's AprilTag solve (AprilTagPoseEstimatorPipe: undistortImagePoints with the row, then
 *       the estimator's orthogonal iteration from the detection's homography), against the true pose; gated on the
 *       adapter for tags up to 30 degrees off the axis, recorded beyond and on stock. What is left on the adapter
 *       (1.7 mm and 0.11 degrees at 2 m, 30 degrees off) is PhotonVision's order of things: the detection's half-pixel
 *       origin goes through the undistortion before the estimator takes it off.
 * </ul>
 *
 * <p>Prints "lens ..." lines and fails (exit 1) past a gate.
 */
public class LensTest {
    static final double W = 1280, H = 800, F = 576.6, CX = 639.5, CY = 399.5, SIDE = 0.1651;
    /** The lens as OpenCV's rational model, k1 k2 p1 p2 k3 k4 k5 k6, fitted to the picture's corner (75 degrees). */
    static final double[] RATIONAL = {
        0.734627522, 0.090203981, 0, 0, 0.000934671, 1.067671633, 0.247654146, 0.009325657
    };
    static final double MODEL_PX = 0.05, BOX_PX = 1.0, POSE_MM = 2.0, POSE_DEG = 0.15, POSE_OFF = 30;

    /** Where the equal-angle lens images a point in the camera's frame (x right, y down, z ahead). */
    static Point lens(Point3 p) {
        double r = Math.hypot(p.x, p.y);
        if (r == 0) return new Point(CX, CY);
        double th = Math.atan2(r, p.z);
        return new Point(CX + F * th * p.x / r, CY + F * th * p.y / r);
    }

    static double[][] rotY(double deg) {
        double a = Math.toRadians(deg), c = Math.cos(a), s = Math.sin(a);
        return new double[][] {{c, 0, s}, {0, 1, 0}, {-s, 0, c}};
    }

    static double[][] rotX(double deg) {
        double a = Math.toRadians(deg), c = Math.cos(a), s = Math.sin(a);
        return new double[][] {{1, 0, 0}, {0, c, -s}, {0, s, c}};
    }

    static double[][] mul(double[][] a, double[][] b) {
        double[][] o = new double[3][3];
        for (int i = 0; i < 3; i++) for (int j = 0; j < 3; j++) for (int k = 0; k < 3; k++) o[i][j] += a[i][k] * b[k][j];
        return o;
    }

    /** The 3x3 homography taking (x, y) to (u, v) for four pairs, h33 = 1. */
    static double[] homography(double[][] from, Point[] to) {
        double[][] a = new double[8][9];
        for (int i = 0; i < 4; i++) {
            double x = from[i][0], y = from[i][1], u = to[i].x, v = to[i].y;
            a[2 * i] = new double[] {x, y, 1, 0, 0, 0, -u * x, -u * y, u};
            a[2 * i + 1] = new double[] {0, 0, 0, x, y, 1, -v * x, -v * y, v};
        }
        for (int c = 0; c < 8; c++) {
            int p = c;
            for (int r = c + 1; r < 8; r++) if (Math.abs(a[r][c]) > Math.abs(a[p][c])) p = r;
            double[] t = a[c];
            a[c] = a[p];
            a[p] = t;
            for (int r = 0; r < 8; r++) {
                if (r == c) continue;
                double f = a[r][c] / a[c][c];
                for (int k = c; k < 9; k++) a[r][k] -= f * a[c][k];
            }
        }
        double[] h = new double[9];
        for (int i = 0; i < 8; i++) h[i] = a[i][8] / a[i][i];
        h[8] = 1;
        return h;
    }

    /** The angle between two rotations given as unit quaternions, degrees. */
    static double apart(double[] q, double[] r) {
        double d = Math.abs(q[0] * r[0] + q[1] * r[1] + q[2] * r[2] + q[3] * r[3]);
        return Math.toDegrees(2 * Math.acos(Math.min(1, d)));
    }

    static double[] quaternion(double[][] m) {
        double tr = m[0][0] + m[1][1] + m[2][2], w, x, y, z;
        if (tr > 0) {
            double s = Math.sqrt(tr + 1) * 2;
            w = s / 4; x = (m[2][1] - m[1][2]) / s; y = (m[0][2] - m[2][0]) / s; z = (m[1][0] - m[0][1]) / s;
        } else if (m[0][0] > m[1][1] && m[0][0] > m[2][2]) {
            double s = Math.sqrt(1 + m[0][0] - m[1][1] - m[2][2]) * 2;
            w = (m[2][1] - m[1][2]) / s; x = s / 4; y = (m[0][1] + m[1][0]) / s; z = (m[0][2] + m[2][0]) / s;
        } else if (m[1][1] > m[2][2]) {
            double s = Math.sqrt(1 + m[1][1] - m[0][0] - m[2][2]) * 2;
            w = (m[0][2] - m[2][0]) / s; x = (m[0][1] + m[1][0]) / s; y = s / 4; z = (m[1][2] + m[2][1]) / s;
        } else {
            double s = Math.sqrt(1 + m[2][2] - m[0][0] - m[1][1]) * 2;
            w = (m[1][0] - m[0][1]) / s; x = (m[0][2] + m[2][0]) / s; y = (m[1][2] + m[2][1]) / s; z = s / 4;
        }
        return new double[] {w, x, y, z};
    }

    public static void main(String[] args) {
        if (!LoadJNI.loadLibraries()) throw new IllegalStateException("PhotonVision's loader failed");
        String leg = args.length > 0 ? args[0] : "?";
        // As PhotonVision holds a calibration: JsonMatOfDouble, the distortion a 1 x 8 row.
        Mat k = new JsonMatOfDouble(3, 3, CvType.CV_64FC1, new double[] {F, 0, CX, 0, F, CY, 0, 0, 1}).getAsMatOfDouble();
        MatOfDouble row = new JsonMatOfDouble(1, 8, CvType.CV_64FC1, RATIONAL).getAsMatOfDouble();
        MatOfDouble column = new MatOfDouble(RATIONAL);
        var estimator = new AprilTagPoseEstimator(new AprilTagPoseEstimator.Config(SIDE, F, F, CX, CY));
        double h = SIDE / 2;
        // apriltag's object points, corner by corner, and its homography's tag square for the same corners.
        double[][] obj = {{-h, h, 0}, {h, h, 0}, {h, -h, 0}, {-h, -h, 0}};
        double[][] square = {{-1, 1}, {1, 1}, {1, -1}, {-1, -1}};

        double model = 0, box = 0, mm = 0, deg = 0, mmAll = 0, degAll = 0;
        String boxAt = "", poseAt = "", poseAllAt = "";
        int tags = 0;
        Mat zero = Mat.zeros(3, 1, CvType.CV_64F);
        for (double dist : new double[] {0.64, 2.0}) {
            for (double off = 0; off <= 60; off += 10) {
                for (double around = 0; around < 360; around += (off == 0 ? 360 : 45)) {
                    for (double turn : new double[] {0, 25}) {
                        // The tag's centre `off` degrees from the axis, `around` the axis; facing the camera, then turned.
                        double a = Math.toRadians(off), b = Math.toRadians(around);
                        double[] c = {dist * Math.sin(a) * Math.cos(b), dist * Math.sin(a) * Math.sin(b), dist * Math.cos(a)};
                        double[][] r = mul(mul(rotY(Math.toDegrees(Math.atan2(c[0], c[2]))), rotX(-Math.toDegrees(Math.atan2(c[1], Math.hypot(c[0], c[2]))))), rotY(turn));
                        List<Point3> corners = new ArrayList<>();
                        Point[] seen = new Point[4];
                        boolean inside = true;
                        for (int i = 0; i < 4; i++) {
                            double[] p = new double[3];
                            for (int j = 0; j < 3; j++) p[j] = r[j][0] * obj[i][0] + r[j][1] * obj[i][1] + c[j];
                            corners.add(new Point3(p[0], p[1], p[2]));
                            seen[i] = lens(corners.get(i));
                            inside &= seen[i].x >= 0 && seen[i].x <= W - 1 && seen[i].y >= 0 && seen[i].y <= H - 1;
                        }
                        if (!inside) continue;
                        tags++;
                        String where = String.format("%.2f m, %.0f deg off, %.0f around, turned %.0f", dist, off, around, turn);
                        MatOfPoint3f pts = new MatOfPoint3f(corners.toArray(new Point3[0]));

                        MatOfPoint2f out = new MatOfPoint2f();
                        Calib3d.projectPoints(pts, zero, zero, k, column, out);
                        Point[] modelled = out.toArray();
                        // Draw3dTargetsPipe's box floor for an AprilTag (redistortPoints true).
                        Calib3d.projectPoints(pts, zero, zero, k, row, out, new Mat());
                        List<Point> drawn = OpenCVHelp.distortPoints(out.toList(), k, row);
                        for (int i = 0; i < 4; i++) {
                            model = Math.max(model, Math.hypot(modelled[i].x - seen[i].x, modelled[i].y - seen[i].y));
                            double e = Math.hypot(drawn.get(i).x - seen[i].x, drawn.get(i).y - seen[i].y);
                            if (e > box) { box = e; boxAt = where; }
                        }

                        // AprilTagPoseEstimatorPipe: the detection's corners (apriltag's pixel-corner origin, half a
                        // pixel on from OpenCV's) undistorted with the row, the homography as detected.
                        Point[] detected = new Point[4];
                        for (int i = 0; i < 4; i++) detected[i] = new Point(seen[i].x + 0.5, seen[i].y + 0.5);
                        MatOfPoint2f und = new MatOfPoint2f(detected);
                        Calib3d.undistortImagePoints(und, und, k, row);
                        Point[] u = und.toArray();
                        double[] flat = new double[8];
                        for (int i = 0; i < 4; i++) { flat[2 * i] = u[i].x; flat[2 * i + 1] = u[i].y; }
                        // 40 iterations: AprilTagPipelineSettings.numIterations' default.
                        AprilTagPoseEstimate est = estimator.estimateOrthogonalIteration(homography(square, detected), flat, 40);
                        var pose = est.error1 <= est.error2 ? est.pose1 : est.pose2;
                        double dmm = 1000 * Math.sqrt(Math.pow(pose.getX() - c[0], 2) + Math.pow(pose.getY() - c[1], 2) + Math.pow(pose.getZ() - c[2], 2));
                        var q = pose.getRotation().getQuaternion();
                        double ddeg = apart(new double[] {q.getW(), q.getX(), q.getY(), q.getZ()}, quaternion(r));
                        double undistortPx = 0;
                        for (int i = 0; i < 4; i++) {
                            Point3 p = corners.get(i);
                            undistortPx = Math.max(undistortPx, Math.hypot(u[i].x - 0.5 - (CX + F * p.x / p.z), u[i].y - 0.5 - (CY + F * p.y / p.z)));
                        }
                        if (System.getenv("LENS_TRACE") != null)
                            System.out.printf("trace %s: undistorted corners off %.3f px, pose %.2f mm %.3f deg, errors %.3g %.3g%n", where, undistortPx, dmm, ddeg, est.error1, est.error2);
                        if (off <= POSE_OFF) {
                            if (dmm > mm) { mm = dmm; poseAt = where; }
                            deg = Math.max(deg, ddeg);
                        }
                        if (dmm > mmAll) { mmAll = dmm; degAll = ddeg; poseAllAt = where; }
                    }
                }
            }
        }
        // The pose is the adapter's to get right; stock's is recorded (its solve starts from the detection's distorted
        // homography, and OpenCV's default five undistortion steps fall short beyond about 35 degrees on this lens).
        boolean gatePose = leg.equals("adapter");
        boolean ok = model <= MODEL_PX && box <= BOX_PX && (!gatePose || (mm <= POSE_MM && deg <= POSE_DEG));
        System.out.printf("lens %s: %d tags; the model within %.3f px of the lens (gate %.2f)%n", leg, tags, model, MODEL_PX);
        System.out.printf("lens %s: the 3D box's floor within %.2f px of the tag's corners (gate %.1f), worst at %s%n", leg, box, BOX_PX, boxAt);
        System.out.printf("lens %s: the pose, tags up to %.0f deg off the axis, within %.2f mm and %.3f deg (%s), worst at %s%n",
                leg, POSE_OFF, mm, deg, gatePose ? String.format("gates %.0f mm, %.1f deg", POSE_MM, POSE_DEG) : "recorded", poseAt);
        System.out.printf("lens %s: the pose, every tag: worst %.2f mm (%.3f deg) at %s (recorded)%n", leg, mmAll, degAll, poseAllAt);
        System.out.println("lens " + leg + ": " + (ok ? "ok" : "FAIL"));
        System.exit(ok ? 0 : 1);
    }
}
