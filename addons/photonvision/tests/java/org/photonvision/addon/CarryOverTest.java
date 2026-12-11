package org.photonvision.addon;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;
import org.photonvision.common.configuration.CameraConfiguration;
import org.photonvision.vision.camera.PVCameraInfo;
import org.photonvision.vision.pipeline.DriverModePipelineSettings;
import org.wpilib.vision.camera.UsbCameraInfo;

/** Which imported camera is given which of the board's. Needs no camera and no native library. */
public class CarryOverTest {
    static int failed = 0;

    static void check(String what, Object want, Object got) {
        boolean ok = want.equals(got);
        System.out.println((ok ? "ok    " : "FAIL  ") + what + (ok ? "" : ": " + got + ", not " + want));
        if (!ok) failed++;
    }

    static CameraConfiguration saved(String name, int vendor, int product, String... paths) {
        return new CameraConfiguration(name, PVCameraInfo.fromUsbCameraInfo(new UsbCameraInfo(0, paths[0], name, paths, vendor, product)));
    }

    /** A camera as stock has it: in some port, of some serial number. */
    static CameraConfiguration stock(String name, int vendor, int product, String serial) {
        return saved(name, vendor, product, "/dev/video0", "/dev/v4l/by-path/platform-fc800000.usb-usb-0:1.3:1.0-video-index0",
            "/dev/v4l/by-id/usb-Maker_Camera" + (serial.isEmpty() ? "" : "_" + serial) + "-video-index0");
    }

    /** What each saved camera's path is after. */
    static Map<String, String> after(List<CameraConfiguration> saved, List<String> board, Map<String, CarryOver.Device> devices) {
        CarryOver.give(saved, board.stream().map(p -> new UsbCameraInfo(0, p, p, new String[] {p}, 0, 0)).toArray(UsbCameraInfo[]::new), devices, i -> 2);
        var out = new TreeMap<String, String>();
        for (var s : saved) out.put(s.uniqueName, s.matchedCameraInfo.path());
        return out;
    }

    static List<CameraConfiguration> list(CameraConfiguration... s) {
        return new ArrayList<>(List.of(s));
    }

    public static void main(String[] args) throws Exception {
        // A board's tree of USB devices: a camera on the second controller, behind a hub.
        Path tree = Files.createTempDirectory(Path.of(args[0]), "usb");
        for (String[] d : new String[][] {{"xhci-hcd.1/usb3", "3-1"}, {"xhci-hcd.1/usb3/3-1", "3-1.2"}}) {
            Path at = Files.createDirectories(tree.resolve("sys").resolve(d[0]).resolve(d[1]));
            Files.writeString(at.resolve("idVendor"), "0c45\n");
            Files.writeString(at.resolve("idProduct"), d[1].equals("3-1") ? "0001\n" : "6366\n");
            if (d[1].equals("3-1.2")) Files.writeString(at.resolve("serial"), "UC762\n");
            Files.createDirectories(tree.resolve("bus"));
            Files.createSymbolicLink(tree.resolve("bus").resolve(d[1]), at);
        }
        Files.createSymbolicLink(tree.resolve("bus").resolve("usb3"), tree.resolve("sys/xhci-hcd.1/usb3"));
        Files.createSymbolicLink(tree.resolve("bus").resolve("3-1.2:1.0"), tree.resolve("sys"));
        var found = CarryOver.devices(tree.resolve("bus"));
        check("the board's USB devices", Map.of("xhci-hcd-1-1", new CarryOver.Device(0xc45, 1, ""), "xhci-hcd-1-1-2", new CarryOver.Device(0xc45, 0x6366, "UC762")), found);
        check("no USB at all", Map.of(), CarryOver.devices(tree.resolve("none")));

        var a = new CarryOver.Device(1, 2, "A");
        var b = new CarryOver.Device(1, 2, "B");
        var other = new CarryOver.Device(3, 4, "A");
        String one = "styx:usb:x-1", two = "styx:usb:x-2", ribbon = "styx:lemnos:cam0-sensor";
        check("the one of its make, whatever its serial number", Map.of("f", one), after(list(stock("f", 1, 2, "")), List.of(two, ribbon, one), Map.of("x-1", a, "x-2", other)));
        check("none of its make", Map.of("f", "/dev/video0"), after(list(stock("f", 1, 2, "A")), List.of(two, ribbon), Map.of("x-2", other)));
        check("two alike, by serial number", Map.of("f", two, "g", one), after(list(stock("f", 1, 2, "B"), stock("g", 1, 2, "A")), List.of(one, two), Map.of("x-1", a, "x-2", b)));
        check("two alike, one by serial number, so the other is the other", Map.of("f", two, "g", one), after(list(stock("f", 1, 2, "B"), stock("g", 1, 2, "")), List.of(one, two), Map.of("x-1", a, "x-2", b)));
        check("two alike, nothing to tell them by", Map.of("f", "/dev/video0", "g", "/dev/video0"), after(list(stock("f", 1, 2, ""), stock("g", 1, 2, "")), List.of(one, two), Map.of("x-1", a, "x-2", b)));
        check("two saved, one here", Map.of("f", "/dev/video0", "g", "/dev/video0"), after(list(stock("f", 1, 2, ""), stock("g", 1, 2, "")), List.of(one), Map.of("x-1", a)));
        check("one saved, two alike here", Map.of("f", "/dev/video0"), after(list(stock("f", 1, 2, "")), List.of(one, two), Map.of("x-1", a, "x-2", b)));
        check("a camera already PhotonVision's is kept", Map.of("f", "/dev/video0", "mine", one), after(list(stock("f", 1, 2, "A"), saved("mine", 0, 0, one)), List.of(one), Map.of("x-1", a)));
        check("a board's own, unplugged, is not moved", Map.of("mine", two), after(list(saved("mine", 1, 2, two)), List.of(one), Map.of("x-1", a)));

        var camera = stock("f", 1, 2, "");
        for (int mode : new int[] {1, 2}) {
            var pipeline = new DriverModePipelineSettings();
            pipeline.cameraVideoModeIndex = mode;
            camera.pipelineSettings.add(pipeline);
        }
        after(list(camera), List.of(one), Map.of("x-1", a));
        check("a resolution past the camera's two", List.of(1, 0), camera.pipelineSettings.stream().map(p -> p.cameraVideoModeIndex).toList());
        System.exit(failed == 0 ? 0 : 1);
    }
}
