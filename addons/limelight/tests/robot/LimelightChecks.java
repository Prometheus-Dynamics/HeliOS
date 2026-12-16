package frc.robot;

import java.util.*;
import org.wpilib.networktables.DoubleArraySubscriber;
import org.wpilib.networktables.DoubleSubscriber;
import org.wpilib.networktables.NetworkTable;
import org.wpilib.networktables.NetworkTableInstance;
import org.wpilib.networktables.NetworkTablesJNI;
import org.wpilib.networktables.PubSubOption;
import org.wpilib.networktables.StringArrayPublisher;
import org.wpilib.networktables.StringPublisher;
import org.wpilib.system.Timer;

/**
 * The Limelight add-on's checks on a robot controller, with Limelight's own library: call {@code periodic()} from
 * robotPeriodic. It runs once, a step at a time, never blocking the loop, and prints each check as "ok" or "FAIL"
 * and the same lines on NetworkTables (/LimelightChecks/lines, /LimelightChecks/result).
 *
 * <p>What it needs of the board: the add-on running with this table, pipelines in slots {@code slotA} and {@code
 * slotB} and none in {@code empty}, and tags in view for the filter and priority checks. It leaves the board as it
 * found it: the mount it reads first is put back, the pipeline ends on {@code slotA}, the lights on the pipeline's
 * own, the filter and priority cleared.
 *
 * <p>Not checked here, as the robot program sends the robot's turn from its first loop: that MegaTag2 gives no
 * estimate before it has one (the PC test, Robot.java beside this file, checks it).
 *
 * <p>Limelight's library as Limelight ships it (v1.14, written for WPILib 2026): on 2027 only its imports are renamed
 * to compile, until Limelight ships a 2027 version. These checks compare with what that library computes from the
 * keys, not with what anyone thinks it should: a result's age is measured from NetworkTables' own times, and
 * timestampSeconds is checked to be what the library makes of the key and its time.
 *
 * <p>WPILib 2027's package names; for 2026, {@code org.wpilib.networktables} is {@code edu.wpi.first.networktables} and {@code
 * PubSubOption.SEND_ALL} is {@code PubSubOption.sendAll(true)}.
 */
public class LimelightChecks {
  private final String ll;
  private final int slotA, slotB, empty;
  private final NetworkTable table;
  private final List<String> lines = new ArrayList<>();
  private final StringArrayPublisher linesOut;
  private final StringPublisher resultOut;
  private final DoubleSubscriber hb;
  private int failed, step, loops;
  private double stepStart = -1;
  private int beats;
  private final List<Double> ages = new ArrayList<>();
  private final DoubleArraySubscriber botpose;
  /** NetworkTables' clock: its reading and System.nanoTime() at the first step, to learn its unit. */
  private long ntAt = -1, nanoAt;
  private double ntPerMs;
  private int stockSame, stockRead;
  private double[] mountBefore;
  private final double[] mountTest = {0.3, 0.1, 0.5, 0, 15, 5};
  private final Set<Integer> seenIds = new TreeSet<>();
  private int filterBad, filterSeen, priorityBad, prioritySeen, chosen = -1;
  private int[] filter;
  private boolean done;

  public LimelightChecks(String ll) {
    this(ll, 0, 1, 2);
  }

  public LimelightChecks(String ll, int slotA, int slotB, int empty) {
    this.ll = ll;
    this.slotA = slotA;
    this.slotB = slotB;
    this.empty = empty;
    var nt = NetworkTableInstance.getDefault();
    table = nt.getTable(ll);
    linesOut = nt.getStringArrayTopic("/LimelightChecks/lines").publish();
    resultOut = nt.getStringTopic("/LimelightChecks/result").publish();
    resultOut.set("running");
    hb = table.getDoubleTopic("hb").subscribe(-1, PubSubOption.SEND_ALL, PubSubOption.pollStorage(4000));
    botpose = table.getDoubleArrayTopic("botpose_wpiblue").subscribe(new double[0]);
  }

  /** The robot's clock, for the steps' own timing. */
  private static double now() {
    return Timer.getTimestamp();
  }

  private void check(String what, boolean ok, Object got) {
    String line = (ok ? "ok    " : "FAIL  ") + what + ": " + got;
    System.out.println("LimelightChecks " + line);
    lines.add(line);
    linesOut.set(lines.toArray(new String[0]));
    if (!ok) failed++;
  }

  private void note(String line) {
    System.out.println("LimelightChecks " + line);
    lines.add(line);
    linesOut.set(lines.toArray(new String[0]));
  }

  /** Seconds since the step began. */
  private double inStep() {
    if (stepStart < 0) stepStart = now();
    return now() - stepStart;
  }

  private void next() {
    step++;
    stepStart = -1;
  }

  private static boolean near(double[] a, double[] b) {
    if (a.length != 6 || b.length != 6) return false;
    for (int i = 0; i < 6; i++) if (Math.abs(a[i] - b[i]) > 1e-4) return false;
    return true;
  }

  private static double q(List<? extends Number> l, double p) {
    if (l.isEmpty()) return Double.NaN;
    List<Double> s = new ArrayList<>();
    for (Number n : l) s.add(n.doubleValue());
    Collections.sort(s);
    return s.get(Math.min(s.size() - 1, (int) (s.size() * p)));
  }

  /** Where the board says the camera sits: the key the add-on sends back. */
  private double[] mount() {
    return LimelightHelpers.getLimelightNTDoubleArray(ll, "camerapose_robotspace");
  }

  private int tid() {
    return (int) LimelightHelpers.getFiducialID(ll);
  }

  /** One step of the checks; call every loop. */
  public void periodic() {
    if (done) return;
    loops++;
    boolean first = stepStart < 0;
    double t = inStep();
    switch (step) {
      case 0 -> { // The add-on's table, over the robot's own NetworkTables server.
        if (table.getKeys().contains("hb")) {
          check("the table appears", true, String.format("%.1f s, %d keys", t, table.getKeys().size()));
          note("keys  " + new TreeSet<>(table.getKeys()));
          hb.readQueue();
          next();
        } else if (t > 60) {
          check("the table appears", false, "nothing in 60 s: is the board's NetworkTables set to this team?");
          finish();
        }
      }
      case 1 -> { // Results for 10 s: their rate, their age at robot code, what they say.
        beats += hb.readQueue().length;
        if (ntAt < 0) {
          ntAt = NetworkTablesJNI.now();
          nanoAt = System.nanoTime();
        }
        var est = LimelightHelpers.getBotPoseEstimate_wpiBlue(ll);
        var raw = botpose.getAtomic();
        if (raw.value.length > 6) {
          // The age from NetworkTables' own times: now less the key's time, in the clock's own unit (learnt against
          // System.nanoTime: microseconds on 2026, nanoseconds on 2027), plus the latency the key says.
          if (t > 2) {
            ntPerMs = (NetworkTablesJNI.now() - ntAt) / ((System.nanoTime() - nanoAt) / 1e6);
            ages.add((NetworkTablesJNI.now() - raw.timestamp) / ntPerMs + raw.value[6]);
          }
          // What the stock library makes of the same sample: its own formula (v1.14), as it is.
          if (est.timestampSeconds != 0 && Math.abs(est.latency - raw.value[6]) < 1e-9) {
            stockRead++;
            double stock = (raw.timestamp / 1000000.0) - (raw.value[6] / 1000.0);
            if (Math.abs(stock - est.timestampSeconds) < 1e-9) stockSame++;
          }
        }
        for (var f : LimelightHelpers.getRawFiducials(ll)) seenIds.add(f.id);
        if (t >= 10) {
          double hz = beats / t;
          check("results a second", hz > 20, String.format("%.1f/s", hz));
          check("a result's age at robot code", !ages.isEmpty() && q(ages, .5) > 0 && q(ages, .5) < 100,
              String.format("p50 %.1f ms, p99 %.1f ms, of %d reads (NetworkTables' clock: %.0f a ms)",
                  q(ages, .5), q(ages, .99), ages.size(), ntPerMs));
          check("timestampSeconds is what Limelight's library computes from the key", stockRead > 0 && stockSame == stockRead,
              String.format("%d of %d reads", stockSame, stockRead));
          check("t2d", LimelightHelpers.getT2DArray(ll).length == 17, Arrays.toString(LimelightHelpers.getT2DArray(ll)));
          var mt2 = LimelightHelpers.getBotPoseEstimate_wpiBlue_MegaTag2(ll);
          var mt1 = LimelightHelpers.getBotPoseEstimate_wpiBlue(ll);
          note(String.format("tv %b tid %d tx %.2f ty %.2f ta %.3f pipe %.0f %s; tags seen %s",
              LimelightHelpers.getTV(ll), tid(), LimelightHelpers.getTX(ll), LimelightHelpers.getTY(ll),
              LimelightHelpers.getTA(ll), LimelightHelpers.getCurrentPipelineIndex(ll),
              LimelightHelpers.getCurrentPipelineType(ll), seenIds));
          note("MegaTag1 " + mt1.pose + " tags " + mt1.tagCount + " valid " + LimelightHelpers.validPoseEstimate(mt1));
          note("MegaTag2 " + mt2.pose + " tags " + mt2.tagCount + " valid " + LimelightHelpers.validPoseEstimate(mt2));
          double[] devs = table.getEntry("stddevs").getDoubleArray(new double[0]);
          note("stddevs " + Arrays.toString(devs));
          next();
        }
      }
      case 2 -> { // The mount: set, read back, put back as it was. The board keeps it, so the old one goes back.
        if (first) {
          mountBefore = mount();
          note("mount before " + Arrays.toString(mountBefore));
          LimelightHelpers.setCameraPose_RobotSpace(ll, mountTest[0], mountTest[1], mountTest[2], mountTest[3], mountTest[4], mountTest[5]);
        } else if (near(mount(), mountTest)) {
          check("the mount is set", true, String.format("%.2f s", t));
          next();
        } else if (t > 5) {
          check("the mount is set", false, Arrays.toString(mount()));
          next();
        }
      }
      case 3 -> {
        double[] m = mountBefore;
        if (first) {
          if (m.length == 6) LimelightHelpers.setCameraPose_RobotSpace(ll, m[0], m[1], m[2], m[3], m[4], m[5]);
        } else if (m.length != 6 || near(mount(), m)) {
          check("the mount is put back", m.length == 6, String.format("%.2f s", t));
          next();
        } else if (t > 5) {
          check("the mount is put back", false, Arrays.toString(mount()));
          next();
        }
      }
      case 4, 5 -> { // Pipelines by slot: to B, then back to A.
        int slot = step == 4 ? slotB : slotA;
        if (first) LimelightHelpers.setPipelineIndex(ll, slot);
        else if (LimelightHelpers.getCurrentPipelineIndex(ll) == slot) {
          check("pipeline " + slot, true, String.format("%.2f s", t));
          next();
        } else if (t > 20) {
          check("pipeline " + slot, false, "getpipe is " + LimelightHelpers.getCurrentPipelineIndex(ll));
          next();
        }
      }
      case 6 -> { // An empty slot changes nothing.
        if (first) LimelightHelpers.setPipelineIndex(ll, empty);
        else if (t > 2) {
          check("an empty slot switches nothing", LimelightHelpers.getCurrentPipelineIndex(ll) == slotA,
              "getpipe is " + LimelightHelpers.getCurrentPipelineIndex(ll));
          LimelightHelpers.setPipelineIndex(ll, slotA);
          next();
        }
      }
      case 7 -> { // The lights: on, blinking, off, then the pipeline's own; 2 s each, to be looked at.
        int at = (int) (t / 2);
        if (first) note("the lights: on, blinking, off, the pipeline's own, 2 s each");
        if (at == 0) LimelightHelpers.setLEDMode_ForceOn(ll);
        else if (at == 1) LimelightHelpers.setLEDMode_ForceBlink(ll);
        else if (at == 2) LimelightHelpers.setLEDMode_ForceOff(ll);
        else {
          LimelightHelpers.setLEDMode_PipelineControl(ll);
          next();
        }
      }
      case 8 -> { // Only the filter's tags count: two of the tags seen, and the second has priority.
        if (first) {
          List<Integer> ids = new ArrayList<>(seenIds);
          if (ids.size() < 2) {
            note("filter and priority not checked: fewer than two tags were seen " + seenIds);
            step = 9;
            stepStart = -1;
            return;
          }
          filter = new int[] {ids.get(0), ids.get(1)};
          chosen = ids.get(1);
          LimelightHelpers.SetFiducialIDFiltersOverride(ll, filter);
          LimelightHelpers.setPriorityTagID(ll, chosen);
        } else if (t > 1) { // A second for the board to take it, then 3 s looked at.
          for (var f : LimelightHelpers.getRawFiducials(ll)) {
            filterSeen++;
            if (f.id != filter[0] && f.id != filter[1]) filterBad++;
            if (f.id == chosen) {
              prioritySeen++;
              if (tid() != chosen) priorityBad++;
            }
          }
          if (t > 4) {
            check("only the filter's tags " + Arrays.toString(filter), filterSeen > 0 && filterBad == 0,
                filterBad + " of " + filterSeen + " outside it");
            check("tid is the priority tag " + chosen, prioritySeen > 0 && priorityBad == 0,
                priorityBad + " of " + prioritySeen + " not it");
            next();
          }
        }
      }
      case 9 -> {
        if (first) {
          LimelightHelpers.SetFiducialIDFiltersOverride(ll, new int[0]);
          LimelightHelpers.setPriorityTagID(ll, -1);
        } else if (t > 0.5) {
          finish();
        }
      }
      default -> finish();
    }
  }

  private void finish() {
    done = true;
    String result = failed == 0 ? "ALL OK" : failed + " FAILED";
    note(result);
    resultOut.set(result);
  }

  /** Whether the checks have ended, and how many failed. */
  public boolean done() {
    return done;
  }

  public int failed() {
    return failed;
  }
}
