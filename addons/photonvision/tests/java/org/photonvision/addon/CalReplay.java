package org.photonvision.addon;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import javax.imageio.ImageIO;
import org.opencv.core.CvType;
import org.opencv.core.Mat;
import org.photonvision.common.LoadJNI;
import org.photonvision.common.configuration.ConfigManager;
import org.photonvision.vision.camera.QuirkyCamera;
import org.photonvision.vision.frame.Frame;
import org.photonvision.vision.frame.FrameStaticProperties;
import org.photonvision.vision.frame.FrameThresholdType;
import org.photonvision.vision.opencv.CVMat;
import org.photonvision.vision.pipeline.Calibrate3dPipeline;
import org.photonvision.vision.pipeline.UICalibrationData;

/**
 * PhotonVision's own calibration pipeline, as its page drives it (a snapshot of each frame, then the calibration),
 * on rendered boards (tests/calibration/render.py): what it found and solved, one JSON line a board type.
 *
 * <p>CalReplay &lt;label&gt; &lt;out dir&gt; &lt;rendered dir&gt;
 */
public class CalReplay {
    public static void main(String[] args) {
        // PhotonVision's threads outlive a failure in main: end the process either way.
        try {
            run(args);
        } catch (Throwable t) {
            t.printStackTrace();
            System.exit(1);
        }
        System.exit(0);
    }

    private static void run(String[] args) throws IOException {
        String label = args[0];
        Path out = Path.of(args[1]);
        Path in = Path.of(args[2]);
        Files.createDirectories(out);
        if (!LoadJNI.loadLibraries()) throw new IllegalStateException("PhotonVision's loader failed");
        ConfigManager.getInstance().load();

        var lines = new StringBuilder();
        for (var type : new UICalibrationData.BoardType[] {UICalibrationData.BoardType.CHESSBOARD, UICalibrationData.BoardType.CHARUCOBOARD}) {
            String dir = type == UICalibrationData.BoardType.CHESSBOARD ? "chessboard" : "charuco";
            List<Path> images;
            try (var list = Files.list(in.resolve(dir))) {
                images = list.filter(p -> p.toString().endsWith(".png")).sorted().toList();
            }
            var pipeline = new Calibrate3dPipeline();
            var s = pipeline.getSettings();
            s.boardType = type;
            // render.py's boards, in squares: not square, so width and height cannot be taken one for the other.
            boolean chess = type == UICalibrationData.BoardType.CHESSBOARD;
            s.boardWidth = chess ? 9 : 8;
            s.boardHeight = chess ? 7 : 6;
            // mrcal is not on the add-on: OpenCV's solve on both legs.
            s.useMrCal = false;
            long seq = 0;
            int w = 0, h = 0;
            var found = new ArrayList<String>();
            for (Path image : images) {
                var picture = ImageIO.read(image.toFile());
                w = picture.getWidth();
                h = picture.getHeight();
                byte[] bgr = new byte[w * h * 3];
                for (int y = 0; y < h; y++) {
                    for (int x = 0; x < w; x++) {
                        byte g = (byte) (picture.getRGB(x, y) & 0xFF);
                        int i = 3 * (y * w + x);
                        bgr[i] = g;
                        bgr[i + 1] = g;
                        bgr[i + 2] = g;
                    }
                }
                var color = new Mat(h, w, CvType.CV_8UC3);
                color.put(0, 0, bgr);
                var props = new FrameStaticProperties(w, h, 70, null);
                int before = pipeline.foundCornersList.size();
                pipeline.takeSnapshot();
                var result = pipeline.run(new Frame(seq++, new CVMat(color), new CVMat(new Mat()), FrameThresholdType.NONE, 0, props), QuirkyCamera.DefaultCamera);
                result.release();
                if (pipeline.foundCornersList.size() > before) found.add("\"" + image.getFileName() + "\"");
            }
            Path saved = Files.createTempDirectory(out, label + "-" + dir);
            var cal = pipeline.tryCalibration(saved);
            String solved = "null";
            if (cal != null) {
                var views = new ArrayList<String>();
                var points = new ArrayList<String>();
                for (var o : cal.observations) {
                    var view = new ArrayList<String>();
                    for (var q : o.locationInImageSpace) view.add(String.format(Locale.ROOT, "[%.5f,%.5f]", q.x, q.y));
                    var object = new ArrayList<String>();
                    for (var q : o.locationInObjectSpace) object.add(String.format(Locale.ROOT, "[%.6f,%.6f,%.6f]", q.x, q.y, q.z));
                    var used = new ArrayList<String>();
                    for (boolean u : o.cornersUsed) used.add(Boolean.toString(u));
                    points.add("{\"name\":\"" + o.snapshotName + "\",\"points\":[" + String.join(",", view) + "],\"object\":["
                            + String.join(",", object) + "],\"used\":[" + String.join(",", used) + "]}");
                    double sum = 0;
                    for (var e : o.reprojectionErrors) sum += e.x * e.x + e.y * e.y;
                    views.add(String.format(Locale.ROOT, "%.6f", Math.sqrt(sum / Math.max(1, o.reprojectionErrors.size()))));
                }
                solved = String.format(
                        Locale.ROOT,
                        "{\"K\":%s,\"D\":%s,\"viewRms\":[%s],\"views\":[%s]}",
                        java.util.Arrays.toString(cal.cameraIntrinsics.data),
                        java.util.Arrays.toString(cal.distCoeffs.data),
                        String.join(",", views),
                        String.join(",", points));
            }
            lines.append(String.format("{\"board\":\"%s\",\"width\":%d,\"height\":%d,\"found\":[%s],\"solved\":%s}%n", dir, w, h, String.join(",", found), solved));
            pipeline.finishCalibration();
            pipeline.release();
        }
        Files.writeString(out.resolve(label + ".jsonl"), lines.toString());
        System.out.print(lines);
    }
}
