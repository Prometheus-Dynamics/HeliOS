import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Locale;
import java.util.TreeMap;
import java.util.TreeSet;
import org.photonvision.PhotonCamera;
import org.photonvision.PhotonPoseEstimator;
import org.photonvision.common.LoadJNI;
import org.photonvision.targeting.PhotonPipelineResult;
import org.wpilib.hardware.hal.HAL;
import org.wpilib.math.geometry.Transform3d;
import org.wpilib.networktables.MultiSubscriber;
import org.wpilib.networktables.NetworkTableInstance;
import org.wpilib.networktables.PubSubOption;
import org.wpilib.system.Timer;
import org.wpilib.vision.apriltag.AprilTagFieldLayout;
import org.wpilib.vision.apriltag.AprilTagFields;

/**
 * A robot's side of PhotonVision: robot code on stock PhotonLib, unmodified, with the robot's NetworkTables server. It
 * reads a board's PhotonVision as a robot's loop does, every 20 ms, and prints what it got.
 *
 * <p>PhotonLib is the release's own jar; WPILib and its native libraries are those in PhotonVision's release jar for
 * this PC. The board's PhotonVision must be set to this PC as its NetworkTables server, and nothing else on this PC may
 * be one (port 5810).
 *
 * <pre>javac -cp photonlib.jar:photonvision.jar Robot.java; java -cp .:photonlib.jar:photonvision.jar Robot &lt;seconds&gt; [address to listen on] [field]</pre>
 */
public class Robot {
    static int failed = 0;

    static void check(String what, boolean ok, Object got) {
        System.out.println((ok ? "ok    " : "FAIL  ") + what + ": " + got);
        if (!ok) failed++;
    }

    interface Ask {
        boolean yes();
    }

    static double until(double seconds, Ask ask) throws Exception {
        long start = System.nanoTime();
        while ((System.nanoTime() - start) / 1e9 < seconds) {
            if (ask.yes()) return (System.nanoTime() - start) / 1e9;
            Thread.sleep(5);
        }
        return -1;
    }

    static String spread(List<Double> ms) {
        Collections.sort(ms);
        int n = ms.size();
        return String.format(Locale.ROOT, "median %.1f ms, p99 %.1f, longest %.1f", ms.get(n / 2), ms.get((int) (n * .99)), ms.get(n - 1));
    }

    public static void main(String[] args) throws Exception {
        double seconds = args.length > 0 ? Double.parseDouble(args[0]) : 20;
        String listen = args.length > 1 ? args[1] : "0.0.0.0";
        var field = AprilTagFieldLayout.loadField(args.length > 2 ? AprilTagFields.valueOf(args[2]) : AprilTagFields.kDefaultField);
        if (!LoadJNI.loadLibraries()) throw new IllegalStateException("WPILib's native libraries did not load");
        HAL.initialize(500, 0);
        var nt = NetworkTableInstance.getDefault();
        nt.startServer("", listen, "", 5810);
        double t = until(120, () -> nt.getConnections().length > 0);
        check("the board joins", t >= 0, String.format("%.1f s", t));
        // Only to learn the cameras' names, which a team's code has written in it.
        new MultiSubscriber(nt, new String[] {"/photonvision/"}, PubSubOption.TOPICS_ONLY);
        t = until(30, () -> !cameras().isEmpty());
        if (t < 0) {
            check("a camera appears", false, nt.getTopicInfo("/photonvision/").length + " topics");
            System.exit(1);
        }
        Thread.sleep(1000);
        var names = cameras();
        System.out.println("cameras " + names);
        for (String name : names) read(name, seconds, field);
        System.out.println(failed == 0 ? "ALL OK" : failed + " FAILED");
        System.exit(failed == 0 ? 0 : 1);
    }

    /** The cameras whose results PhotonVision publishes. */
    static TreeSet<String> cameras() {
        var out = new TreeSet<String>();
        for (var topic : NetworkTableInstance.getDefault().getTopicInfo("/photonvision/")) {
            String[] parts = topic.name.split("/");
            if (parts.length == 4 && parts[3].equals("rawBytes")) out.add(parts[2]);
        }
        return out;
    }

    static void read(String name, double seconds, AprilTagFieldLayout field) throws Exception {
        // As a team's code has it.
        var camera = new PhotonCamera(name);
        var poses = new PhotonPoseEstimator(field, new Transform3d());

        double t = until(10, camera::isConnected);
        check(name + ": PhotonLib calls it connected", t >= 0, String.format("%.1f s", t));
        check(name + ": time is in step with the robot's", until(20, () -> {
            var r = camera.getAllUnreadResults();
            return !r.isEmpty() && r.get(r.size() - 1).metadata.timeSinceLastPong < 2_000_000;
        }) >= 0, "");
        camera.getAllUnreadResults();
        var ages = new ArrayList<Double>();
        var latency = new ArrayList<Double>();
        var gaps = new ArrayList<Double>();
        var ids = new TreeMap<Integer, Integer>();
        int results = 0, withTargets = 0, loops = 0, multi = 0, missed = 0, corners = 0, tags = 0, posed = 0, robotPoses = 0, fieldPoses = 0;
        long lastSequence = -1, lastCapture = -1;
        PhotonPipelineResult shown = null;
        double start = Timer.getMonotonicTimestamp();
        while (Timer.getMonotonicTimestamp() - start < seconds) {
            var unread = camera.getAllUnreadResults();
            double now = Timer.getMonotonicTimestamp();
            for (var r : unread) {
                results++;
                ages.add((now - r.getTimestampSeconds()) * 1e3);
                latency.add(r.metadata.getLatencyMillis());
                if (lastSequence >= 0) {
                    missed += (int) (r.metadata.sequenceID - lastSequence - 1);
                    gaps.add((r.metadata.captureTimestampMicros - lastCapture) / 1e3);
                }
                lastSequence = r.metadata.sequenceID;
                lastCapture = r.metadata.captureTimestampMicros;
                if (r.hasTargets()) {
                    withTargets++;
                    shown = r;
                }
                for (var target : r.getTargets()) {
                    tags++;
                    ids.merge(target.getFiducialId(), 1, Integer::sum);
                    if (target.getDetectedCorners().size() == 4) corners++;
                    if (target.getBestCameraToTarget().getTranslation().getNorm() > 0.05) posed++;
                }
                if (r.getMultiTagResult().isPresent()) multi++;
                if (poses.estimateCoprocMultiTagPose(r).isPresent()) fieldPoses++;
                if (poses.estimateLowestAmbiguityPose(r).isPresent()) robotPoses++;
            }
            loops++;
            Thread.sleep(20);
        }
        double took = Timer.getMonotonicTimestamp() - start;
        check(name + ": results a second", results > 5 * took, String.format(Locale.ROOT, "%.1f (%d in %.1f s, %d loops; %d missed)", results / took, results, took, loops, missed));
        if (results < 2) return;
        check(name + ": a result's age when robot code reads it", Collections.min(ages) > 0 && Collections.max(ages) < 1000, spread(ages));
        System.out.println("      " + name + ": from picture to publishing, " + spread(latency));
        System.out.println("      " + name + ": from one picture to the next, " + spread(gaps));
        check(name + ": results with tags", withTargets > 0, withTargets + " of " + results + ", tags by id " + ids);
        check(name + ": every tag has its four corners", corners == tags, corners + " of " + tags);
        System.out.println("      " + name + ": tags with a pose " + posed + " of " + tags + "; multi-tag results " + multi + " of " + results
            + "; PhotonPoseEstimator's robot pose, from one tag " + robotPoses + ", from several " + fieldPoses);
        System.out.println("      " + name + ": lens matrix " + (camera.getCameraMatrix().isPresent() ? "given" : "none (not calibrated)") + ", pipeline " + camera.getPipelineIndex());
        if (shown != null) {
            for (var target : shown.getTargets()) {
                System.out.printf(Locale.ROOT, "      tag %d: yaw %.2f pitch %.2f area %.3f skew %.1f ambiguity %.3f, camera to tag %s%n", target.getFiducialId(),
                    target.getYaw(), target.getPitch(), target.getArea(), target.getSkew(), target.getPoseAmbiguity(), target.getBestCameraToTarget().getTranslation());
            }
        }
        // Commands.
        camera.setDriverMode(true);
        t = until(5, camera::getDriverMode);
        check(name + ": driver mode on from robot code", t >= 0, String.format("%.2f s", t));
        camera.setDriverMode(false);
        t = until(5, () -> !camera.getDriverMode());
        check(name + ": and off", t >= 0, String.format("%.2f s", t));
        camera.getAllUnreadResults();
        t = until(5, () -> camera.getAllUnreadResults().stream().anyMatch(PhotonPipelineResult::hasTargets));
        check(name + ": tags come again after it", t >= 0, String.format("%.2f s", t));
        camera.close();
    }
}
