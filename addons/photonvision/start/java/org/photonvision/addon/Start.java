package org.photonvision.addon;

import java.io.IOException;
import org.photonvision.Main;
import org.photonvision.common.LoadJNI;
import org.photonvision.common.configuration.ConfigManager;
import org.photonvision.common.configuration.NetworkConfig;

/**
 * The add-on's Java entry: puts PhotonVision's stored network settings within the add-on rules,
 * through PhotonVision's own settings code, then runs PhotonVision's own Main. At every start, since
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
        if (change) {
            settings.setNetworkSettings(net);
            settings.saveToDisk();
            System.out.println("photonvision add-on: NetworkTables server " + (unset(net.ntServerAddress) ? "not set" : net.ntServerAddress) + ", none run here");
        }
    }

    public static void main(String[] args) {
        try {
            keepTheRules();
        } catch (Exception | LinkageError e) {
            // Without them PhotonVision could look for a robot nobody named.
            System.err.println("photonvision add-on: its settings could not be put within the add-on rules: " + e);
            System.exit(1);
        }
        Main.main(args);
    }
}
