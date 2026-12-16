package org.photonvision.addon;

import java.util.ArrayList;
import java.util.Map;
import java.util.WeakHashMap;
import org.photonvision.common.dataflow.DataChangeDestination;
import org.photonvision.common.dataflow.DataChangeService;
import org.photonvision.common.dataflow.events.IncomingWebSocketEvent;
import org.photonvision.common.logging.LogGroup;
import org.photonvision.common.logging.Logger;
import org.photonvision.vision.camera.CameraQuirk;
import org.photonvision.vision.processes.VisionModule;
import org.photonvision.vision.processes.VisionSourceManager;
import org.wpilib.vision.camera.UsbCamera;
import org.wpilib.vision.camera.VideoProperty;

/**
 * PhotonVision's Camera Gain slider, for every camera that has a gain.
 *
 * <p>PhotonVision keeps a gain, and shows its slider, only for the few cameras it knows by name or number to have one
 * ({@link CameraQuirk#Gain}); another's slider shows until the page is read again, and what it sets is forgotten at the
 * next change of pipeline. So a board's camera that has a gain is given the quirk, which is kept with its settings. Its
 * gain is then PhotonVision's from what it is at, so nothing changes until somebody moves the slider.
 */
final class Gain {
    private Gain() {}

    private static final Logger logger = new Logger(Gain.class, LogGroup.Camera);
    /** The cameras looked at, and whether they are done with. */
    private static final Map<VisionModule, Boolean> seen = new WeakHashMap<>();

    static void watch() {
        Thread.ofPlatform().daemon().name("addon-gain").start(() -> {
            while (true) {
                try {
                    for (var module : new ArrayList<>(VisionSourceManager.getInstance().getVisionModules())) look(module);
                } catch (RuntimeException e) {
                    logger.error("Camera gain", e);
                }
                try {
                    Thread.sleep(2000);
                } catch (InterruptedException e) {
                    return;
                }
            }
        });
    }

    private static void look(VisionModule module) {
        var camera = module.getCameraConfiguration();
        if (seen.getOrDefault(module, false) || camera.cameraQuirks == null || !camera.getDevicePath().startsWith("styx:")) return;
        if (camera.cameraQuirks.hasQuirk(CameraQuirk.Gain)) {
            seen.put(module, true);
            return;
        }
        int now;
        try (var source = new UsbCamera("gain", camera.getDevicePath())) {
            if (source.enumerateProperties().length == 0) return; // Not there yet.
            // The second time it is there: its gain has then had the time to follow PhotonVision's exposure.
            if (seen.putIfAbsent(module, false) == null) return;
            seen.put(module, true);
            var gain = source.getProperty("gain");
            if (gain.getKind() == VideoProperty.Kind.kNone) {
                // Its slider goes from a page that was open before PhotonVision had started its pipeline.
                module.saveAndBroadcastAll();
                return;
            }
            now = Math.clamp(gain.getDefault(), 0, 100);
        }
        logger.info(camera.nickname + " has a gain, at " + now);
        var kept = module.getStateAsCameraConfig();
        // With the quirk first: until a camera has it, a pipeline's start puts its gain at -1.
        camera.cameraQuirks.updateQuirks(Map.of(CameraQuirk.Gain, true));
        for (var pipeline : kept.pipelineSettings) pipeline.cameraGain = now;
        kept.driveModeSettings.cameraGain = now;
        // As the page's slider does.
        DataChangeService.getInstance()
                .publishEvent(new IncomingWebSocketEvent<>(DataChangeDestination.DCD_ACTIVEPIPELINESETTINGS, "cameraGain", now, module.uniqueName(), null));
        module.saveAndBroadcastAll();
    }
}
