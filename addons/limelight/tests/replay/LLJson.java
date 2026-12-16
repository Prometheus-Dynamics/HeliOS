package frc.robot;

import edu.wpi.first.networktables.MultiSubscriber;
import edu.wpi.first.networktables.NetworkTableInstance;
import edu.wpi.first.networktables.NetworkTablesJNI;
import edu.wpi.first.networktables.PubSubOption;
import edu.wpi.first.networktables.StringSubscriber;
import java.io.PrintWriter;
import java.nio.file.Files;
import java.nio.file.Path;

/**
 * Whether `json` follows who reads it, as robot code meets it: this program is the robot's NetworkTables server, and
 * the add-on reaches it through the board's gateway. In turn, 3 s each: nothing reads it; robot code calls stock
 * LimelightHelpers.getLatestResults (on the server's own side, as on a robot) and then lets its entry go; a dashboard
 * subscribes to every topic and goes; one asks only for the topics' names and goes; a client subscribes to the json
 * topic alone and goes. Each step's start is written to json_marks.txt with the time to the millisecond, beside the
 * add-on's own log of when json is read; json_check.py lays them side by side.
 */
public class LLJson {
  static final String LL = "limelight";

  static void show(Path file, int frame) throws Exception {
    Path tmp = file.resolveSibling("show.tmp");
    Files.writeString(tmp, Integer.toString(frame));
    Files.move(tmp, file, java.nio.file.StandardCopyOption.REPLACE_EXISTING, java.nio.file.StandardCopyOption.ATOMIC_MOVE);
  }

  static NetworkTableInstance client(int port, String name) {
    var c = NetworkTableInstance.create();
    c.startClient4(name);
    c.setServer("127.0.0.1", port);
    return c;
  }

  /** The status and content type of GET / with this Host. */
  static String head(int port, String host) {
    try (var s = new java.net.Socket("127.0.0.1", port)) {
      s.setSoTimeout(3000);
      s.getOutputStream().write(("GET / HTTP/1.1\r\nHost: " + host + "\r\nConnection: close\r\n\r\n").getBytes());
      var in = new java.io.BufferedReader(new java.io.InputStreamReader(s.getInputStream()));
      String status = in.readLine(), type = "";
      for (String line; (line = in.readLine()) != null && !line.isEmpty(); )
        if (line.toLowerCase().startsWith("content-type:")) type = line.substring(13).trim();
      return (status == null ? "none" : status.split(" ")[1]) + " " + type;
    } catch (Exception e) {
      return "failed " + e;
    }
  }

  public static void main(String[] args) throws Exception {
    NetworkTablesJNI.Helper.setExtractOnStaticLoad(false);
    for (String lib : new String[] {"wpiutil", "wpiutiljni", "wpinet", "wpinetjni", "ntcore", "ntcorejni", "wpimath", "wpimathjni"})
      System.loadLibrary(lib);
    Path showFile = Path.of(System.getenv("LL_SHOW"));
    Path out = Path.of(System.getenv("LL_OUT"));
    int port = Integer.parseInt(System.getenv("LL_NT_PORT"));
    var nt = NetworkTableInstance.getDefault();
    nt.startServer(out.resolve("networktables.json").toString(), "127.0.0.1", 0, port);
    show(showFile, 0);
    try (PrintWriter marks = new PrintWriter(Files.newBufferedWriter(out.resolve("json_marks.txt")))) {
      java.util.function.Consumer<String> mark = step -> {
        marks.println(step + " " + System.currentTimeMillis());
        marks.flush();
      };
      // The add-on's keys come once it has joined.
      long until = System.currentTimeMillis() + 20000;
      while (nt.getTopicInfo("/" + LL + "/").length == 0 && nt.getTopics("/" + LL + "/").length == 0
          && System.currentTimeMillis() < until)
        Thread.sleep(100);
      Thread.sleep(2000);

      mark.accept("none");
      Thread.sleep(3000);

      mark.accept("helpers");
      int got = 0, calls = 0;
      long end = System.currentTimeMillis() + 3000;
      while (System.currentTimeMillis() < end) {
        var r = LimelightHelpers.getLatestResults(LL);
        calls++;
        if (r != null && r.targets_Fiducials != null && r.targets_Fiducials.length > 0) got++;
        else if (r != null && r.error != null && calls % 20 == 0)
          System.out.println("getLatestResults: " + r.error.substring(0, Math.min(300, r.error.length())));
        Thread.sleep(20);
      }
      System.out.println("getLatestResults: tags in " + got + " of " + calls + " calls");
      marks.println("helpers_results " + got + " " + calls);
      mark.accept("helpers_gone");
      NetworkTablesJNI.releaseEntry(LimelightHelpers.getLimelightNTTableEntry(LL, "json").getHandle());
      Thread.sleep(3000);

      mark.accept("dashboard");
      var dash = client(port, "dashboard");
      var everything = new MultiSubscriber(dash, new String[] {""}, PubSubOption.sendAll(true));
      Thread.sleep(3000);
      mark.accept("dashboard_gone");
      everything.close();
      dash.close();
      Thread.sleep(3000);

      mark.accept("topicsonly");
      var names = client(port, "names");
      var onlyNames = new MultiSubscriber(names, new String[] {""}, PubSubOption.topicsOnly(true));
      Thread.sleep(3000);
      mark.accept("topicsonly_gone");
      onlyNames.close();
      names.close();
      Thread.sleep(2000);

      mark.accept("exact");
      var one = client(port, "exact");
      StringSubscriber json = one.getStringTopic("/" + LL + "/json").subscribe("");
      Thread.sleep(3000);
      System.out.println("exact client's json: " + json.get().length() + " characters");
      mark.accept("exact_gone");
      json.close();
      one.close();
      Thread.sleep(3000);
      mark.accept("end");

      // The camera under a Limelight's network name: its CameraPublisher entry, and its stream at the root of the
      // stream port for that Host (HeliOS's port here is the one its log names).
      var streams = nt.getStringArrayTopic("/CameraPublisher/limelight/streams").subscribe(new String[0]);
      long wait = System.currentTimeMillis() + 5000;
      while (streams.get().length == 0 && System.currentTimeMillis() < wait) Thread.sleep(100);
      marks.println("alias_streams " + String.join(",", streams.get()));
      String log = Files.readString(out.resolve("helios-api.err.log"));
      var m = java.util.regex.Pattern.compile("listening on http://127\\.0\\.0\\.1:(\\d+)").matcher(log);
      if (m.find()) {
        int api = Integer.parseInt(m.group(1));
        marks.println("alias_root " + head(api, "limelight.local:5800"));
        marks.println("other_root " + head(api, "127.0.0.1:" + api));
      }
      marks.flush();
    }
    nt.stopServer();
    System.exit(0);
  }
}
