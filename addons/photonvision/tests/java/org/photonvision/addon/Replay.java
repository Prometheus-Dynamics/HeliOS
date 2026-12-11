package org.photonvision.addon;

import io.avaje.jsonb.Jsonb;
import java.io.FileInputStream;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import java.util.zip.GZIPOutputStream;
import javax.imageio.ImageIO;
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
import org.photonvision.vision.pipeline.AprilTagPipelineSettings;
import org.photonvision.vision.pipeline.ArucoPipeline;
import org.photonvision.vision.pipeline.OutputStreamPipeline;
import org.photonvision.vision.pipeline.result.CVPipelineResult;
import org.photonvision.vision.target.TargetModel;
import org.wpilib.math.geometry.Transform3d;
import org.wpilib.vision.apriltag.AprilTagDetector;
import org.wpilib.vision.apriltag.AprilTagFieldLayout;
import org.wpilib.vision.apriltag.AprilTagFields;

/**
 * The add-on's replay: PhotonVision's own AprilTag pipeline, from the jar it runs, on recorded
 * frames, writing what PhotonVision publishes for each (tracked targets, multi-tag result), the
 * AprilTag detector's decision margins, and what it draws on the streamed picture in 2D and in 3D.
 *
 * <p>Run twice on the same frames (tests/replay/run.sh): with the release jar and its own natives
 * ("stock"), and with the add-on's stripped jar and overlay ("adapter"). Nothing here is the
 * add-on's: every class it calls is PhotonVision's or WPILib's, as their server calls them.
 *
 * <pre>java -cp &lt;classes&gt;:&lt;jars&gt; org.photonvision.addon.Replay &lt;label&gt; &lt;out&gt; &lt;truth dir&gt; &lt;field dir&gt;</pre>
 *
 * The working directory is where PhotonVision writes its settings (photonvision_config/).
 */
public final class Replay {
    private Replay() {}

    record Input(String name, int w, int h, byte[] grey) {}

    public static void main(String[] args) throws IOException {
        if (args.length != 4) {
            System.err.println("usage: Replay <label> <out dir> <truth dir> <field image dir>");
            System.exit(2);
        }
        String label = args[0];
        Path out = Path.of(args[1]);
        Path truthDir = Path.of(args[2]);
        Path fieldDir = Path.of(args[3]);
        Files.createDirectories(out);

        if (!LoadJNI.loadLibraries()) throw new IllegalStateException("PhotonVision's loader failed");
        // Which native library answered OpenCV's calls: the adapter has no build information to give.
        String info = org.opencv.core.Core.getBuildInformation();
        String opencv = info == null
                ? "HeliOS adapter"
                : info.lines().map(String::strip).filter(l -> !l.isEmpty()).findFirst().orElse("OpenCV");

        ConfigManager.getInstance().load();
        AprilTagFieldLayout field = AprilTagFieldLayout.loadField(AprilTagFields.k2024Crescendo);
        ConfigManager.getInstance().getConfig().setApriltagFieldLayout(field);

        CameraCalibrationCoefficients coeffs;
        try (var in = new FileInputStream(truthDir.resolve("lifecam_1280.json").toFile())) {
            coeffs = Jsonb.instance().type(CameraCalibrationCoefficients.class).fromJson(in);
        }

        var pipeline = new AprilTagPipeline();
        var settings = pipeline.getSettings();
        settings.tagFamily = AprilTagFamily.kTag36h11;
        settings.targetModel = TargetModel.kAprilTag6p5in_36h11;
        settings.solvePNPEnabled = true;
        settings.doMultiTarget = true;
        settings.doSingleTargetAlways = true;
        settings.outputShouldDraw = false;
        // Every detection kept; the margins are recorded per detection instead.
        settings.decisionMargin = 0;

        // PhotonVision's ArUco pipeline on the same frames: OpenCV's ArUco detector, its sub-pixel refinement, and
        // the square-tag solve, on the 36h11 dictionary.
        var aruco = new ArucoPipeline();
        var arucoSettings = aruco.getSettings();
        arucoSettings.tagFamily = AprilTagFamily.kTag36h11;
        arucoSettings.solvePNPEnabled = true;
        arucoSettings.doMultiTarget = true;
        arucoSettings.doSingleTargetAlways = true;
        arucoSettings.outputShouldDraw = false;

        var drawn = (AprilTagPipelineSettings) settings.clone();
        drawn.outputShouldDraw = true;
        var stream = new OutputStreamPipeline();

        // A detector on its own, for the decision margins the pipeline drops.
        var detector = new AprilTagDetector();
        detector.addFamily("tag36h11");

        var inputs = new ArrayList<Input>();
        List<Path> images;
        try (var list = Files.list(fieldDir)) {
            images = list.filter(p -> p.toString().endsWith(".jpg")).sorted().toList();
        }
        for (Path image : images) {
            var rgb = ImageIO.read(image.toFile());
            int w = rgb.getWidth();
            int h = rgb.getHeight();
            // OpenCV's BGR2GRAY, its 15-bit fixed point (the stock frame provider's conversion; the
            // adapter's color.rs matches it on every colour).
            byte[] grey = new byte[w * h];
            for (int y = 0; y < h; y++) {
                for (int x = 0; x < w; x++) {
                    int p = rgb.getRGB(x, y);
                    int r = (p >> 16) & 0xFF, g = (p >> 8) & 0xFF, b = p & 0xFF;
                    grey[y * w + x] = (byte) ((r * 9798 + g * 19235 + b * 3735 + (1 << 14)) >> 15);
                }
            }
            inputs.add(new Input(image.getFileName().toString().replace(".jpg", ""), w, h, grey));
        }
        for (String line : Files.readAllLines(truthDir.resolve("truth.jsonl"))) {
            if (line.isBlank()) continue;
            String name = line.substring(line.indexOf("\"frame\":\"") + 9, line.indexOf("\",\"camera\""));
            inputs.add(pgm(name, truthDir.resolve(name + ".pgm")));
        }

        var lines = new StringBuilder();
        long seq = 0;
        for (Input input : inputs) {
            var props = new FrameStaticProperties(input.w(), input.h(), 68.5, coeffs);
            Mat greyMat = new Mat(input.h(), input.w(), CvType.CV_8UC1);
            greyMat.put(0, 0, input.grey());

            var margins = new StringBuilder("[");
            for (var d : detector.detect(greyMat)) {
                if (margins.length() > 1) margins.append(',');
                margins.append(
                        String.format(
                                Locale.ROOT,
                                "{\"id\":%d,\"hamming\":%d,\"margin\":%.4f,\"center\":[%.6f,%.6f]}",
                                d.getId(),
                                d.getHamming(),
                                d.getDecisionMargin(),
                                d.getCenterX(),
                                d.getCenterY()));
            }
            margins.append(']');

            var frame =
                    new Frame(
                            seq++, new CVMat(new Mat()), new CVMat(greyMat), FrameThresholdType.GREYSCALE, 0, props);
            CVPipelineResult result = pipeline.run(frame, QuirkyCamera.DefaultCamera);
            var targets = targets(result);
            var arucoFrame =
                    new Frame(
                            seq++, new CVMat(new Mat()), new CVMat(greyMat.clone()), FrameThresholdType.GREYSCALE, 0, props);
            CVPipelineResult arucoResult = aruco.run(arucoFrame, QuirkyCamera.DefaultCamera);
            var arucoTargets = targets(arucoResult);
            String arucoMulti = multi(arucoResult);
            arucoResult.release();
            arucoFrame.release();
            String multi = multi(result);
            lines.append(
                    String.format(
                            "{\"frame\":\"%s\",\"targets\":[%s],\"multi\":%s,\"detections\":%s,\"aruco\":[%s],\"arucoMulti\":%s}%n",
                            input.name(), String.join(",", targets), multi, margins, String.join(",", arucoTargets), arucoMulti));
            for (boolean threeD : new boolean[] {false, true}) {
                drawn.solvePNPEnabled = threeD;
                var picture = greyMat.clone();
                var f = new Frame(seq, new CVMat(new Mat()), new CVMat(picture), FrameThresholdType.GREYSCALE, 0, props);
                stream.process(f, drawn, result.targets);
                byte[] bgr = new byte[input.w() * input.h() * 3];
                f.processedImage.getMat().get(0, 0, bgr);
                // The frame is grey, so a pixel of a colour is one that was drawn: which, a bit a channel.
                byte[] colour = new byte[input.w() * input.h()];
                for (int i = 0; i < colour.length; i++) {
                    byte b = bgr[3 * i], g = bgr[3 * i + 1], r = bgr[3 * i + 2];
                    if (b != g || g != r) colour[i] = (byte) (8 | (b < 0 ? 1 : 0) | (g < 0 ? 2 : 0) | (r < 0 ? 4 : 0));
                }
                var file = out.resolve(label + "-" + input.name() + (threeD ? ".3d.gz" : ".2d.gz"));
                try (var gz = new GZIPOutputStream(Files.newOutputStream(file))) {
                    gz.write(colour);
                }
                f.release();
            }
            result.release();
            greyMat.release();
        }
        Files.writeString(out.resolve(label + ".jsonl"), lines.toString());
        Files.writeString(out.resolve(label + ".opencv.txt"), opencv + "\n");
        detector.close();
        pipeline.release();
        aruco.release();
        System.out.printf("replay %s: %d frames (%s)%n", label, inputs.size(), opencv);
        // ConfigManager's save thread is not a daemon.
        System.exit(0);
    }

    static List<String> targets(CVPipelineResult result) {
        var targets = new ArrayList<String>();
        for (var t : result.targets) {
            var c = t.getTargetCorners();
            targets.add(
                    String.format(
                            Locale.ROOT,
                            "{\"id\":%d,\"corners\":[%s],\"best\":%s,\"alt\":%s,\"ambiguity\":%.9f,\"yaw\":%.6f,\"pitch\":%.6f,\"area\":%.6f}",
                            t.getFiducialId(),
                            String.join(",", c.stream().map(p -> String.format(Locale.ROOT, "%.6f,%.6f", p.x, p.y)).toList()),
                            pose(t.getBestCameraToTarget3d()),
                            pose(t.getAltCameraToTarget3d()),
                            t.getPoseAmbiguity(),
                            t.getYaw(),
                            t.getPitch(),
                            t.getArea()));
        }
        return targets;
    }

    static String multi(CVPipelineResult result) {
        if (result.multiTagResult.isEmpty()) return "null";
        var m = result.multiTagResult.get();
        return String.format(
                Locale.ROOT,
                "{\"pose\":%s,\"ids\":%s,\"reprojErr\":%.6f}",
                pose(m.estimatedPose.best),
                m.fiducialIDsUsed,
                m.estimatedPose.bestReprojErr);
    }

    /** A binary greymap (P5, 8-bit), as the truth frames are written. */
    static Input pgm(String name, Path path) throws IOException {
        byte[] b = Files.readAllBytes(path);
        int[] pos = {0};
        String magic = token(b, pos);
        int w = Integer.parseInt(token(b, pos));
        int h = Integer.parseInt(token(b, pos));
        int max = Integer.parseInt(token(b, pos));
        if (!magic.equals("P5") || max != 255) throw new IOException(path + ": not an 8-bit P5 greymap");
        pos[0]++; // the one whitespace byte after the header
        byte[] grey = new byte[w * h];
        System.arraycopy(b, pos[0], grey, 0, grey.length);
        return new Input(name, w, h, grey);
    }

    private static String token(byte[] b, int[] pos) {
        while (Character.isWhitespace(b[pos[0]]) || b[pos[0]] == '#') {
            if (b[pos[0]] == '#') while (b[pos[0]] != '\n') pos[0]++;
            pos[0]++;
        }
        int start = pos[0];
        while (!Character.isWhitespace(b[pos[0]])) pos[0]++;
        return new String(b, start, pos[0] - start, StandardCharsets.US_ASCII);
    }

    private static String pose(Transform3d t) {
        var q = t.getRotation().getQuaternion();
        return String.format(
                Locale.ROOT,
                "[%.9f,%.9f,%.9f,%.9f,%.9f,%.9f,%.9f]",
                t.getX(),
                t.getY(),
                t.getZ(),
                q.getW(),
                q.getX(),
                q.getY(),
                q.getZ());
    }
}
