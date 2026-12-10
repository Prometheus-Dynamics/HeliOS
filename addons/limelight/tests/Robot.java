package frc.robot;

import edu.wpi.first.networktables.*;
import edu.wpi.first.util.WPIUtilJNI;
import java.util.*;

/**
 * A robot's side of the Limelight library, unmodified: the NT server, then reads and commands, printed.
 *
 * Run by hand against a board with the add-on, its NetworkTables server set to this PC (`board.nt4.set`): put
 * LimelightHelpers.java (github.com/LimelightVision/limelightlib-wpijava) beside it and compile and run it with
 * WPILib's wpiutil, wpinet, ntcore, wpimath and Jackson jars and their natives on `java.library.path`.
 * Arguments: seconds to read for, then two slots to switch between.
 */
public class Robot {
    static int failed = 0;
    static void check(String what, boolean ok, Object got) {
        System.out.println((ok ? "ok    " : "FAIL  ") + what + ": " + got);
        if (!ok) failed++;
    }
    interface Ask { boolean yes(); }
    static double until(double seconds, Ask ask) throws Exception {
        long start = System.nanoTime();
        while ((System.nanoTime() - start) / 1e9 < seconds) {
            if (ask.yes()) return (System.nanoTime() - start) / 1e9;
            Thread.sleep(5);
        }
        return -1;
    }
    public static void main(String[] args) throws Exception {
        WPIUtilJNI.Helper.setExtractOnStaticLoad(false);
        NetworkTablesJNI.Helper.setExtractOnStaticLoad(false);
        for (String lib : new String[] {"wpiutil", "wpiutiljni", "wpinet", "wpinetjni", "ntcore", "ntcorejni", "wpimath", "wpimathjni"})
            System.loadLibrary(lib);
        double seconds = args.length > 0 ? Double.parseDouble(args[0]) : 20;
        int slotA = args.length > 1 ? Integer.parseInt(args[1]) : 0, slotB = args.length > 2 ? Integer.parseInt(args[2]) : -1;
        NetworkTableInstance nt = NetworkTableInstance.getDefault();
        nt.startServer("networktables.json", "0.0.0.0", 0, 5810);
        String ll = "";  // robot code that names no camera
        var all = new MultiSubscriber(nt, new String[] {"/limelight/"}, PubSubOption.sendAll(true));
        double t = until(60, () -> nt.getConnections().length > 0);
        check("the board joins", t >= 0, t + " s");
        t = until(20, () -> NetworkTableInstance.getDefault().getTable("limelight").getKeys().contains("hb"));
        check("the table appears", t >= 0, t + " s, " + nt.getTable("limelight").getKeys().size() + " keys");
        System.out.println("keys  " + new TreeSet<>(nt.getTable("limelight").getKeys()));
        check("MegaTag2 with no turn is no estimate", !LimelightHelpers.validPoseEstimate(LimelightHelpers.getBotPoseEstimate_wpiBlue_MegaTag2(ll)), nt.getTable("limelight").getEntry("botpose_orb_wpiblue").getDoubleArray(new double[]{1}).length);
        // Rates and times, with the robot's turn written every 20 ms as robot code does.
        var hb = nt.getTable("limelight").getDoubleTopic("hb").subscribe(-1, PubSubOption.sendAll(true), PubSubOption.pollStorage(4000));
        Thread.sleep(300); hb.readQueue();
        List<Double> ages = new ArrayList<>(); int mega = 0, loops = 0; double last = -1, lat = 0;
        long start = System.nanoTime(); List<Long> stamps = new ArrayList<>();
        while ((System.nanoTime() - start) / 1e9 < seconds) {
            LimelightHelpers.SetRobotOrientation(ll, 30 + Math.sin(loops / 50.0), 0, 0, 0, 0, 0);
            var est = LimelightHelpers.getBotPoseEstimate_wpiBlue(ll);
            double now = WPIUtilJNI.now() / 1e6;
            if (est.timestampSeconds > 0 && est.timestampSeconds != last) { ages.add((now - est.timestampSeconds) * 1000); last = est.timestampSeconds; lat = est.latency; }
            if (nt.getTable("limelight").getEntry("botpose_orb_wpiblue").getDoubleArray(new double[0]).length > 0) mega++;
            loops++;
            for (var v : hb.readQueue()) stamps.add(v.serverTime);
            Thread.sleep(20);
        }
        Collections.sort(ages);
        double hz = stamps.size() < 2 ? 0 : (stamps.size() - 1) / ((stamps.get(stamps.size() - 1) - stamps.get(0)) / 1e6);
        List<Long> gaps = new ArrayList<>(); for (int i = 1; i < stamps.size(); i++) gaps.add(stamps.get(i) - stamps.get(i - 1)); Collections.sort(gaps);
        check("hb, frames a second", hz > 20, String.format("%.1f/s, gap p50 %.2f ms p99 %.2f max %.2f", hz, q(gaps, .5), q(gaps, .99), q(gaps, 1)));
        if (!ages.isEmpty()) check("a pose's age when robot code reads it", ages.get(ages.size() / 2) > 0 && ages.get(ages.size() / 2) < 100,
            String.format("p50 %.1f ms, p99 %.1f, max %.1f; its latency %.1f ms", ages.get(ages.size() / 2), ages.get((int) (ages.size() * .99)), ages.get(ages.size() - 1), lat));
        check("MegaTag2 with the turn given", mega > loops / 2, mega + " of " + loops);
        check("t2d", LimelightHelpers.getT2DArray(ll).length == 17, Arrays.toString(LimelightHelpers.getT2DArray(ll)));
        var est = LimelightHelpers.getBotPoseEstimate_wpiBlue(ll);
        System.out.println("tv " + LimelightHelpers.getTV(ll) + " tid " + LimelightHelpers.getFiducialID(ll) + " tx " + LimelightHelpers.getTX(ll) + " ty " + LimelightHelpers.getTY(ll) + " ta " + LimelightHelpers.getTA(ll) + " pipe " + LimelightHelpers.getCurrentPipelineIndex(ll) + " " + LimelightHelpers.getCurrentPipelineType(ll)
            + "\npose " + est.pose + " tags " + est.tagCount + " valid " + LimelightHelpers.validPoseEstimate(est) + "\nraw " + LimelightHelpers.getRawFiducials(ll).length + " " + Arrays.toString(LimelightHelpers.getTargetPose_CameraSpace(ll)));
        // Commands.
        LimelightHelpers.setCameraPose_RobotSpace(ll, 0.3, 0.1, 0.5, 0, 15, 5);
        double[] want = {0.3, 0.1, 0.5, 0, 15, 5};
        t = until(5, () -> near(nt.getTable("limelight").getEntry("camerapose_robotspace").getDoubleArray(new double[6]), want));
        check("the mount is set", t >= 0, t + " s " + Arrays.toString(nt.getTable("limelight").getEntry("camerapose_robotspace").getDoubleArray(new double[6])));
        if (slotB >= 0) {
            for (int slot : new int[] {slotB, slotA}) {
                LimelightHelpers.setPipelineIndex(ll, slot); int s = slot;
                t = until(20, () -> LimelightHelpers.getCurrentPipelineIndex(ll) == s);
                check("pipeline " + slot, t >= 0, t + " s");
            }
            LimelightHelpers.setPipelineIndex(ll, 9); Thread.sleep(2000);
            check("an empty slot switches nothing", LimelightHelpers.getCurrentPipelineIndex(ll) == slotA, LimelightHelpers.getCurrentPipelineIndex(ll));
        }
        for (int i = 0; i < 4; i++) { if (i == 0) LimelightHelpers.setLEDMode_ForceOn(ll); if (i == 1) LimelightHelpers.setLEDMode_ForceBlink(ll); if (i == 2) LimelightHelpers.setLEDMode_ForceOff(ll); if (i == 3) LimelightHelpers.setLEDMode_PipelineControl(ll); Thread.sleep(2000); }
        LimelightHelpers.SetFiducialIDFiltersOverride(ll, new int[] {1, 2}); LimelightHelpers.setPriorityTagID(ll, 2); Thread.sleep(500);
        LimelightHelpers.SetFiducialIDFiltersOverride(ll, new int[] {}); LimelightHelpers.setPriorityTagID(ll, -1); Thread.sleep(500);
        System.out.println(failed == 0 ? "ALL OK" : failed + " FAILED");
        System.exit(failed);
    }
    static double q(List<Long> l, double p) { return l.isEmpty() ? 0 : l.get(Math.min(l.size() - 1, (int) (l.size() * p))) / 1000.0; }
    static boolean near(double[] a, double[] b) { for (int i = 0; i < 6; i++) if (a.length != 6 || Math.abs(a[i] - b[i]) > 1e-6) return false; return true; }
}
