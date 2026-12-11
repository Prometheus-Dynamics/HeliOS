package org.photonvision.addon;

import org.opencv.calib3d.Calib3d;
import org.opencv.core.Core;
import org.opencv.core.CvType;
import org.opencv.core.Mat;
import org.opencv.core.MatOfPoint2f;
import org.opencv.core.Scalar;
import org.opencv.core.Size;
import org.opencv.imgproc.Imgproc;
import org.opencv.objdetect.Objdetect;
import org.photonvision.common.LoadJNI;

/**
 * A function the adapter does not have, called through PhotonVision's own OpenCV classes on the adapter: nothing is
 * thrown (a throw in PhotonVision's camera thread ends the camera), and what is missing is logged once, however often it
 * is called (run.sh counts the lines). The cases are among those Reflective, Colored Shape, ArUco and Calibration reach.
 */
public class MissingTest {
    static int failed = 0;

    static void check(String what, Runnable call) {
        try {
            for (int i = 0; i < 3; i++) call.run();
            System.out.println("ok    " + what + ": nothing thrown");
        } catch (RuntimeException e) {
            System.out.println("FAIL  " + what + ": " + e);
            failed++;
        }
    }

    public static void main(String[] args) {
        if (!LoadJNI.loadLibraries()) throw new IllegalStateException("PhotonVision's loader failed");
        var picture = new Mat(48, 64, CvType.CV_8UC3, new Scalar(30, 90, 200));
        var mask = new Mat();
        check("Core.inRange", () -> Core.inRange(picture, new Scalar(0, 0, 0), new Scalar(90, 255, 255), mask));
        // Not findContours: OpenCV's own Java converts what it gets back, and an empty result is not of the type it
        // converts, so its wrapper throws (inside a pipeline, where PhotonVision catches it each frame).
        check("Imgproc.HoughCircles", () -> Imgproc.HoughCircles(mask, new Mat(), Imgproc.HOUGH_GRADIENT, 1.0, 10.0));
        check("Objdetect.getPredefinedDictionary", () -> Objdetect.getPredefinedDictionary(Objdetect.DICT_4X4_1000));
        boolean[] found = {true};
        check("Calib3d.findChessboardCorners", () -> found[0] = Calib3d.findChessboardCorners(picture, new Size(7, 7), new MatOfPoint2f()));
        System.out.println((found[0] ? "FAIL  " : "ok    ") + "and a chessboard is not found in it");
        if (found[0]) failed++;
        // OpenCV's Range.all(), which ArUco's pose pipe starts with: on alpha-2.10 it threw and ended the camera.
        check("MatOfPoint2f(Mat), all of its rows", () -> new MatOfPoint2f(new Mat(4, 1, CvType.CV_32FC2)).release());
        // What the adapter has still works after it.
        var grey = new Mat();
        check("Imgproc.cvtColor, which the adapter has", () -> Imgproc.cvtColor(picture, grey, Imgproc.COLOR_BGR2GRAY));
        System.out.println((grey.rows() == 48 && grey.channels() == 1 ? "ok    " : "FAIL  ") + "and it made a grey picture");
        if (grey.rows() != 48) failed++;
        System.exit(failed == 0 ? 0 : 1);
    }
}
