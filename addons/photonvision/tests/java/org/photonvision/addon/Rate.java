package org.photonvision.addon;

import io.avaje.jsonb.Jsonb;
import java.io.FileInputStream;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Comparator;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.TreeMap;
import org.opencv.core.CvType;
import org.opencv.core.Mat;
import org.photonvision.common.LoadJNI;
import org.photonvision.common.configuration.ConfigManager;
import org.photonvision.common.dataflow.networktables.NTDataPublisher;
import org.photonvision.vision.apriltag.AprilTagFamily;
import org.photonvision.vision.calibration.CameraCalibrationCoefficients;
import org.photonvision.vision.camera.QuirkyCamera;
import org.photonvision.vision.frame.Frame;
import org.photonvision.vision.frame.FrameStaticProperties;
import org.photonvision.vision.frame.FrameThresholdType;
import org.photonvision.vision.opencv.CVMat;
import org.photonvision.vision.pipe.CVPipe;
import org.photonvision.vision.pipeline.AprilTagPipeline;
import org.photonvision.vision.target.TargetModel;

/**
 * How fast PhotonVision's own AprilTag pipeline goes, and which tags it finds, on recorded grey frames: run with the
 * release jar and its own natives, and with the add-on's. From grey to poses: not the camera, the colour conversion or
 * the streamed picture.
 *
 * <pre>java -cp &lt;classes&gt;:&lt;jars&gt; org.photonvision.addon.Rate &lt;label&gt; &lt;grey frames&gt; &lt;width&gt; &lt;height&gt; &lt;calibration&gt; &lt;16h5 or 36h11&gt; &lt;passes&gt; [poses' file]</pre>
 */
public final class Rate {
    private Rate() {}

    /** The process's CPU time (utime and stime), in ms, of every thread. */
    static double cpuMs() throws IOException {
        String stat = Files.readString(Path.of("/proc/self/stat"));
        String[] f = stat.substring(stat.lastIndexOf(')') + 2).split(" ");
        return (Long.parseLong(f[11]) + Long.parseLong(f[12])) * 10.0;
    }

    /** Each thread's CPU time so far, in ms, by its id and name. */
    static Map<String, Double> threads() throws IOException {
        var out = new TreeMap<String, Double>();
        try (var tasks = Files.newDirectoryStream(Path.of("/proc/self/task"))) {
            for (Path task : tasks) {
                try {
                    String stat = Files.readString(task.resolve("stat"));
                    String[] f = stat.substring(stat.lastIndexOf(')') + 2).split(" ");
                    out.put(task.getFileName() + " " + stat.substring(stat.indexOf('(') + 1, stat.lastIndexOf(')')), (Long.parseLong(f[11]) + Long.parseLong(f[12])) * 10.0);
                } catch (IOException e) {
                    // It ended.
                }
            }
        }
        return out;
    }

    /** Every frame, where the libraries read it as it is: copying it into a Mat would be this test's time. */
    static ByteBuffer frames;

    public static void main(String[] args) throws Exception {
        String label = args[0];
        byte[] bytes = Files.readAllBytes(Path.of(args[1]));
        frames = ByteBuffer.allocateDirect(bytes.length).put(bytes).flip();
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
            // One pass to warm up, which the poses are written from: they are each frame's own.
            for (int i = 0; i < count; i++) {
                run(pipeline, i, w, h, props, seq++);
                if (threeD && args.length > 7) Files.write(Path.of(args[7]), lines(i), StandardOpenOption.CREATE, i == 0 ? StandardOpenOption.TRUNCATE_EXISTING : StandardOpenOption.APPEND);
            }
            poses.clear();
            Arrays.fill(stage, 0);
            var before = threads();
            var pass = new ArrayList<String>();
            double cpu = cpuMs();
            long wall = System.nanoTime();
            long began = wall;
            for (int n = 0; n < took.length; n++) {
                if (n > 0 && n % count == 0) {
                    pass.add(String.format(Locale.ROOT, "%.2f", (System.nanoTime() - began) / 1e6 / count));
                    began = System.nanoTime();
                }
                long t = System.nanoTime();
                var result = run(pipeline, n % count, w, h, props, seq++);
                took[n] = (System.nanoTime() - t) / 1e6;
                for (int id : result) seen.merge(id, 1, Integer::sum);
            }
            double all = (System.nanoTime() - wall) / 1e6;
            cpu = cpuMs() - cpu;
            pass.add(String.format(Locale.ROOT, "%.2f", (System.nanoTime() - began) / 1e6 / count));
            var busy = new TreeMap<Double, String>(Comparator.reverseOrder());
            for (var e : threads().entrySet()) busy.put(e.getValue() - before.getOrDefault(e.getKey(), 0.0), e.getKey());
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
            System.out.printf("stages %s %s %s, ms a frame:", label, args[5], threeD ? "3D" : "2D");
            for (int i = 0; i < stage.length; i++) System.out.printf(Locale.ROOT, " %s %.3f;", STAGES[i], stage[i] / 1e6 / took.length);
            System.out.println();
            System.out.printf("passes %s %s %s: %s ms a frame; CPU ms by thread: ", label, args[5], threeD ? "3D" : "2D", String.join(", ", pass));
            System.out.println(busy.entrySet().stream().limit(6).map(e -> e.getValue() + " " + e.getKey()).toList());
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

    /** The last frame's tags: `frame,id,ambiguity,x,y,z,qw,qx,qy,qz`, camera to tag. */
    static final List<String> last = new ArrayList<>();

    static List<String> lines(int frame) {
        return last.stream().map(l -> frame + "," + l).toList();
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

    /** Where a frame's time goes: what makes it here, what PhotonVision says its pipes took, and the rest of its Java. */
    static final String[] STAGES = {"making the frame", "finding tags", "poses", "PhotonVision's pipeline around them", "publishing", "letting go"};
    static final double[] stage = new double[STAGES.length];

    /** PhotonVision's own publisher of a camera's results, to a NetworkTables nobody reads. */
    static NTDataPublisher publisher;

    /** What the pipeline's tag detection took last, by its own clock. */
    static long finding(AprilTagPipeline pipeline) {
        try {
            var pipe = AprilTagPipeline.class.getDeclaredField("aprilTagDetectionPipe");
            var result = CVPipe.class.getDeclaredField("result");
            pipe.setAccessible(true);
            result.setAccessible(true);
            return ((CVPipe.CVPipeResult<?>) result.get(pipe.get(pipeline))).nanosElapsed;
        } catch (ReflectiveOperationException e) {
            throw new IllegalStateException(e);
        }
    }

    static int[] run(AprilTagPipeline pipeline, int i, int w, int h, FrameStaticProperties props, long seq) {
        if (publisher == null) publisher = new NTDataPublisher("rate", () -> 0, v -> {}, () -> false, v -> {}, () -> -1, v -> {}, () -> true, v -> {});
        var at = new long[5];
        at[0] = System.nanoTime();
        Mat grey = new Mat(h, w, CvType.CV_8UC1, frames.slice(i * w * h, w * h));
        var frame = new Frame(seq, new CVMat(new Mat()), new CVMat(grey), FrameThresholdType.GREYSCALE, 0, props);
        at[1] = System.nanoTime();
        var result = pipeline.run(frame, QuirkyCamera.DefaultCamera);
        at[2] = System.nanoTime();
        publisher.accept(result);
        at[3] = System.nanoTime();
        last.clear();
        for (var t : result.targets) {
            var to = t.getBestCameraToTarget3d().getTranslation();
            var q = t.getBestCameraToTarget3d().getRotation().getQuaternion();
            last.add(String.format(Locale.ROOT, "%d,%.5f,%.5f,%.5f,%.5f,%.6f,%.6f,%.6f,%.6f", t.getFiducialId(), t.getPoseAmbiguity(), to.getX(), to.getY(), to.getZ(), q.getW(), q.getX(), q.getY(), q.getZ()));
            poses.computeIfAbsent(t.getFiducialId(), k -> new ArrayList<>()).add(new double[] {t.getPoseAmbiguity(), to.getX(), to.getY(), to.getZ()});
        }
        int[] ids = result.targets.stream().mapToInt(t -> t.getFiducialId()).toArray();
        long go = System.nanoTime();
        result.release();
        frame.release();
        at[4] = System.nanoTime() - go;
        long find = finding(pipeline);
        long pipes = (long) result.processingNanos;
        long[] each = {at[1] - at[0], find, pipes - find, at[2] - at[1] - pipes, at[3] - at[2], at[4]};
        for (int k = 0; k < each.length; k++) stage[k] += each[k];
        return ids;
    }
}
