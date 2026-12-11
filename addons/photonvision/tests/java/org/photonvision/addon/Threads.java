package org.photonvision.addon;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Comparator;
import java.util.Locale;
import java.util.TreeMap;

/**
 * Which threads of a running PhotonVision the CPU goes to, while it works.
 *
 * <pre>java -cp &lt;classes&gt; org.photonvision.addon.Threads &lt;its process id&gt; &lt;seconds&gt; [frames a second]</pre>
 */
public final class Threads {
    private Threads() {}

    /** Each thread's CPU time so far, in ms, by its id and name. */
    static TreeMap<String, Double> of(String pid) throws IOException {
        var out = new TreeMap<String, Double>();
        try (var tasks = Files.newDirectoryStream(Path.of("/proc", pid, "task"))) {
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

    public static void main(String[] args) throws Exception {
        double fps = args.length > 2 ? Double.parseDouble(args[2]) : 0;
        var before = of(args[0]);
        long began = System.nanoTime();
        Thread.sleep((long) (Double.parseDouble(args[1]) * 1000));
        double took = (System.nanoTime() - began) / 1e9;
        // Threads of one name together, without the numbers that tell them apart.
        var by = new TreeMap<String, double[]>();
        double all = 0;
        for (var e : of(args[0]).entrySet()) {
            double ms = e.getValue() - before.getOrDefault(e.getKey(), 0.0);
            var sum = by.computeIfAbsent(e.getKey().replaceFirst("^\\d+ ", "").replaceAll("[ #_-]*\\d+$", ""), k -> new double[2]);
            sum[0] += ms;
            sum[1]++;
            all += ms;
        }
        System.out.printf(Locale.ROOT, "threads: %.3f cores over %.1f s%s%n", all / 1000 / took, took, fps > 0 ? String.format(Locale.ROOT, ", %.2f ms a frame at %.1f", all / took / fps, fps) : "");
        by.entrySet().stream().filter(e -> e.getValue()[0] > 0).sorted(Comparator.comparingDouble(e -> -e.getValue()[0])).forEach(e -> System.out.printf(
                Locale.ROOT, "  %-16s x%-3.0f %.3f cores%s%n", e.getKey(), e.getValue()[1], e.getValue()[0] / 1000 / took,
                fps > 0 ? String.format(Locale.ROOT, ", %.3f ms a frame", e.getValue()[0] / took / fps) : ""));
    }
}
