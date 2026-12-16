package org.photonvision.addon;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.HashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.function.ToLongFunction;
import java.util.stream.Stream;
import org.photonvision.common.configuration.CameraConfiguration;
import org.photonvision.vision.camera.CameraQuirk;
import org.photonvision.vision.camera.PVCameraInfo;
import org.photonvision.vision.camera.PVCameraInfo.PVUsbCameraInfo;
import org.photonvision.vision.camera.QuirkyCamera;
import org.photonvision.vision.pipeline.CVPipelineSettings;
import org.wpilib.util.PixelFormat;
import org.wpilib.vision.camera.UsbCamera;
import org.wpilib.vision.camera.UsbCameraInfo;

/**
 * Gives the cameras of a stock PhotonVision's settings, imported, the board's cameras that they are.
 *
 * <p>PhotonVision ties a camera's settings to the USB port it was in, by a path no camera has here
 * ({@code styx:<id>}), so an imported one stays disconnected and its pipelines with it. One is given
 * a board's camera of the same USB vendor and product, when only one camera here can be it and it
 * can be only that one; of several alike, by serial number. Any other is left as it is.
 */
final class CarryOver {
    private CarryOver() {}

    /** A USB device as the kernel has it. */
    record Device(int vendor, int product, String serial) {}

    private static String plain(String s) {
        return s.replaceAll("[^A-Za-z0-9]", "-");
    }

    private static String read(Path file) {
        try {
            return Files.readString(file).strip();
        } catch (IOException e) {
            return "";
        }
    }

    /** The USB devices, by the id Styx gives a camera: {@code usb:<controller>-<ports>}. */
    static Map<String, Device> devices(Path usb) throws IOException {
        var out = new HashMap<String, Device>();
        if (!Files.isDirectory(usb)) return out;
        try (var entries = Files.newDirectoryStream(usb)) {
            for (Path entry : entries) {
                String name = entry.getFileName().toString();
                int dash = name.indexOf('-');
                if (dash < 0 || name.contains(":")) continue;
                // `3-1.2`: bus 3, port 1, its hub's port 2. Its directory is below `<controller>/usb3/`.
                Path root = entry.toRealPath();
                while (root != null && root.getFileName() != null && !root.getFileName().toString().startsWith("usb")) root = root.getParent();
                if (root == null || root.getFileName() == null || root.getParent().getFileName() == null) continue;
                try {
                    var device = new Device(
                            Integer.parseInt(read(entry.resolve("idVendor")), 16),
                            Integer.parseInt(read(entry.resolve("idProduct")), 16),
                            read(entry.resolve("serial")));
                    out.put(plain(root.getParent().getFileName() + "-" + name.substring(dash + 1)), device);
                } catch (NumberFormatException e) {
                    // Not a device, or gone.
                }
            }
        }
        return out;
    }

    /** Whether a saved camera is one that only another PhotonVision could have: a USB camera by its V4L2 path. */
    private static boolean imported(CameraConfiguration camera) {
        return camera.matchedCameraInfo instanceof PVUsbCameraInfo info && info.path().startsWith("/dev/");
    }

    /** Whether a saved camera's paths (`/dev/v4l/by-id/usb-<maker>_<product>_<serial>-video-index0`) name this serial number. */
    private static boolean serial(CameraConfiguration saved, Device device) {
        return !device.serial.isEmpty()
                && Arrays.stream(saved.matchedCameraInfo.otherPaths())
                        .anyMatch(p -> p.contains("/by-id/") && p.contains("_" + device.serial.replace(' ', '_') + "-video-"));
    }

    private static boolean same(CameraConfiguration saved, Device device, boolean bySerial) {
        var info = (PVUsbCameraInfo) saved.matchedCameraInfo;
        return device != null && info.vendorId == device.vendor && info.productId == device.product && (!bySerial || serial(saved, device));
    }

    /**
     * Puts a resolution the camera does not list here at PhotonVision's first: past the end of the
     * list PhotonVision says nothing and leaves the camera without any of the pipeline's settings.
     */
    static void resolutions(CameraConfiguration camera, long modes) {
        for (CVPipelineSettings pipeline : Stream.concat(camera.pipelineSettings.stream(), Stream.ofNullable(camera.driveModeSettings)).toList()) {
            if (pipeline.cameraVideoModeIndex < modes) continue;
            pipeline.cameraVideoModeIndex = 0;
            System.out.println("photonvision add-on: " + camera.nickname + ", " + pipeline.pipelineNickname + ": choose its resolution again");
        }
    }

    /** How many modes PhotonVision will list of a camera (GenericUSBCameraSettables). */
    static long modes(UsbCameraInfo info) {
        try (var camera = new UsbCamera("carry-over", info.path)) {
            return Arrays.stream(camera.enumerateVideoModes())
                    .filter(m -> m.pixelFormat != PixelFormat.GRAY && m.pixelFormat != PixelFormat.UNKNOWN)
                    .distinct()
                    .count();
        }
    }

    /** Gives what saved cameras it can a board's camera. Those it changed. */
    static List<CameraConfiguration> give(Collection<CameraConfiguration> saved, UsbCameraInfo[] board, Map<String, Device> devices, ToLongFunction<UsbCameraInfo> modes) {
        var lost = new ArrayList<>(saved.stream().filter(CarryOver::imported).toList());
        var free = new ArrayList<UsbCameraInfo>();
        for (var camera : board) {
            if (saved.stream().noneMatch(s -> s.matchedCameraInfo.path().equals(camera.path))) free.add(camera);
        }
        var given = new ArrayList<CameraConfiguration>();
        for (boolean bySerial : new boolean[] {true, false}) {
            record Pair(CameraConfiguration saved, UsbCameraInfo camera) {}
            var pairs = new ArrayList<Pair>();
            for (var one : lost) {
                for (var camera : free) {
                    String id = camera.path.startsWith("styx:usb:") ? plain(camera.path.substring("styx:usb:".length())) : "";
                    if (same(one, devices.get(id), bySerial)) pairs.add(new Pair(one, camera));
                }
            }
            for (var pair : pairs) {
                if (pairs.stream().filter(p -> p.saved == pair.saved || p.camera == pair.camera).count() != 1) continue;
                pair.saved.matchedCameraInfo = PVCameraInfo.fromUsbCameraInfo(pair.camera);
                // As for a camera added here, but that a gain it was set to is still its own.
                boolean gain = pair.saved.cameraQuirks != null && pair.saved.cameraQuirks.hasQuirk(CameraQuirk.Gain);
                pair.saved.cameraQuirks = QuirkyCamera.getQuirkyCamera(pair.camera.vendorId, pair.camera.productId, pair.camera.name);
                if (gain) pair.saved.cameraQuirks.updateQuirks(Map.of(CameraQuirk.Gain, true));
                resolutions(pair.saved, modes.applyAsLong(pair.camera));
                lost.remove(pair.saved);
                free.remove(pair.camera);
                given.add(pair.saved);
            }
        }
        for (var one : lost) {
            var info = (PVUsbCameraInfo) one.matchedCameraInfo;
            System.out.printf(Locale.ROOT, "photonvision add-on: no one camera here is %s's (%04x:%04x)%n", one.nickname, info.vendorId, info.productId);
        }
        for (var one : given) {
            System.out.println("photonvision add-on: " + one.nickname + "'s settings are " + one.matchedCameraInfo.path() + "'s now");
        }
        return given;
    }
}
