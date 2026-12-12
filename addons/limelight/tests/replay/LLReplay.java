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
 * The robot's side of the replay: Limelight's own library, unmodified, reading the add-on's keys while the board is
 * shown each rendered frame in turn (limelight-replay runs this last, with LL_SHOW, LL_TRUTH, LL_OUT, LL_NT_PORT).
 *
 * <p>It is the NetworkTables server, as a robot is. It sets the camera's place on the robot from the truth, then for
 * each frame: shows it, gives the robot's true heading every 20 ms as robot code gives its gyro's, and keeps the
 * newest MegaTag1 and MegaTag2 estimates taken from a frame after the switch. One JSON line a frame goes to
 * LL_OUT/estimates.jsonl. Before any heading is given it checks that MegaTag2 says there is no estimate.
 */
public class LLReplay {
  static final String LL = "";
  static final ObjectMapper JSON = new ObjectMapper();

  static double now() {
    return WPIUtilJNI.now() / 1e6;
  }

  static void show(Path file, int frame) throws Exception {
    Path tmp = file.resolveSibling("show.tmp");
    Files.writeString(tmp, Integer.toString(frame));
    Files.move(tmp, file, java.nio.file.StandardCopyOption.REPLACE_EXISTING, java.nio.file.StandardCopyOption.ATOMIC_MOVE);
  }

  static Map<String, Object> estimate(LimelightHelpers.PoseEstimate e) {
    Map<String, Object> m = new LinkedHashMap<>();
    m.put("valid", LimelightHelpers.validPoseEstimate(e));
    m.put("x", e.pose.getX());
    m.put("y", e.pose.getY());
    m.put("yaw", e.pose.getRotation().getDegrees());
    m.put("tags", e.tagCount);
    m.put("avg_dist", e.avgTagDist);
    m.put("latency_ms", e.latency);
    m.put("ts", e.timestampSeconds);
    List<Integer> ids = new ArrayList<>();
    List<Double> ambiguity = new ArrayList<>();
    if (e.rawFiducials != null)
      for (var f : e.rawFiducials) {
        ids.add(f.id);
        ambiguity.add(f.ambiguity);
      }
    m.put("ids", ids);
    // Each tag's ambiguity as rawfiducials gives it: what teams' usual filter reads.
    m.put("ambiguity", ambiguity);
    return m;
  }

  public static void main(String[] args) throws Exception {
    WPIUtilJNI.Helper.setExtractOnStaticLoad(false);
    NetworkTablesJNI.Helper.setExtractOnStaticLoad(false);
    for (String lib : new String[] {"wpiutil", "wpiutiljni", "wpinet", "wpinetjni", "ntcore", "ntcorejni", "wpimath", "wpimathjni"})
      System.loadLibrary(lib);
    Path showFile = Path.of(System.getenv("LL_SHOW"));
    JsonNode truth = JSON.readTree(new File(System.getenv("LL_TRUTH")));
    Path out = Path.of(System.getenv("LL_OUT"));
    int port = Integer.parseInt(System.getenv("LL_NT_PORT"));
    double hold = Double.parseDouble(System.getProperty("hold", "0.6"));
    double headingError = Double.parseDouble(System.getProperty("heading_error", "0"));
    // Or a gyro off by a draw of N(0, -Dheading_sigma) degrees at each view, as gyros are across matches.
    double headingSigma = Double.parseDouble(System.getProperty("heading_sigma", "0"));
    var draws = new java.util.Random(9143);

    var nt = NetworkTableInstance.getDefault();
    nt.startServer(out.resolve("networktables.json").toString(), "127.0.0.1", 0, port);
    // As robot code's reads do: a server's own side sees a client's topics once it subscribes to them.
    var all = new edu.wpi.first.networktables.MultiSubscriber(nt, new String[] {"/limelight/"},
        edu.wpi.first.networktables.PubSubOption.sendAll(true));
    double t0 = now();
    while (nt.getConnections().length == 0 || !nt.getTable("limelight").getKeys().contains("hb")) {
      if (now() - t0 > 120) {
        System.out.println("FAIL  the board's table never came");
        System.exit(1);
      }
      Thread.sleep(50);
    }
    System.out.printf("ok    the table appears: %.1f s, %d keys%n", now() - t0, nt.getTable("limelight").getKeys().size());
    int failed = 0;

    // The camera's place on the robot, as robot code sets it.
    JsonNode m = truth.get("mount");
    double[] mount = new double[6];
    for (int i = 0; i < 6; i++) mount[i] = m.get(i).asDouble();
    LimelightHelpers.setCameraPose_RobotSpace(LL, mount[0], mount[1], mount[2], mount[3], mount[4], mount[5]);
    t0 = now();
    while (true) {
      double[] got = LimelightHelpers.getLimelightNTDoubleArray(LL, "camerapose_robotspace");
      boolean same = got.length == 6;
      for (int i = 0; same && i < 6; i++) same = Math.abs(got[i] - mount[i]) < 1e-4;
      if (same) {
        System.out.printf("ok    the mount is set: %.2f s%n", now() - t0);
        break;
      }
      if (now() - t0 > 10) {
        System.out.println("FAIL  the mount is set: " + Arrays.toString(got));
        failed++;
        break;
      }
      Thread.sleep(20);
    }

    JsonNode views = truth.get("views");
    // MegaTag2 before any heading: the library must say there is no estimate.
    show(showFile, 0);
    Thread.sleep(1500);
    var noTurn = LimelightHelpers.getBotPoseEstimate_wpiBlue_MegaTag2(LL);
    boolean none = !LimelightHelpers.validPoseEstimate(noTurn);
    System.out.println((none ? "ok    " : "FAIL  ") + "MegaTag2 with no heading is no estimate: tags " + (noTurn == null ? "null" : noTurn.tagCount));
    if (!none) failed++;

    try (PrintWriter w = new PrintWriter(Files.newBufferedWriter(out.resolve("estimates.jsonl")))) {
      for (int i = 0; i < views.size(); i++) {
        JsonNode robot = views.get(i).get("robot");
        // The gyro's heading: the truth, or off by -Dheading_error degrees, as a real gyro drifts.
        double yaw = robot.get(5).asDouble() + headingError + headingSigma * draws.nextGaussian();
        show(showFile, i);
        double switched = now();
        LimelightHelpers.PoseEstimate mt1 = null, mt2 = null;
        double[] devs = new double[0];
        int reads = 0;
        while (now() - switched < hold) {
          LimelightHelpers.SetRobotOrientation(LL, yaw, 0, 0, 0, 0, 0);
          // A frame taken after the switch, and the camera's reader a frame behind: 0.1 s of margin.
          var a = LimelightHelpers.getBotPoseEstimate_wpiBlue(LL);
          var b = LimelightHelpers.getBotPoseEstimate_wpiBlue_MegaTag2(LL);
          if (a != null && a.timestampSeconds > switched + 0.1) {
            mt1 = a;
            devs = LimelightHelpers.getLimelightNTDoubleArray(LL, "stddevs");
          }
          if (b != null && b.timestampSeconds > switched + 0.1) mt2 = b;
          reads++;
          Thread.sleep(20);
        }
        Map<String, Object> line = new LinkedHashMap<>();
        line.put("frame", i);
        line.put("reads", reads);
        line.put("mt1", mt1 == null ? null : estimate(mt1));
        line.put("mt2", mt2 == null ? null : estimate(mt2));
        line.put("stddevs", devs);
        line.put("tv", LimelightHelpers.getTV(LL));
        w.println(JSON.writeValueAsString(line));
        if (i % 20 == 0) System.out.println("frame " + i + "/" + views.size());
      }
    }
    show(showFile, -1);
    System.out.println(failed == 0 ? "ALL OK" : failed + " FAILED");
    System.exit(failed);
  }
}
