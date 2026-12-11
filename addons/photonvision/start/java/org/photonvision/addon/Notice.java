package org.photonvision.addon;

/**
 * Text over every picture PhotonVision streams, for a while: its page has no place of its own for what the add-on
 * refuses. The adapter draws it (adapter/src/cscore/mjpeg.rs); the pictures it looks for targets in are not these.
 */
final class Notice {
    private Notice() {}

    private static native void tell(String text, int seconds);

    /** {@code text}, one line per line, for {@code seconds}; nothing where the adapter is not loaded. */
    static void show(String text, int seconds) {
        try {
            tell(text, seconds);
        } catch (LinkageError e) {
            System.err.println("photonvision add-on: no notice on the picture (" + e + "): " + text.replace('\n', ' '));
        }
    }
}
