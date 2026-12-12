package frc.robot;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import edu.wpi.first.networktables.NetworkTableInstance;
import edu.wpi.first.networktables.NetworkTablesJNI;
import edu.wpi.first.networktables.PubSubOption;
import edu.wpi.first.util.WPIUtilJNI;
import java.io.File;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.*;

/**
 * The robot's side of the `json` dump's cost (limelight-replay --cost): shows the frame with the most tags, then reads
 * as robot code does every 20 ms, the poses and, once the harness writes LL_OUT/read_json, getLatestResults, until it
 * writes LL_OUT/done. For each read of the dump it keeps its size, how long the library took to parse it, and whether
 * the parse failed.
 */
public class LLCost {
  public static void main(String[] args) throws Exception {
    WPIUtilJNI.Helper.setExtractOnStaticLoad(false);
    NetworkTablesJNI.Helper.setExtractOnStaticLoad(false);
    for (String lib : new String[] {"wpiutil", "wpiutiljni", "wpinet", "wpinetjni", "ntcore", "ntcorejni", "wpimath", "wpimathjni"})
      System.loadLibrary(lib);
    Path show = Path.of(System.getenv("LL_SHOW"));
    Path out = Path.of(System.getenv("LL_OUT"));
    JsonNode truth = new ObjectMapper().readTree(new File(System.getenv("LL_TRUTH")));
    var nt = NetworkTableInstance.getDefault();
    nt.startServer(out.resolve("networktables.json").toString(), "127.0.0.1", 0, Integer.parseInt(System.getenv("LL_NT_PORT")));
    var all = new edu.wpi.first.networktables.MultiSubscriber(nt, new String[] {"/limelight/"}, PubSubOption.sendAll(true));
    while (!nt.getTable("limelight").getKeys().contains("hb")) Thread.sleep(50);
    int best = 0;
    JsonNode views = truth.get("views");
    for (int i = 0; i < views.size(); i++)
      if (views.get(i).get("tag_m").size() > views.get(best).get("tag_m").size()) best = i;
    double yaw = views.get(best).get("robot").get(5).asDouble();
    Files.writeString(show, Integer.toString(best));
    System.out.println("showing frame " + best + " with " + views.get(best).get("tag_m").size() + " tags");
    List<Integer> sizes = new ArrayList<>();
    List<Double> parseOn = new ArrayList<>(), parseOff = new ArrayList<>();
    int reads = 0, empty = 0, failed = 0, tags = 0;
    String last = "";
    while (!Files.exists(out.resolve("done"))) {
      LimelightHelpers.SetRobotOrientation("", yaw, 0, 0, 0, 0, 0);
      LimelightHelpers.getBotPoseEstimate_wpiBlue("");
      LimelightHelpers.getBotPoseEstimate_wpiBlue_MegaTag2("");
      // The dump is made only while something reads it: robot code starts reading when the harness says.
      if (!Files.exists(out.resolve("read_json"))) {
        Thread.sleep(20);
        continue;
      }
      String dump = LimelightHelpers.getJSONDump("");
      long t = System.nanoTime();
      var results = LimelightHelpers.getLatestResults("");
      double ms = (System.nanoTime() - t) / 1e6;
      reads++;
      if (dump.isEmpty()) {
        empty++;
        parseOff.add(ms);
      } else {
        sizes.add(dump.length());
        parseOn.add(ms);
        // A parse that fails is cheaper than one that works: count both, so a number is never of the wrong one.
        if (results.error != null && !results.error.isEmpty()) failed++;
        else if (results.targets_Fiducials != null) tags += results.targets_Fiducials.length;
        last = dump;
      }
      Thread.sleep(20);
    }
    Collections.sort(sizes);
    Collections.sort(parseOn);
    Collections.sort(parseOff);
    Map<String, Object> r = new LinkedHashMap<>();
    r.put("frame", best);
    r.put("reads", reads);
    r.put("reads_without_json", empty);
    r.put("parses_failed", failed);
    r.put("tags_parsed", tags);
    r.put("json_bytes_p50", sizes.isEmpty() ? 0 : sizes.get(sizes.size() / 2));
    r.put("json_bytes_max", sizes.isEmpty() ? 0 : sizes.get(sizes.size() - 1));
    r.put("getLatestResults_ms_p50_on", parseOn.isEmpty() ? 0 : parseOn.get(parseOn.size() / 2));
    r.put("getLatestResults_ms_p99_on", parseOn.isEmpty() ? 0 : parseOn.get((int) (parseOn.size() * .99)));
    r.put("getLatestResults_ms_p50_off", parseOff.isEmpty() ? 0 : parseOff.get(parseOff.size() / 2));
    Files.writeString(out.resolve("cost-robot.json"), new ObjectMapper().writerWithDefaultPrettyPrinter().writeValueAsString(r));
    Files.writeString(out.resolve("json-sample.json"), last);
    System.out.println(r);
  }
}
