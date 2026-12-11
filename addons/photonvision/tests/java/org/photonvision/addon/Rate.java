package org.photonvision.addon;

import io.avaje.jsonb.Jsonb;
import java.io.FileInputStream;
import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Locale;
import java.util.TreeMap;
import org.opencv.core.CvType;
import org.opencv.core.Mat;
import org.photonvision.common.LoadJNI;
import org.photonvision.common.configuration.ConfigManager;
import org.photonvision.vision.apriltag.AprilTagFamily;
import org.photonvision.vision.calibration.CameraCalibrationCoefficients;
import org.photonvision.vision.camera.QuirkyCamera;
import org.photonvision.vision.frame.Frame;
import org.photonvision.vision.frame.FrameStaticProperties;
import org.photonvision.vision.frame.FrameThresholdType;
import org.photonvision.vision.opencv.CVMat;
import org.photonvision.vision.pipeline.AprilTagPipeline;
import org.photonvision.vision.target.TargetModel;

/**
 * How fast PhotonVision's own AprilTag pipeline goes, and which tags it finds, on recorded grey frames: run with the
 * release jar and its own natives, and with the add-on's. From grey to poses: not the camera, the colour conversion or
 * the streamed picture.
 *
 * <pre>java -cp &lt;classes&gt;:&lt;jars&gt; org.photonvision.addon.Rate &lt;label&gt; &lt;grey frames&gt; &lt;width&gt; &lt;height&gt; &lt;calibration&gt; &lt;16h5 or 36h11&gt; &lt;passes&gt;</pre>
 */
public final class Rate {
    private Rate() {}

    /** The process's CPU time (utime and stime), in ms, of every thread. */
    static double cpuMs() throws IOException {
        String stat = Files.readString(Path.of("/proc/self/stat"));
        String[] f = stat.substring(stat.lastIndexOf(')') + 2).split(" ");
        return (Long.parseLong(f[11]) + Long.parseLong(f[12])) * 10.0;
    }

    public static void main(String[] args) throws Exception {
        String label = args[0];
        byte[] bytes = Files.readAllBytes(Path.of(args[1]));
        int w = Integer.parseInt(args[2]);
        int h = Integer.parseInt(args[3]);
        boolean small = args[5].equals("16h5");
        int passes = Integer.parseInt(args[6]);
        if (!LoadJNI.loadLibraries()) throw new IllegalStateException("PhotonVision's loader failed");
        ConfigManager.getInstance().load();
        CameraCalibrationCoefficients coeffs;
        try (var in = new FileInputStream(args[4])) {
            coeffs = Jsonb.instance().type(CameraCalibrationCoefficients.class).fromJson(in);
        }
        var props = new FrameStaticProperties(w, h, 68.5, coeffs);
        int count = bytes.length / (w * h);
        for (boolean threeD : new boolean[] {false, true}) {
            // PhotonVision's own defaults, but for the family.
            var pipeline = new AprilTagPipeline();
            var settings = pipeline.getSettings();
            settings.tagFamily = small ? AprilTagFamily.kTag16h5 : AprilTagFamily.kTag36h11;
            settings.targetModel = TargetModel.kAprilTag6p5in_36h11;
            settings.solvePNPEnabled = threeD;
            var seen = new TreeMap<Integer, Integer>();
            var took = new double[count * passes];
            long seq = 0;
            // One pass to warm up.
            for (int i = 0; i < count; i++) run(pipeline, bytes, i, w, h, props, seq++);
            poses.clear();
            double cpu = cpuMs();
            long wall = System.nanoTime();
            for (int n = 0; n < took.length; n++) {
                long t = System.nanoTime();
                var result = run(pipeline, bytes, n % count, w, h, props, seq++);
                took[n] = (System.nanoTime() - t) / 1e6;
                for (int id : result) seen.merge(id, 1, Integer::sum);
            }
            double all = (System.nanoTime() - wall) / 1e6;
            cpu = cpuMs() - cpu;
            Arrays.sort(took);
            System.out.printf(
                    Locale.ROOT,
                    "rate %s %s %s %dx%d: %.1f frames/s, %.2f ms a frame (median %.2f, p99 %.2f), CPU %.2f ms a frame, %d frames, threads %d, cpus %d%n",
                    label,
                    args[5],
                    threeD ? "3D" : "2D",
                    w,
                    h,
                    1e3 * took.length / all,
                    all / took.length,
                    took[took.length / 2],
                    took[(int) (took.length * 0.99)],
                    cpu / took.length,
                    took.length,
                    settings.threads,
                    Runtime.getRuntime().availableProcessors());
            System.out.printf("tags %s %s %s: %s of %d frames%n", label, args[5], threeD ? "3D" : "2D", seen, took.length);
            for (var e : poses.entrySet()) {
                var all3 = e.getValue();
                System.out.printf(
                        Locale.ROOT,
                        "pose %s %s tag %d: ambiguity median %.4f, over 0.2 in %d of %d; camera to tag x %s y %s z %s%n",
                        label,
                        args[5],
                        e.getKey(),
                        median(all3, 0),
                        all3.stream().filter(v -> v[0] > 0.2).count(),
                        all3.size(),
                        spread(all3, 1),
                        spread(all3, 2),
                        spread(all3, 3));
            }
            poses.clear();
        }
        System.exit(0);
    }

    /** Ambiguity, x, y and z of each tag's pose. */
    static final TreeMap<Integer, List<double[]>> poses = new TreeMap<>();

    static double median(List<double[]> v, int i) {
        return v.stream().mapToDouble(a -> a[i]).sorted().skip(v.size() / 2).findFirst().orElse(0);
    }

    static String spread(List<double[]> v, int i) {
        var s = v.stream().mapToDouble(a -> a[i]).sorted().toArray();
        return String.format(Locale.ROOT, "%.3f (%.3f to %.3f)", s[s.length / 2], s[s.length / 20], s[s.length - 1 - s.length / 20]);
    }

    static int[] run(AprilTagPipeline pipeline, byte[] bytes, int i, int w, int h, FrameStaticProperties props, long seq) {
        Mat grey = new Mat(h, w, CvType.CV_8UC1);
        grey.put(0, 0, Arrays.copyOfRange(bytes, i * w * h, (i + 1) * w * h));
        var frame = new Frame(seq, new CVMat(new Mat()), new CVMat(grey), FrameThresholdType.GREYSCALE, 0, props);
        var result = pipeline.run(frame, QuirkyCamera.DefaultCamera);
        for (var t : result.targets) {
            var at = t.getBestCameraToTarget3d().getTranslation();
            poses.computeIfAbsent(t.getFiducialId(), k -> new ArrayList<>()).add(new double[] {t.getPoseAmbiguity(), at.getX(), at.getY(), at.getZ()});
        }
        int[] ids = result.targets.stream().mapToInt(t -> t.getFiducialId()).toArray();
        result.release();
        frame.release();
        return ids;
    }
}
