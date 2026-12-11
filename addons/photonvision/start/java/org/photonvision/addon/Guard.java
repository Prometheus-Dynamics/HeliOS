package org.photonvision.addon;

import java.lang.reflect.Field;
import java.lang.reflect.Modifier;
import java.util.ArrayList;
import java.util.Collection;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.WeakHashMap;
import java.util.concurrent.locks.ReentrantLock;
import org.photonvision.common.configuration.CameraConfiguration;
import org.photonvision.common.logging.LogGroup;
import org.photonvision.common.logging.Logger;
import org.photonvision.vision.pipeline.AprilTagPipelineSettings;
import org.photonvision.vision.pipeline.CVPipelineSettings;
import org.photonvision.vision.pipeline.PipelineType;
import org.photonvision.vision.processes.PipelineManager;
import org.photonvision.vision.processes.VisionModule;
import org.photonvision.vision.processes.VisionModuleChange;
import org.photonvision.vision.processes.VisionModuleChangeSubscriber;
import org.photonvision.vision.processes.VisionSourceManager;
import org.wpilib.math.util.Pair;

/**
 * What PhotonVision offers and the add-on does not have yet is refused, not run: the adapter lacks the functions they
 * need (adapter/pending.list), and before this a Reflective, Colored Shape or ArUco camera stopped for good.
 *
 * <ul>
 *   <li>A camera's saved pipelines of another type, from before or from an imported stock export, are AprilTag
 *       pipelines at the start, before PhotonVision reads them ({@link #mend}), and PhotonVision's log and picture say
 *       which.
 *   <li>A change to one of those types, a new pipeline of one, Calibration and Focus Mode are dropped before the
 *       camera takes them ({@link #watch}): the camera goes on as it was, and the log and the picture say why.
 * </ul>
 */
final class Guard {
    private Guard() {}

    private static final Logger logger = new Logger(Guard.class, LogGroup.VisionModule);

    /** The types that work on the add-on. Driver Mode is not a user pipeline's type. */
    static final Set<PipelineType> WORKS = Set.of(PipelineType.AprilTag, PipelineType.Aruco, PipelineType.DriverMode);

    static final String WHAT_WORKS = "Works today: AprilTag and ArUco (2D and 3D), Driver Mode, imported calibrations.";

    /** What {@link #mend} changed, said once PhotonVision's page can show it. */
    private static final List<String> mended = new ArrayList<>();

    /** The type of a base index, as PhotonVision's own pipeline manager finds it. */
    static PipelineType type(int baseIndex) {
        for (var t : PipelineType.values()) if (t.baseIndex == baseIndex) return t;
        return null;
    }

    static String name(PipelineType type) {
        return switch (type) {
            case ColoredShape -> "Colored Shape";
            case Aruco -> "ArUco";
            case ObjectDetection -> "Object Detection";
            case Calib3d -> "Calibration";
            case FocusCamera -> "Focus Mode";
            default -> type.toString();
        };
    }

    /** Why the add-on refuses {@code type}, else null. */
    static String refusal(PipelineType type) {
        if (type == null || WORKS.contains(type)) return null;
        if (type == PipelineType.Calib3d) {
            return "Calibration is not on HeliOS yet: calibrate in Atlas (or stock PhotonVision) and import it.";
        }
        return name(type) + " is not on HeliOS yet.";
    }

    /** Why a change the page or robot asked for is refused, else null. */
    static String refusal(String prop, Object value) {
        return switch (prop) {
            case "changePipelineType" -> value instanceof Number n ? refusal(type(n.intValue())) : null;
            case "newPipelineInfo" -> value instanceof Pair<?, ?> p && p.getSecond() instanceof PipelineType t ? refusal(t) : null;
            case "startCalibration" -> refusal(PipelineType.Calib3d);
            case "changePipeline" -> value instanceof Number n && n.intValue() == PipelineManager.CAL_3D_INDEX
                    ? refusal(PipelineType.Calib3d)
                    : value instanceof Number n && n.intValue() == PipelineManager.FOCUS_INDEX ? refusal(PipelineType.FocusCamera) : null;
            default -> null;
        };
    }

    /**
     * Each saved pipeline of a type the add-on lacks becomes an AprilTag pipeline of the same name, keeping its camera
     * settings (exposure, gain, mode, rotation, stream). Before PhotonVision reads them. Whether anything changed.
     */
    static boolean mend(Collection<CameraConfiguration> cameras) {
        boolean changed = false;
        for (var camera : cameras) {
            // Saved in Calibration or Focus Mode (from before the guard): PhotonVision would start in it again, and
            // Calibration failed at each frame, leaked what it had, and filled the add-on's memory on a board.
            if (camera.currentPipelineIndex == PipelineManager.CAL_3D_INDEX || camera.currentPipelineIndex == PipelineManager.FOCUS_INDEX) {
                mended.add(camera.nickname + " was in " + (camera.currentPipelineIndex == PipelineManager.FOCUS_INDEX ? "Focus Mode" : "Calibration")
                        + ", and is on its first pipeline");
                camera.currentPipelineIndex = 0;
                changed = true;
            }
            var pipelines = camera.pipelineSettings;
            for (int i = 0; i < pipelines.size(); i++) {
                var old = pipelines.get(i);
                if (old == null || refusal(old.pipelineType) == null) continue;
                var now = new AprilTagPipelineSettings();
                copyCameraSettings(old, now);
                pipelines.set(i, now);
                mended.add("\"" + old.pipelineNickname + "\" of " + camera.nickname + " was " + name(old.pipelineType) + ", and is AprilTag");
                changed = true;
            }
        }
        return changed;
    }

    /** The fields of PhotonVision's own pipeline settings, as its type change copies them, without the type's own. */
    private static void copyCameraSettings(CVPipelineSettings from, CVPipelineSettings to) {
        for (Field f : CVPipelineSettings.class.getDeclaredFields()) {
            if (Modifier.isStatic(f.getModifiers()) || f.getName().equals("pipelineType")) continue;
            try {
                f.set(to, f.get(from));
            } catch (IllegalAccessException e) {
                logger.warn("Not kept from the old pipeline: " + f.getName());
            }
        }
    }

    /** The cameras guarded. */
    private static final Map<VisionModule, Boolean> guarded = new WeakHashMap<>();

    static void watch() {
        Thread.ofPlatform().daemon().name("addon-guard").start(() -> {
            boolean told = false;
            while (true) {
                try {
                    var modules = new ArrayList<>(VisionSourceManager.getInstance().getVisionModules());
                    for (var module : modules) {
                        if (guarded.putIfAbsent(module, true) == null) guard(module);
                    }
                    if (!told && !modules.isEmpty()) {
                        told = true;
                        if (!mended.isEmpty()) {
                            String text = "Not on HeliOS yet, so changed at the start: " + String.join("; ", mended) + ". " + WHAT_WORKS;
                            logger.error(text);
                            Notice.show("Changed at the start (not on HeliOS yet):\n" + String.join("\n", mended) + "\n" + WHAT_WORKS, 120);
                        }
                    }
                } catch (RuntimeException e) {
                    logger.error("Guarding cameras", e);
                }
                try {
                    Thread.sleep(100);
                } catch (InterruptedException e) {
                    return;
                }
            }
        });
    }

    /** The camera's queue of changes, which its own thread takes, filtered as it is filled. */
    private static void guard(VisionModule module) {
        var subscriber = module.getChangeSubscriber();
        try {
            Field list = VisionModuleChangeSubscriber.class.getDeclaredField("settingChanges");
            Field lock = VisionModuleChangeSubscriber.class.getDeclaredField("changeListLock");
            list.setAccessible(true);
            lock.setAccessible(true);
            var held = (ReentrantLock) lock.get(subscriber);
            held.lock();
            try {
                @SuppressWarnings("unchecked")
                var queued = (List<VisionModuleChange<?>>) list.get(subscriber);
                var filtered = new Filtered(module);
                for (var change : queued) filtered.add(change);
                list.set(subscriber, filtered);
            } finally {
                held.unlock();
            }
        } catch (ReflectiveOperationException | RuntimeException e) {
            // A PhotonVision whose fields have moved: the lane's guard test fails on it.
            logger.error("Could not guard " + module.uniqueName() + "'s changes; types the add-on lacks are not refused", e);
        }
    }

    private static final class Filtered extends ArrayList<VisionModuleChange<?>> {
        private static final long serialVersionUID = 1L;

        private final transient VisionModule module;

        Filtered(VisionModule module) {
            this.module = module;
        }

        @Override
        public boolean add(VisionModuleChange<?> change) {
            String why = refusal(change.getPropName(), change.getNewPropValue());
            if (why == null) return super.add(change);
            logger.error("Refused on " + module.getCameraConfiguration().nickname + ": " + why + " " + WHAT_WORKS);
            Notice.show(why + "\n" + WHAT_WORKS, 10);
            // The page shows what it asked for until it is told otherwise; not from the dispatching thread, which holds
            // the camera's queue.
            Thread.ofVirtual().start(module::saveAndBroadcastAll);
            return false;
        }
    }
}
