package frc.robot;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import edu.wpi.first.networktables.NetworkTableInstance;
import edu.wpi.first.networktables.NetworkTablesJNI;
import edu.wpi.first.util.WPIUtilJNI;
import java.io.File;
import java.io.PrintWriter;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.*;

/**
 * The robot's side of a drive (limelight-replay with a drive's truth and its IMU, `--imu`): Limelight's own library,
 * unmodified, as robot code on a moving robot uses it.
 *
 * <p>It sets the camera's mount, then waits disabled for `-Dwait` seconds with the robot at the drive's start: IMU
 * mode 1, giving its gyro's heading every 20 ms (seeding the board's), as Limelight says to. Then it sets the mode
 * of `-Dmode` (0 to 4) and `-Dalpha`, starts the drive (the harness plays the frames at their own times and the
 * board's IMU with them) and, every 20 ms, gives its gyro's heading (the truth then, off by `-Dheading_error` degrees
 * and drifting by `-Dheading_drift` degrees a second) and reads MegaTag1 and MegaTag2. Each new estimate is matched to
 * the frame it was taken from by its timestamp, and written to LL_OUT/estimates.jsonl as LLReplay writes them, with
 * how far its timestamp is from that frame's (ms).
 */
public class LLDrive {
  static final String LL = "";
  static final ObjectMapper JSON = new ObjectMapper();

  static void say(Path file, String what) throws Exception {
    Path tmp = file.resolveSibling("show.tmp");
    Files.writeString(tmp, what);
    Files.move(tmp, file, java.nio.file.StandardCopyOption.REPLACE_EXISTING, java.nio.file.StandardCopyOption.ATOMIC_MOVE);
  }

  /** The truth's heading (degrees, unwrapped) at drive time t (s), between the frames either side. */
  static double headingAt(double[] t, double[] yaw, double at) {
    if (at <= t[0]) return yaw[0];
    for (int i = 1; i < t.length; i++)
      if (at <= t[i]) return yaw[i - 1] + (yaw[i] - yaw[i - 1]) * (at - t[i - 1]) / (t[i] - t[i - 1]);
    return yaw[yaw.length - 1];
  }

  public static void main(String[] args) throws Exception {
    WPIUtilJNI.Helper.setExtractOnStaticLoad(false);
    NetworkTablesJNI.Helper.setExtractOnStaticLoad(false);
    for (String lib : new String[] {"wpiutil", "wpiutiljni", "wpinet", "wpinetjni", "ntcore", "ntcorejni", "wpimath", "wpimathjni"})
      System.loadLibrary(lib);
    Path show = Path.of(System.getenv("LL_SHOW"));
    JsonNode truth = JSON.readTree(new File(System.getenv("LL_TRUTH")));
    Path out = Path.of(System.getenv("LL_OUT"));
    int port = Integer.parseInt(System.getenv("LL_NT_PORT"));
    int mode = Integer.parseInt(System.getProperty("mode", "0"));
    double alpha = Double.parseDouble(System.getProperty("alpha", "0.001"));
    double wait = Double.parseDouble(System.getProperty("wait", "5"));
    double headingError = Double.parseDouble(System.getProperty("heading_error", "0"));
    double headingDrift = Double.parseDouble(System.getProperty("heading_drift", "0"));

    JsonNode views = truth.get("views");
    int n = views.size();
    double[] tb = new double[n], yaw = new double[n];
    for (int i = 0; i < n; i++) {
      tb[i] = views.get(i).get("t_board").asDouble();
      double y = views.get(i).get("robot").get(5).asDouble();
      if (i > 0) {
        double d = y - yaw[i - 1];
        d = ((d + 180) % 360 + 360) % 360 - 180;
        y = yaw[i - 1] + d;
      }
      yaw[i] = y;
    }

    var nt = NetworkTableInstance.getDefault();
    nt.startServer(out.resolve("networktables.json").toString(), "127.0.0.1", 0, port);
    var all = new edu.wpi.first.networktables.MultiSubscriber(nt, new String[] {"/limelight/"},
        edu.wpi.first.networktables.PubSubOption.sendAll(true));
    // NetworkTables' time (µs) against the board's clock (CLOCK_MONOTONIC, as System.nanoTime here).
    long ntMinusMono = WPIUtilJNI.now() - System.nanoTime() / 1000;
    long start = System.nanoTime();
    say(show, "0");
    while (!nt.getTable("limelight").getKeys().contains("hb")) {
      if (System.nanoTime() - start > 120e9) {
        System.out.println("FAIL  the board's table never came");
        System.exit(1);
      }
      Thread.sleep(50);
    }
    JsonNode m = truth.get("mount");
    LimelightHelpers.setCameraPose_RobotSpace(LL, m.get(0).asDouble(), m.get(1).asDouble(), m.get(2).asDouble(),
        m.get(3).asDouble(), m.get(4).asDouble(), m.get(5).asDouble());

    // Disabled at the start: mode 1, the gyro's heading every 20 ms.
    LimelightHelpers.SetIMUMode(LL, 1);
    LimelightHelpers.SetIMUAssistAlpha(LL, alpha);
    long until = System.nanoTime() + (long) (wait * 1e9);
    while (System.nanoTime() < until) {
      LimelightHelpers.SetRobotOrientation(LL, yaw[0] + headingError, 0, 0, 0, 0, 0);
      Thread.sleep(20);
    }
    double[] imu = LimelightHelpers.getLimelightNTDoubleArray(LL, "imu");
    System.out.println("seeded: imu " + Arrays.toString(imu));
    LimelightHelpers.SetIMUMode(LL, mode);
    say(show, "drive");
    Path t0File = out.resolve("drive_t0");
    while (!Files.exists(t0File)) Thread.sleep(5);
    Thread.sleep(5);
    long t0 = Long.parseLong(Files.readString(t0File).trim());

    Map<Integer, Map<String, Object>> lines = new TreeMap<>();
    double lastA = -1, lastB = -1;
    Path done = out.resolve("drive_done");
    long endAfter = -1;
    while (true) {
      double t = (System.nanoTime() - t0) / 1e9;
      double gyro = headingAt(tb, yaw, t) + headingError + headingDrift * Math.max(0, t);
      LimelightHelpers.SetRobotOrientation(LL, gyro, 0, 0, 0, 0, 0);
      var a = LimelightHelpers.getBotPoseEstimate_wpiBlue(LL);
      var b = LimelightHelpers.getBotPoseEstimate_wpiBlue_MegaTag2(LL);
      for (var pair : List.of(Map.entry("mt1", Optional.ofNullable(a)), Map.entry("mt2", Optional.ofNullable(b)))) {
        var e = pair.getValue().orElse(null);
        if (e == null || e.tagCount == 0) continue;
        double last = pair.getKey().equals("mt1") ? lastA : lastB;
        if (e.timestampSeconds == last) continue;
        if (pair.getKey().equals("mt1")) lastA = e.timestampSeconds; else lastB = e.timestampSeconds;
        // The frame it was taken from: the board's time of its timestamp.
        double mono = e.timestampSeconds - ntMinusMono / 1e6;
        double since = mono - t0 / 1e9;
        int k = 0;
        for (int i = 1; i < n; i++) if (Math.abs(tb[i] - since) < Math.abs(tb[k] - since)) k = i;
        Map<String, Object> line = lines.computeIfAbsent(k, kk -> {
          Map<String, Object> l = new LinkedHashMap<>();
          l.put("frame", kk);
          l.put("mt1", null);
          l.put("mt2", null);
          return l;
        });
        Map<String, Object> est = LLReplay.estimate(e);
        est.put("frame_off_ms", 1000 * (since - tb[k]));
        line.put(pair.getKey(), est);
        line.put("tv", true);
        line.put("stddevs", LimelightHelpers.getLimelightNTDoubleArray(LL, "stddevs"));
        line.put("imu", LimelightHelpers.getLimelightNTDoubleArray(LL, "imu"));
        line.put("gyro", gyro);
      }
      if (endAfter < 0 && Files.exists(done)) endAfter = System.nanoTime() + 500_000_000L;
      if (endAfter > 0 && System.nanoTime() > endAfter) break;
      Thread.sleep(20);
    }
    try (PrintWriter w = new PrintWriter(Files.newBufferedWriter(out.resolve("estimates.jsonl")))) {
      for (var line : lines.values()) w.println(JSON.writeValueAsString(line));
    }
    System.out.printf("drive: mode %d, %d frames with an estimate of %d%n", mode, lines.size(), n);
    System.out.println("ALL OK");
  }
}
