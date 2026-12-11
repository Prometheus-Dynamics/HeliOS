package org.photonvision.addon;

import java.io.IOException;
import java.net.StandardProtocolFamily;
import java.net.UnixDomainSocketAddress;
import java.nio.channels.Channels;
import java.nio.channels.ServerSocketChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import org.photonvision.Main;
import org.photonvision.common.LoadJNI;
import org.photonvision.common.configuration.ConfigManager;
import org.photonvision.common.configuration.NetworkConfig;
import org.photonvision.common.logging.LogGroup;
import org.photonvision.common.logging.Logger;
import org.wpilib.vision.camera.UsbCamera;

/**
 * The add-on's Java entry: puts PhotonVision's stored network settings within the add-on rules,
 * and an imported camera's in step with the board's ({@link CarryOver}), through PhotonVision's own
 * settings code, and its pipelines to the types the add-on has ({@link Guard}), then runs PhotonVision's own Main. At every start, since
 * a factory reset or an imported settings file puts them back.
 */
public final class Start {
    /**
     * The NetworkTables server of a PhotonVision nobody has given one: the IPv4 broadcast address,
     * which the kernel refuses to connect to without sending anything. A fresh PhotonVision has team
     * 0 and looks for any robot it can reach; 127.0.0.1 may be the board's own server, and is what
     * no address at all means to NetworkTables. NetworkTables drops the space at its end;
     * PhotonVision's settings page does not, and says the address is not set or is invalid.
     */
    static final String NO_SERVER = "255.255.255.255 ";

    private Start() {}

    /** Whether nobody has set a server: PhotonVision's default, or nothing. */
    static boolean unset(String server) {
        return server == null
                || server.isBlank()
                || server.strip().equals("0")
                || server.strip().equals(NO_SERVER.strip());
    }

    private static void keepTheRules() throws IOException {
        // As Main sets it before its settings are read.
        System.setProperty("jsonb.disableAdapterSpi", "true");
        // A stored camera calibration is read into OpenCV's matrices.
        if (!LoadJNI.loadLibraries()) {
            throw new IOException("PhotonVision's native libraries did not load");
        }
        ConfigManager settings = ConfigManager.getInstance();
        settings.load();
        NetworkConfig net = new NetworkConfig(settings.getConfig().getNetworkConfig());
        boolean change = false;
        if (unset(net.ntServerAddress) && !NO_SERVER.equals(net.ntServerAddress)) {
            net.ntServerAddress = NO_SERVER;
            change = true;
        }
        // A NetworkTables server is the robot's, or HeliOS's (port 5810).
        if (net.runNTServer) {
            net.runNTServer = false;
            change = true;
        }
        boolean given = false;
        try {
            var usb = Path.of(System.getProperty("photonvision.addon.usb", "/sys/bus/usb/devices"));
            var cameras = settings.getConfig().getCameraConfigurations().values();
            given = !CarryOver.give(cameras, UsbCamera.enumerateUsbCameras(), CarryOver.devices(usb), CarryOver::modes).isEmpty();
        } catch (IOException | RuntimeException e) {
            // They stay disconnected.
            System.err.println("photonvision add-on: imported cameras: " + e);
        }
        // Pipelines of a type the add-on lacks would stop their camera.
        boolean mended = Guard.mend(settings.getConfig().getCameraConfigurations().values());
        if (change) {
            settings.setNetworkSettings(net);
        }
        if (change || given || mended) {
            settings.saveToDisk();
        }
        if (change) {
            System.out.println("photonvision add-on: NetworkTables server " + (unset(net.ntServerAddress) ? "not set" : net.ntServerAddress) + ", none run here");
        }
    }

    /**
     * Puts what the add-on's program has to tell people (start/src/shell.rs) in PhotonVision's log,
     * which its page shows.
     */
    private static void logWhatIsTold() throws IOException {
        Path at = Path.of("told.sock");
        Files.deleteIfExists(at);
        ServerSocketChannel told = ServerSocketChannel.open(StandardProtocolFamily.UNIX);
        told.bind(UnixDomainSocketAddress.of(at));
        Thread.ofPlatform().daemon().name("addon-told").start(() -> {
            while (true) {
                try (var one = told.accept()) {
                    byte[] text = Channels.newInputStream(one).readNBytes(1000);
                    new Logger(Start.class, LogGroup.General).error(new String(text, StandardCharsets.UTF_8));
                } catch (IOException e) {
                    System.err.println("photonvision add-on: told.sock: " + e);
                    return;
                }
            }
        });
    }

    public static void main(String[] args) {
        try {
            keepTheRules();
        } catch (Exception | LinkageError e) {
            // Without them PhotonVision could look for a robot nobody named.
            System.err.println("photonvision add-on: its settings could not be put within the add-on rules: " + e);
            System.exit(1);
        }
        try {
            logWhatIsTold();
        } catch (IOException e) {
            System.err.println("photonvision add-on: told.sock: " + e);
        }
        Gain.watch();
        Guard.watch();
        Main.main(args);
    }
}
