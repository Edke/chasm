import android.app.Activity;
import android.app.Application;
import android.content.Context;
import android.content.ContextWrapper;
import android.content.res.Resources;
import android.os.Handler;
import android.os.Looper;
import android.text.InputType;
import android.text.method.PasswordTransformationMethod;
import android.util.DisplayMetrics;
import android.view.View;
import android.view.ViewGroup;
import android.widget.TextView;

import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;

/**
 * In-process Android View and Jetpack Compose inspector loaded via
 * InMemoryDexClassLoader by probe_loader.c.
 *
 * Emits RawAndroidScreen JSON (snake_case, UTF-8 bytes) matching
 * crates/chasm-device-probe/src/android/wire.rs.
 */
public final class ProbeAgent {
    private static final int MAX_VIEWS = 4000;
    private static final int MAX_VIEW_DEPTH = 96;
    private static final int MAX_COMPOSE_NODES = 4000;
    private static final int MAX_COMPOSE_DEPTH = 128;
    private static final int MAX_TEXT_LEN = 200;
    private static final long MAIN_THREAD_TIMEOUT_MS = 2000L;

    private ProbeAgent() {}

    /**
     * Captures the current screen on the main thread and returns UTF-8 JSON
     * bytes, or null on timeout/error.
     */
    public static byte[] snapshot() {
        try {
            final AtomicBoolean expired = new AtomicBoolean(false);
            final long deadlineNs =
                System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(MAIN_THREAD_TIMEOUT_MS);
            if (Looper.myLooper() == Looper.getMainLooper()) {
                String json = captureOnMainThread(expired, deadlineNs);
                return json != null ? json.getBytes(StandardCharsets.UTF_8) : null;
            }
            final AtomicReference<String> result = new AtomicReference<String>();
            final CountDownLatch latch = new CountDownLatch(1);
            Handler main = new Handler(Looper.getMainLooper());
            Runnable task = new Runnable() {
                @Override
                public void run() {
                    if (expired.get() || System.nanoTime() > deadlineNs) {
                        latch.countDown();
                        return;
                    }
                    try {
                        result.set(captureOnMainThread(expired, deadlineNs));
                    } catch (Throwable ignored) {
                    } finally {
                        latch.countDown();
                    }
                }
            };
            boolean posted = main.post(task);
            if (!posted) {
                return null;
            }
            if (!latch.await(MAIN_THREAD_TIMEOUT_MS, TimeUnit.MILLISECONDS)) {
                expired.set(true);
                main.removeCallbacks(task);
                return null;
            }
            String json = result.get();
            return json != null ? json.getBytes(StandardCharsets.UTF_8) : null;
        } catch (Throwable t) {
            return null;
        }
    }

    private static String captureOnMainThread(AtomicBoolean expired, long deadlineNs) {
        Application app = currentApplication();
        String pkg = app != null ? app.getPackageName() : "";
        DisplayMetrics dm = displayMetrics(app);
        float density = dm != null && dm.density > 0f ? dm.density : 1f;
        int width = dm != null ? dm.widthPixels : 0;
        int height = dm != null ? dm.heightPixels : 0;
        boolean composeEnabled = isComposeInspectorEnabled(app);

        List<View> roots = rootViews();
        FragmentLookup fragmentLookup = new FragmentLookup(app != null ? app.getClassLoader() : null);

        StringBuilder sb = new StringBuilder(8192);
        sb.append('{');
        sb.append("\"app\":");
        appendJsonString(sb, pkg);
        sb.append(",\"density\":");
        sb.append(formatFloat(density));
        sb.append(",\"width\":");
        sb.append(width);
        sb.append(",\"height\":");
        sb.append(height);
        sb.append(",\"compose_enabled\":");
        sb.append(composeEnabled ? "true" : "false");
        sb.append(",\"windows\":[");

        boolean firstWin = true;
        int[] loc = new int[2];
        for (int i = 0; i < roots.size(); i++) {
            if (expired.get() || System.nanoTime() > deadlineNs) {
                return null;
            }
            View root = roots.get(i);
            if (root == null || root.getVisibility() != View.VISIBLE
                    || root.getWidth() <= 0 || root.getHeight() <= 0) {
                continue;
            }
            root.getLocationOnScreen(loc);
            if (!firstWin) {
                sb.append(',');
            }
            firstWin = false;
            sb.append("{\"offset\":[");
            sb.append(loc[0]).append(',').append(loc[1]);
            sb.append("],\"views\":[");
            ViewWalker walker = new ViewWalker(sb, fragmentLookup, expired, deadlineNs);
            walker.walk(root, -1, 0);
            sb.append("]}");
        }
        sb.append("]}");
        if (expired.get() || System.nanoTime() > deadlineNs) {
            return null;
        }
        return sb.toString();
    }

    private static Application currentApplication() {
        try {
            Class<?> at = Class.forName("android.app.ActivityThread");
            Method currentApp = at.getDeclaredMethod("currentApplication");
            Object obj = currentApp.invoke(null);
            if (obj instanceof Application) {
                return (Application) obj;
            }
        } catch (Throwable ignored) {
        }
        return null;
    }

    private static DisplayMetrics displayMetrics(Application app) {
        try {
            if (app != null && app.getResources() != null) {
                DisplayMetrics dm = app.getResources().getDisplayMetrics();
                if (dm != null) {
                    return dm;
                }
            }
        } catch (Throwable ignored) {
        }
        try {
            return Resources.getSystem().getDisplayMetrics();
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static boolean isComposeInspectorEnabled(Application app) {
        ClassLoader cl = app != null ? app.getClassLoader() : ProbeAgent.class.getClassLoader();
        if (cl == null) {
            return false;
        }
        try {
            Class<?> cls = cl.loadClass("androidx.compose.ui.platform.InspectableValueKt");
            try {
                Method m = cls.getDeclaredMethod("isDebugInspectorInfoEnabled");
                m.setAccessible(true);
                Object v = m.invoke(null);
                return Boolean.TRUE.equals(v);
            } catch (Throwable ignored) {
            }
            Field f = cls.getDeclaredField("isDebugInspectorInfoEnabled");
            f.setAccessible(true);
            return Boolean.TRUE.equals(f.get(null));
        } catch (Throwable ignored) {
            return false;
        }
    }

    private static List<View> rootViews() {
        List<View> result = new ArrayList<View>();
        try {
            Class<?> wmgCls = Class.forName("android.view.WindowManagerGlobal");
            Method getInstance = wmgCls.getDeclaredMethod("getInstance");
            Object wmg = getInstance.invoke(null);
            if (wmg == null) {
                return result;
            }
            Field viewsField = wmgCls.getDeclaredField("mViews");
            viewsField.setAccessible(true);
            Object raw = viewsField.get(wmg);
            if (raw instanceof List<?>) {
                List<?> list = (List<?>) raw;
                for (int i = 0; i < list.size(); i++) {
                    Object item = list.get(i);
                    if (item instanceof View) {
                        result.add((View) item);
                    }
                }
            } else if (raw instanceof View[]) {
                View[] arr = (View[]) raw;
                for (int i = 0; i < arr.length; i++) {
                    if (arr[i] != null) {
                        result.add(arr[i]);
                    }
                }
            }
        } catch (Throwable ignored) {
        }
        return result;
    }

    private static final class FragmentLookup {
        private Method findFragment;
        private final Set<ClassLoader> tried = new HashSet<ClassLoader>();

        FragmentLookup(ClassLoader appLoader) {
            tryLoader(appLoader);
        }

        private void tryLoader(ClassLoader cl) {
            if (findFragment != null || cl == null || !tried.add(cl)) {
                return;
            }
            try {
                Class<?> fm = cl.loadClass("androidx.fragment.app.FragmentManager");
                findFragment = fm.getMethod("findFragment", View.class);
            } catch (Throwable ignored) {
            }
        }

        String find(View view) {
            if (findFragment == null) {
                tryLoader(view.getClass().getClassLoader());
            }
            if (findFragment == null) {
                return null;
            }
            try {
                Object frag = findFragment.invoke(null, view);
                return frag != null ? frag.getClass().getName() : null;
            } catch (Throwable ignored) {
                return null;
            }
        }
    }

    private static final class ViewWalker {
        private final StringBuilder sb;
        private final FragmentLookup fragments;
        private final AtomicBoolean expired;
        private final long deadlineNs;
        private final int[] loc = new int[2];
        private int count = 0;

        ViewWalker(StringBuilder sb, FragmentLookup fragments, AtomicBoolean expired, long deadlineNs) {
            this.sb = sb;
            this.fragments = fragments;
            this.expired = expired;
            this.deadlineNs = deadlineNs;
        }

        void walk(View v, int parentIdx, int depth) {
            if (v == null || count >= MAX_VIEWS || depth > MAX_VIEW_DEPTH) {
                return;
            }
            if (expired.get() || System.nanoTime() > deadlineNs) {
                return;
            }
            if (v.getVisibility() != View.VISIBLE || v.getWidth() <= 0 || v.getHeight() <= 0) {
                return;
            }

            int myIdx = count++;
            v.getLocationOnScreen(loc);
            String clsName = v.getClass().getName();
            String idName = resourceEntryName(v, v.getId());
            String layoutName = sourceLayoutName(v);
            boolean draws = !(v instanceof ViewGroup) || v.getBackground() != null || !v.willNotDraw();
            String text = extractViewText(v);
            String activity = findActivityName(v.getContext());
            String fragment = fragments.find(v);

            if (myIdx > 0) {
                sb.append(',');
            }
            sb.append('{');
            if (parentIdx >= 0) {
                sb.append("\"parent\":").append(parentIdx).append(',');
            }
            sb.append("\"class\":");
            appendJsonString(sb, clsName);
            if (idName != null) {
                sb.append(",\"id\":");
                appendJsonString(sb, idName);
            }
            if (layoutName != null) {
                sb.append(",\"layout\":");
                appendJsonString(sb, layoutName);
            }
            sb.append(",\"frame\":[")
                .append(loc[0]).append(',')
                .append(loc[1]).append(',')
                .append(v.getWidth()).append(',')
                .append(v.getHeight()).append(']');
            sb.append(",\"draws\":").append(draws ? "true" : "false");
            if (text != null) {
                sb.append(",\"text\":");
                appendJsonString(sb, text);
            }
            if (activity != null) {
                sb.append(",\"activity\":");
                appendJsonString(sb, activity);
            }
            if (fragment != null) {
                sb.append(",\"fragment\":");
                appendJsonString(sb, fragment);
            }
            if ("androidx.compose.ui.platform.AndroidComposeView".equals(clsName)) {
                sb.append(",\"compose\":[");
                ComposeWalker.writeComposeGroups(v, sb, expired, deadlineNs);
                sb.append(']');
            }
            sb.append('}');

            if (v instanceof ViewGroup) {
                ViewGroup vg = (ViewGroup) v;
                int n = vg.getChildCount();
                for (int i = 0; i < n && count < MAX_VIEWS; i++) {
                    walk(vg.getChildAt(i), myIdx, depth + 1);
                }
            }
        }
    }

    private static String resourceEntryName(View v, int resId) {
        if (resId == View.NO_ID || resId == 0) {
            return null;
        }
        try {
            Resources res = v.getResources();
            if (res != null) {
                return res.getResourceEntryName(resId);
            }
        } catch (Throwable ignored) {
        }
        return null;
    }

    private static String sourceLayoutName(View v) {
        try {
            int layoutId = v.getSourceLayoutResId();
            if (layoutId != 0) {
                Resources res = v.getResources();
                if (res != null) {
                    return res.getResourceEntryName(layoutId);
                }
            }
        } catch (Throwable ignored) {
        }
        return null;
    }

    private static String findActivityName(Context ctx) {
        int hops = 0;
        while (ctx instanceof ContextWrapper && hops++ < 16) {
            if (ctx instanceof Activity) {
                return ctx.getClass().getName();
            }
            ctx = ((ContextWrapper) ctx).getBaseContext();
        }
        return null;
    }

    private static String extractViewText(View v) {
        if (!(v instanceof TextView)) {
            return null;
        }
        TextView tv = (TextView) v;
        if (isPasswordTextView(tv)) {
            return null;
        }
        try {
            CharSequence cs = tv.getText();
            if (cs == null || cs.length() == 0) {
                return null;
            }
            return truncate(cs.toString());
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static boolean isPasswordTextView(TextView tv) {
        try {
            if (tv.getTransformationMethod() instanceof PasswordTransformationMethod) {
                return true;
            }
        } catch (Throwable ignored) {
        }
        int inputType = tv.getInputType();
        int cls = inputType & InputType.TYPE_MASK_CLASS;
        int variation = inputType & InputType.TYPE_MASK_VARIATION;
        if (cls == InputType.TYPE_CLASS_TEXT) {
            return variation == InputType.TYPE_TEXT_VARIATION_PASSWORD
                || variation == InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
                || variation == InputType.TYPE_TEXT_VARIATION_WEB_PASSWORD;
        }
        if (cls == InputType.TYPE_CLASS_NUMBER) {
            return variation == InputType.TYPE_NUMBER_VARIATION_PASSWORD;
        }
        return false;
    }

    private static String truncate(String s) {
        if (s == null || s.isEmpty()) {
            return null;
        }
        if (s.length() > MAX_TEXT_LEN) {
            return s.substring(0, MAX_TEXT_LEN);
        }
        return s;
    }

    // Compose 1.9 stores this on LayoutNode, outside the LayoutInfo interface.
    static Field virtualFlag(ClassLoader loader) {
        try {
            Class<?> node = loader.loadClass("androidx.compose.ui.node.LayoutNode");
            Field flag = node.getDeclaredField("isVirtual");
            flag.setAccessible(true);
            return flag;
        } catch (ReflectiveOperationException | SecurityException ignored) {
            return null;
        }
    }

    private static final class ComposeWalker {
        private final StringBuilder sb;
        private final AtomicBoolean expired;
        private final long deadlineNs;
        private final int winOffX;
        private final int winOffY;
        private final Class<?> layoutInfoClass;
        private final Method getCompositionGroups;
        private final Method getSourceInfo;
        private final Method getNode;
        private final Method isAttached;
        private final Method isPlaced;
        private final Method isDeactivated;
        private final Field isVirtual;
        private final Method getCoordinates;
        private final Method getWidth;
        private final Method getHeight;
        private final Method getModifierInfo;
        private final Method getSemanticsConfiguration;
        private final Method positionInWindow;
        private final Map<Class<?>, Method> localToWindowCache = new HashMap<Class<?>, Method>();
        private final Map<Class<?>, Method> getSizeCache = new HashMap<Class<?>, Method>();
        private int count = 0;

        static void writeComposeGroups(
                View composeView, StringBuilder sb, AtomicBoolean expired, long deadlineNs) {
            ClassLoader cl = composeView.getClass().getClassLoader();
            if (cl == null) {
                return;
            }
            Object slotTables = findSlotTables(composeView, cl);
            if (!(slotTables instanceof Iterable<?>)) {
                return;
            }
            // LayoutCoordinates.localToWindow returns window-local coordinates.
            // Adding (locationOnScreen - locationInWindow) gives exact screen
            // pixels without double-counting an embedded ComposeView's offset.
            int[] scr = new int[2];
            int[] win = new int[2];
            composeView.getLocationOnScreen(scr);
            composeView.getLocationInWindow(win);
            int winOffX = scr[0] - win[0];
            int winOffY = scr[1] - win[1];

            try {
                ComposeWalker walker =
                    new ComposeWalker(sb, cl, winOffX, winOffY, expired, deadlineNs);
                for (Object table : (Iterable<?>) slotTables) {
                    if (table == null || walker.count >= MAX_COMPOSE_NODES
                            || expired.get() || System.nanoTime() > deadlineNs) {
                        break;
                    }
                    Object groups = walker.getCompositionGroups.invoke(table);
                    if (groups instanceof Iterable<?>) {
                        for (Object group : (Iterable<?>) groups) {
                            if (walker.count >= MAX_COMPOSE_NODES
                                    || expired.get() || System.nanoTime() > deadlineNs) {
                                break;
                            }
                            walker.walkGroup(group, -1, 0);
                        }
                    }
                }
            } catch (Throwable ignored) {
            }
        }

        private static Object findSlotTables(View composeView, ClassLoader cl) {
            try {
                Class<?> rId = cl.loadClass("androidx.compose.ui.R$id");
                Field f = rId.getField("inspection_slot_table_set");
                int tagId = f.getInt(null);
                Object tag = composeView.getTag(tagId);
                if (tag == null && composeView.getParent() instanceof View) {
                    tag = ((View) composeView.getParent()).getTag(tagId);
                }
                return tag;
            } catch (Throwable ignored) {
                return null;
            }
        }

        private ComposeWalker(
                StringBuilder sb,
                ClassLoader cl,
                int winOffX,
                int winOffY,
                AtomicBoolean expired,
                long deadlineNs)
                throws Exception {
            this.sb = sb;
            this.expired = expired;
            this.deadlineNs = deadlineNs;
            this.winOffX = winOffX;
            this.winOffY = winOffY;

            Class<?> compDataCls = cl.loadClass("androidx.compose.runtime.tooling.CompositionData");
            Class<?> compGroupCls = cl.loadClass("androidx.compose.runtime.tooling.CompositionGroup");
            this.layoutInfoClass = cl.loadClass("androidx.compose.ui.layout.LayoutInfo");

            this.getCompositionGroups = compDataCls.getMethod("getCompositionGroups");
            this.getSourceInfo = compGroupCls.getMethod("getSourceInfo");
            this.getNode = compGroupCls.getMethod("getNode");

            this.isAttached = findNoArgMethod(layoutInfoClass, "isAttached");
            this.isPlaced = findNoArgMethod(layoutInfoClass, "isPlaced");
            this.isDeactivated = findNoArgMethod(layoutInfoClass, "isDeactivated");
            this.isVirtual = virtualFlag(cl);
            this.getCoordinates = findNoArgMethod(layoutInfoClass, "getCoordinates");
            this.getWidth = findNoArgMethod(layoutInfoClass, "getWidth");
            this.getHeight = findNoArgMethod(layoutInfoClass, "getHeight");
            this.getModifierInfo = findNoArgMethod(layoutInfoClass, "getModifierInfo");
            this.getSemanticsConfiguration = findSemanticsMethod(cl);
            this.positionInWindow = findPositionInWindow(cl);
        }

        private static Method findNoArgMethod(Class<?> cls, String name) {
            try {
                return cls.getMethod(name);
            } catch (Throwable ignored) {
                return null;
            }
        }

        private static Method findSemanticsMethod(ClassLoader cl) {
            try {
                Class<?> ln = cl.loadClass("androidx.compose.ui.node.LayoutNode");
                Method m = findNoArgMethod(ln, "getSemanticsConfiguration");
                if (m != null) {
                    return m;
                }
                for (Method cand : ln.getDeclaredMethods()) {
                    if (cand.getParameterTypes().length == 0
                            && cand.getName().startsWith("getCollapsedSemantics")) {
                        cand.setAccessible(true);
                        return cand;
                    }
                }
            } catch (Throwable ignored) {
            }
            return null;
        }

        private static Method findPositionInWindow(ClassLoader cl) {
            try {
                Class<?> kt = cl.loadClass("androidx.compose.ui.layout.LayoutCoordinatesKt");
                for (Method m : kt.getDeclaredMethods()) {
                    String name = m.getName();
                    if ((name.equals("positionInWindow") || name.startsWith("positionInWindow-"))
                            && m.getParameterTypes().length == 1
                            && m.getReturnType() == long.class) {
                        m.setAccessible(true);
                        return m;
                    }
                }
            } catch (Throwable ignored) {
            }
            return null;
        }

        private void walkGroup(Object group, int parentIdx, int depth) {
            if (group == null || count >= MAX_COMPOSE_NODES || depth > MAX_COMPOSE_DEPTH) {
                return;
            }
            if (expired.get() || System.nanoTime() > deadlineNs) {
                return;
            }

            String sourceInfo = null;
            Object node = null;
            Object children = null;
            try {
                Object si = getSourceInfo.invoke(group);
                if (si instanceof String) {
                    sourceInfo = (String) si;
                }
                node = getNode.invoke(group);
                children = getCompositionGroups.invoke(group);
            } catch (Throwable ignored) {
                return;
            }

            int[] frame = null;
            String text = null;
            boolean draws = false;

            if (node != null && layoutInfoClass.isInstance(node)) {
                frame = extractFrame(node);
                text = extractSemanticsText(node);
                draws = text != null || hasDrawModifier(node);
            }

            int myIdx = count++;
            if (myIdx > 0) {
                sb.append(',');
            }
            sb.append('{');
            boolean needComma = false;
            if (parentIdx >= 0) {
                sb.append("\"parent\":").append(parentIdx);
                needComma = true;
            }
            if (sourceInfo != null && !sourceInfo.isEmpty()) {
                if (needComma) {
                    sb.append(',');
                }
                sb.append("\"source_info\":");
                appendJsonString(sb, sourceInfo);
                needComma = true;
            }
            if (frame != null) {
                if (needComma) {
                    sb.append(',');
                }
                sb.append("\"frame\":[")
                    .append(frame[0]).append(',')
                    .append(frame[1]).append(',')
                    .append(frame[2]).append(',')
                    .append(frame[3]).append(']');
                needComma = true;
            }
            if (text != null) {
                if (needComma) {
                    sb.append(',');
                }
                sb.append("\"text\":");
                appendJsonString(sb, text);
                needComma = true;
            }
            if (needComma) {
                sb.append(',');
            }
            sb.append("\"draws\":").append(draws ? "true" : "false");
            sb.append('}');

            if (children instanceof Iterable<?>) {
                for (Object child : (Iterable<?>) children) {
                    if (count >= MAX_COMPOSE_NODES) {
                        break;
                    }
                    walkGroup(child, myIdx, depth + 1);
                }
            }
        }

        private int[] extractFrame(Object layoutInfo) {
            try {
                if (isAttached != null && !Boolean.TRUE.equals(isAttached.invoke(layoutInfo))) {
                    return null;
                }
                if (isPlaced != null && !Boolean.TRUE.equals(isPlaced.invoke(layoutInfo))) {
                    return null;
                }
                if (isDeactivated != null && Boolean.TRUE.equals(isDeactivated.invoke(layoutInfo))) {
                    return null;
                }
                if (isVirtual != null && isVirtual.getDeclaringClass().isInstance(layoutInfo)
                        && isVirtual.getBoolean(layoutInfo)) {
                    return null;
                }
                if (getCoordinates == null) {
                    return null;
                }
                Object coords = getCoordinates.invoke(layoutInfo);
                if (coords == null) {
                    return null;
                }

                Long packedPos = readPositionInWindow(coords);
                if (packedPos == null) {
                    return null;
                }
                float x = Float.intBitsToFloat((int) (packedPos.longValue() >> 32));
                float y = Float.intBitsToFloat((int) (packedPos.longValue() & 0xFFFFFFFFL));
                if (Float.isNaN(x) || Float.isNaN(y) || Float.isInfinite(x) || Float.isInfinite(y)) {
                    return null;
                }

                int w = 0;
                int h = 0;
                Long packedSize = readSize(coords);
                if (packedSize != null) {
                    w = (int) (packedSize.longValue() >> 32);
                    h = (int) (packedSize.longValue() & 0xFFFFFFFFL);
                } else if (getWidth != null && getHeight != null) {
                    w = ((Integer) getWidth.invoke(layoutInfo)).intValue();
                    h = ((Integer) getHeight.invoke(layoutInfo)).intValue();
                }
                if (w <= 0 || h <= 0) {
                    return null;
                }
                return new int[] {
                    Math.round(x) + winOffX,
                    Math.round(y) + winOffY,
                    w,
                    h
                };
            } catch (Throwable ignored) {
                return null;
            }
        }

        private Long readPositionInWindow(Object coords) throws Exception {
            if (positionInWindow != null) {
                Object res = positionInWindow.invoke(null, coords);
                if (res instanceof Long) {
                    return (Long) res;
                }
            }
            Class<?> cls = coords.getClass();
            Method m = localToWindowCache.get(cls);
            if (m == null && !localToWindowCache.containsKey(cls)) {
                for (Method cand : cls.getMethods()) {
                    String name = cand.getName();
                    if ((name.equals("localToWindow") || name.startsWith("localToWindow-"))
                            && cand.getParameterTypes().length == 1
                            && cand.getParameterTypes()[0] == long.class
                            && cand.getReturnType() == long.class) {
                        cand.setAccessible(true);
                        m = cand;
                        break;
                    }
                }
                localToWindowCache.put(cls, m);
            }
            if (m != null) {
                Object res = m.invoke(coords, Long.valueOf(0L));
                if (res instanceof Long) {
                    return (Long) res;
                }
            }
            return null;
        }

        private Long readSize(Object coords) throws Exception {
            Class<?> cls = coords.getClass();
            Method m = getSizeCache.get(cls);
            if (m == null && !getSizeCache.containsKey(cls)) {
                for (Method cand : cls.getMethods()) {
                    String name = cand.getName();
                    if ((name.equals("getSize") || name.startsWith("getSize-"))
                            && cand.getParameterTypes().length == 0
                            && cand.getReturnType() == long.class) {
                        cand.setAccessible(true);
                        m = cand;
                        break;
                    }
                }
                getSizeCache.put(cls, m);
            }
            if (m != null) {
                Object res = m.invoke(coords);
                if (res instanceof Long) {
                    return (Long) res;
                }
            }
            return null;
        }

        private String extractSemanticsText(Object layoutInfo) {
            if (getSemanticsConfiguration == null) {
                return null;
            }
            try {
                if (!getSemanticsConfiguration.getDeclaringClass().isInstance(layoutInfo)) {
                    return null;
                }
                Object cfg = getSemanticsConfiguration.invoke(layoutInfo);
                if (!(cfg instanceof Iterable<?>)) {
                    return null;
                }
                String text = null;
                String editable = null;
                String desc = null;
                for (Object item : (Iterable<?>) cfg) {
                    if (!(item instanceof Map.Entry<?, ?>)) {
                        continue;
                    }
                    Map.Entry<?, ?> entry = (Map.Entry<?, ?>) item;
                    String keyName = semanticsKeyName(entry.getKey());
                    if (keyName == null) {
                        continue;
                    }
                    // Password safety: never emit any text for a password node.
                    if ("Password".equals(keyName)) {
                        return null;
                    }
                    Object val = entry.getValue();
                    if (val == null) {
                        continue;
                    }
                    if ("Text".equals(keyName) && text == null) {
                        text = joinList(val);
                    } else if ("EditableText".equals(keyName) && editable == null) {
                        editable = val.toString();
                    } else if ("ContentDescription".equals(keyName) && desc == null) {
                        desc = joinList(val);
                    }
                }
                String picked = text != null ? text : (editable != null ? editable : desc);
                return truncate(picked);
            } catch (Throwable ignored) {
                return null;
            }
        }

        private static String semanticsKeyName(Object key) {
            if (key == null) {
                return null;
            }
            try {
                Method m = key.getClass().getMethod("getName");
                Object name = m.invoke(key);
                if (name instanceof String) {
                    return (String) name;
                }
            } catch (Throwable ignored) {
            }
            return key.toString();
        }

        private static String joinList(Object val) {
            if (val instanceof List<?>) {
                List<?> list = (List<?>) val;
                StringBuilder out = new StringBuilder();
                for (int i = 0; i < list.size(); i++) {
                    Object item = list.get(i);
                    if (item == null) {
                        continue;
                    }
                    String s = item.toString();
                    if (s.isEmpty()) {
                        continue;
                    }
                    if (out.length() > 0) {
                        out.append(' ');
                    }
                    out.append(s);
                    if (out.length() >= MAX_TEXT_LEN) {
                        break;
                    }
                }
                return out.length() > 0 ? out.toString() : null;
            }
            String s = val.toString();
            return s.isEmpty() ? null : s;
        }

        private boolean hasDrawModifier(Object layoutInfo) {
            if (getModifierInfo == null) {
                return false;
            }
            try {
                Object list = getModifierInfo.invoke(layoutInfo);
                if (!(list instanceof List<?>)) {
                    return false;
                }
                List<?> mods = (List<?>) list;
                for (int i = 0; i < mods.size(); i++) {
                    Object info = mods.get(i);
                    if (info == null) {
                        continue;
                    }
                    Method getMod = info.getClass().getMethod("getModifier");
                    Object mod = getMod.invoke(info);
                    if (mod == null) {
                        continue;
                    }
                    String name = mod.getClass().getName();
                    if (name.contains("Draw")
                            || name.contains("Background")
                            || name.contains("Border")
                            || name.contains("Painter")
                            || name.contains("Text")
                            || name.contains("Shadow")
                            || name.contains("Indication")) {
                        return true;
                    }
                }
            } catch (Throwable ignored) {
            }
            return false;
        }
    }

    private static String formatFloat(float v) {
        if (Float.isNaN(v) || Float.isInfinite(v)) {
            return "1";
        }
        return Float.toString(v);
    }

    private static void appendJsonString(StringBuilder sb, String s) {
        sb.append('"');
        if (s != null) {
            int len = s.length();
            for (int i = 0; i < len; i++) {
                char c = s.charAt(i);
                switch (c) {
                    case '"':
                        sb.append("\\\"");
                        break;
                    case '\\':
                        sb.append("\\\\");
                        break;
                    case '\b':
                        sb.append("\\b");
                        break;
                    case '\f':
                        sb.append("\\f");
                        break;
                    case '\n':
                        sb.append("\\n");
                        break;
                    case '\r':
                        sb.append("\\r");
                        break;
                    case '\t':
                        sb.append("\\t");
                        break;
                    default:
                        if (c < 0x20) {
                            sb.append(String.format("\\u%04x", (int) c));
                        } else {
                            sb.append(c);
                        }
                        break;
                }
            }
        }
        sb.append('"');
    }
}
