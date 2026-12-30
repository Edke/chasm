import android.accessibilityservice.AccessibilityServiceInfo;
import android.app.UiAutomation;
import android.content.res.Resources;
import android.graphics.Rect;
import android.os.Build;
import android.os.Bundle;
import android.os.HandlerThread;
import android.os.Looper;
import android.text.InputType;
import android.util.DisplayMetrics;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.accessibility.AccessibilityWindowInfo;

import org.json.JSONArray;
import org.json.JSONObject;

import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.EOFException;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.lang.reflect.Constructor;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/**
 * Persistent shell DEX helper for Chasm Android emulator accessibility,
 * focus/IME observation, and private-pipe ACTION_SET_TEXT.
 *
 * Never writes secrets or payloads to stderr or logcat.
 */
public final class GuestHelper {
    private static final byte[] HELLO_MAGIC = new byte[] {
        'C', 'H', 'A', 'S', 'M', '_', 'G', 'U', 'E', 'S', 'T', 1
    };
    private static final int REQ_MAGIC = 0x43475251; // "CGRQ"
    private static final int RESP_MAGIC = 0x43475253; // "CGRS"
    private static final int PROTOCOL_VERSION = 1;
    private static final int MAX_PAYLOAD = 4 * 1024 * 1024;
    private static final int MAX_NODES = 1500;
    private static final int MAX_DEPTH = 64;
    private static final int MAX_ID_CACHE = 8192;

    private static final int OP_PING = 1;
    private static final int OP_FOCUS = 2;
    private static final int OP_TREE = 3;
    private static final int OP_SET_TEXT = 4;
    private static final int OP_SHUTDOWN = 5;

    private static final int STATUS_OK = 0;
    private static final int STATUS_ERR = 1;
    private static final int STATUS_UNSUPPORTED = 2;

    private final UiAutomation ui;
    private final long generation;
    private long nextNodeId = 1;
    private final java.util.concurrent.atomic.AtomicLong eventSeq =
        new java.util.concurrent.atomic.AtomicLong(0);
    private final LinkedHashMap<AccessibilityNodeInfo, Long> nodeIds =
        new LinkedHashMap<AccessibilityNodeInfo, Long>(256, 0.75f, true) {
            @Override
            protected boolean removeEldestEntry(Map.Entry<AccessibilityNodeInfo, Long> eldest) {
                return size() > MAX_ID_CACHE;
            }
        };
    private final HashSet<Long> secretIds = new HashSet<Long>();
    private final HashSet<String> secretLocations = new HashSet<String>();
    private final LinkedHashMap<Long, AccessibilityNodeInfo> lastNodes =
        new LinkedHashMap<Long, AccessibilityNodeInfo>(512, 0.75f, true) {
            @Override
            protected boolean removeEldestEntry(Map.Entry<Long, AccessibilityNodeInfo> eldest) {
                return size() > 4096;
            }
        };

    private GuestHelper(UiAutomation ui, long generation) {
        this.ui = ui;
        this.generation = generation;
        ui.setOnAccessibilityEventListener(new UiAutomation.OnAccessibilityEventListener() {
            @Override
            public void onAccessibilityEvent(android.view.accessibility.AccessibilityEvent event) {
                if (event == null) {
                    return;
                }
                int type = event.getEventType();
                if ((type & (android.view.accessibility.AccessibilityEvent.TYPE_VIEW_FOCUSED
                    | android.view.accessibility.AccessibilityEvent.TYPE_WINDOWS_CHANGED
                    | android.view.accessibility.AccessibilityEvent.TYPE_WINDOW_STATE_CHANGED
                    | android.view.accessibility.AccessibilityEvent.TYPE_VIEW_TEXT_SELECTION_CHANGED)) != 0) {
                    eventSeq.incrementAndGet();
                }
            }
        });
    }

    public static void main(String[] args) {
        HandlerThread thread = null;
        UiAutomation ui = null;
        try {
            try {
                if (Looper.getMainLooper() == null) {
                    Looper.prepareMainLooper();
                }
            } catch (Throwable ignored) {
            }
            thread = new HandlerThread("chasm-guest");
            thread.start();

            ui = connectUiAutomation(thread.getLooper());
            long generation = System.nanoTime();
            if (generation == 0) {
                generation = 1;
            }

            InputStream in = new BufferedInputStream(System.in, 65536);
            OutputStream out = new BufferedOutputStream(System.out, 65536);
            writeHello(out, generation);
            out.flush();

            GuestHelper helper = new GuestHelper(ui, generation);
            helper.serve(in, out);
        } catch (Throwable t) {
            System.exit(1);
        } finally {
            if (ui != null) {
                try {
                    Method disconnect = UiAutomation.class.getDeclaredMethod("disconnect");
                    disconnect.setAccessible(true);
                    disconnect.invoke(ui);
                } catch (Throwable ignored) {
                }
            }
            if (thread != null) {
                try {
                    thread.quitSafely();
                } catch (Throwable ignored) {
                }
            }
        }
        System.exit(0);
    }

    private static UiAutomation connectUiAutomation(Looper looper) throws Exception {
        Class<?> connCls = Class.forName("android.app.UiAutomationConnection");
        Object conn = connCls.getDeclaredConstructor().newInstance();
        Class<?> iface = Class.forName("android.app.IUiAutomationConnection");
        Constructor<UiAutomation> ctor =
            UiAutomation.class.getDeclaredConstructor(Looper.class, iface);
        ctor.setAccessible(true);
        UiAutomation ui = ctor.newInstance(looper, conn);

        Method connect = UiAutomation.class.getDeclaredMethod("connect", int.class);
        connect.setAccessible(true);
        connect.invoke(ui, UiAutomation.FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES);

        AccessibilityServiceInfo info = ui.getServiceInfo();
        if (info != null) {
            info.flags |= AccessibilityServiceInfo.FLAG_RETRIEVE_INTERACTIVE_WINDOWS
                | AccessibilityServiceInfo.FLAG_REPORT_VIEW_IDS;
            ui.setServiceInfo(info);
        }
        return ui;
    }

    private void serve(InputStream in, OutputStream out) throws IOException {
        byte[] header = new byte[20];
        while (true) {
            if (!readFullyOrEof(in, header)) {
                return;
            }
            int magic = getIntLE(header, 0);
            int version = getShortLE(header, 4);
            int op = getShortLE(header, 6);
            long reqId = getLongLE(header, 8);
            int payloadLen = getIntLE(header, 16);
            if (magic != REQ_MAGIC || version != PROTOCOL_VERSION
                || payloadLen < 0 || payloadLen > MAX_PAYLOAD) {
                return;
            }
            byte[] payload = new byte[payloadLen];
            if (payloadLen > 0 && !readFullyOrEof(in, payload)) {
                return;
            }
            if (op == OP_SHUTDOWN) {
                writeResponse(out, STATUS_OK, reqId, "{\"ok\":true}".getBytes(StandardCharsets.UTF_8));
                out.flush();
                return;
            }
            int status = STATUS_OK;
            byte[] responseBody;
            try {
                switch (op) {
                    case OP_PING: {
                        JSONObject obj = new JSONObject();
                        obj.put("ok", true);
                        obj.put("generation", generation);
                        responseBody = obj.toString().getBytes(StandardCharsets.UTF_8);
                        break;
                    }
                    case OP_FOCUS: {
                        JSONObject obj = handleFocus();
                        responseBody = obj.toString().getBytes(StandardCharsets.UTF_8);
                        break;
                    }
                    case OP_TREE: {
                        boolean fresh = payloadLen > 0 && payload[0] != 0;
                        JSONObject obj = handleTree(fresh);
                        responseBody = obj.toString().getBytes(StandardCharsets.UTF_8);
                        break;
                    }
                    case OP_SET_TEXT: {
                        String json = new String(payload, StandardCharsets.UTF_8);
                        JSONObject obj = handleSetText(new JSONObject(json));
                        responseBody = obj.toString().getBytes(StandardCharsets.UTF_8);
                        break;
                    }
                    default: {
                        status = STATUS_UNSUPPORTED;
                        responseBody = "{\"error\":\"unsupported op\"}".getBytes(StandardCharsets.UTF_8);
                        break;
                    }
                }
            } catch (Throwable t) {
                status = STATUS_ERR;
                String msg = t.getClass().getSimpleName();
                responseBody = ("{\"error\":\"" + msg + "\"}").getBytes(StandardCharsets.UTF_8);
            }
            writeResponse(out, status, reqId, responseBody);
            out.flush();
        }
    }

    private JSONObject handleFocus() throws Exception {
        List<AccessibilityWindowInfo> windows = ui.getWindows();
        int[] display = displaySize(windows);
        JSONObject ime = computeIme(windows, display[0], display[1]);
        String topPkg = topApplicationPackage(windows);
        AccessibilityNodeInfo focused = ui.findFocus(AccessibilityNodeInfo.FOCUS_INPUT);

        JSONObject result = new JSONObject();
        result.put("generation", generation);
        result.put("event_seq", eventSeq.get());
        result.put("guest_mono_ns", System.nanoTime());
        result.put("display_w", display[0]);
        result.put("display_h", display[1]);
        if (topPkg != null) {
            result.put("top_package", topPkg);
        }
        result.put("ime", ime);
        if (focused != null) {
            result.put("focused", serializeFocusNode(focused));
        }
        return result;
    }

    private JSONObject handleTree(boolean fresh) throws Exception {
        if (fresh) {
            try {
                ui.clearCache();
            } catch (Throwable ignored) {
            }
        }

        List<AccessibilityWindowInfo> windows = ui.getWindows();
        int[] display = displaySize(windows);
        JSONObject ime = computeIme(windows, display[0], display[1]);
        String topPkg = topApplicationPackage(windows);
        AccessibilityNodeInfo focused = ui.findFocus(AccessibilityNodeInfo.FOCUS_INPUT);

        JSONArray winArray = new JSONArray();
        JSONArray nodeArray = new JSONArray();
        boolean truncated = false;
        boolean unseenOther = false;

        if (windows != null) {
            for (AccessibilityWindowInfo win : windows) {
                if (win == null) {
                    continue;
                }
                Rect wBounds = new Rect();
                win.getBoundsInScreen(wBounds);
                JSONObject wObj = new JSONObject();
                wObj.put("id", win.getId());
                wObj.put("type", win.getType());
                wObj.put("layer", win.getLayer());
                wObj.put("active", win.isActive());
                wObj.put("focused", win.isFocused());
                wObj.put("bounds", rectArray(wBounds));
                CharSequence title = win.getTitle();
                if (title != null && title.length() > 0) {
                    wObj.put("title", title.toString());
                }
                winArray.put(wObj);

                AccessibilityNodeInfo root = win.getRoot();
                if (root == null) {
                    if (win.getType() == AccessibilityWindowInfo.TYPE_APPLICATION && !wBounds.isEmpty()) {
                        unseenOther = true;
                    }
                    continue;
                }
                HashSet<AccessibilityNodeInfo> visited = new HashSet<AccessibilityNodeInfo>();
                if (walkNode(root, -1, win.getId(), win.getType(), win.getLayer(), 0,
                        visited, nodeArray)) {
                    truncated = true;
                }
            }
        }

        JSONObject result = new JSONObject();
        result.put("generation", generation);
        result.put("event_seq", eventSeq.get());
        result.put("guest_mono_ns", System.nanoTime());
        result.put("display_w", display[0]);
        result.put("display_h", display[1]);
        if (topPkg != null) {
            result.put("top_package", topPkg);
        }
        result.put("ime", ime);
        if (focused != null) {
            result.put("focused", serializeFocusNode(focused));
        }
        result.put("windows", winArray);
        result.put("nodes", nodeArray);
        result.put("truncated", truncated);
        result.put("unseen_other", unseenOther);
        return result;
    }

    private boolean walkNode(
        AccessibilityNodeInfo node,
        int parentIdx,
        int windowId,
        int windowType,
        int windowLayer,
        int depth,
        HashSet<AccessibilityNodeInfo> visited,
        JSONArray out
    ) throws Exception {
        if (node == null) {
            return true;
        }
        if (depth > MAX_DEPTH) {
            return true;
        }
        if (!visited.add(node)) {
            return false;
        }
        if (out.length() >= MAX_NODES) {
            return true;
        }
        int myIdx = out.length();
        long key = nodeKey(node);
        lastNodes.put(key, node);

        Rect bounds = new Rect();
        node.getBoundsInScreen(bounds);
        boolean isSecret = checkAndRememberSecret(node, key, bounds);

        JSONObject obj = new JSONObject();
        obj.put("key", key);
        if (parentIdx >= 0) {
            obj.put("parent", parentIdx);
        }
        obj.put("window_id", windowId);
        obj.put("window_type", windowType);
        obj.put("window_layer", windowLayer);
        putOptString(obj, "package", node.getPackageName());
        putOptString(obj, "class", node.getClassName());
        putOptString(obj, "view_id", node.getViewIdResourceName());
        obj.put("bounds", rectArray(bounds));
        obj.put("visible", node.isVisibleToUser());
        obj.put("editable", node.isEditable());
        obj.put("password", isSecret);
        obj.put("input_type", node.getInputType());
        obj.put("focused", node.isFocused());
        obj.put("selected", node.isSelected());
        obj.put("enabled", node.isEnabled());
        obj.put("scrollable", node.isScrollable());
        obj.put("clickable", node.isClickable());
        obj.put("focusable", node.isFocusable());
        obj.put("checkable", node.isCheckable());
        obj.put("checked", node.isChecked());
        obj.put("multiline", node.isMultiLine());

        boolean showingHint = false;
        if (Build.VERSION.SDK_INT >= 26) {
            showingHint = node.isShowingHintText();
        }
        obj.put("showing_hint", showingHint);

        if (isSecret) {
            // Never transmit raw text, contentDescription, or hint of a secret node.
            if (showingHint) {
                obj.put("secret_len", 0);
            } else {
                CharSequence t = node.getText();
                if (t != null) {
                    obj.put("secret_len", t.length());
                }
            }
        } else {
            putOptString(obj, "text", node.getText());
            putOptString(obj, "content_desc", node.getContentDescription());
            if (Build.VERSION.SDK_INT >= 26) {
                putOptString(obj, "hint", node.getHintText());
            }
        }

        out.put(obj);

        int count = node.getChildCount();
        boolean truncated = false;
        for (int i = 0; i < count; i++) {
            AccessibilityNodeInfo child = node.getChild(i);
            if (child == null) {
                truncated = true;
                continue;
            }
            if (walkNode(child, myIdx, windowId, windowType, windowLayer, depth + 1,
                    visited, out)) {
                truncated = true;
                break;
            }
        }
        return truncated;
    }

    private JSONObject serializeFocusNode(AccessibilityNodeInfo node) throws Exception {
        long key = nodeKey(node);
        Rect bounds = new Rect();
        node.getBoundsInScreen(bounds);
        boolean isSecret = checkAndRememberSecret(node, key, bounds);

        JSONObject obj = new JSONObject();
        obj.put("key", key);
        putOptString(obj, "package", node.getPackageName());
        putOptString(obj, "class", node.getClassName());
        putOptString(obj, "view_id", node.getViewIdResourceName());
        obj.put("editable", node.isEditable());
        obj.put("password", isSecret);
        obj.put("input_type", node.getInputType());
        obj.put("focused", node.isFocused());
        obj.put("bounds", rectArray(bounds));
        boolean showingHint = false;
        if (Build.VERSION.SDK_INT >= 26) {
            showingHint = node.isShowingHintText();
        }
        obj.put("showing_hint", showingHint);
        if (isSecret) {
            if (showingHint) {
                obj.put("secret_len", 0);
            } else {
                CharSequence t = node.getText();
                if (t != null) {
                    obj.put("secret_len", t.length());
                }
            }
        }
        return obj;
    }

    private JSONObject handleSetText(JSONObject req) throws Exception {
        long startNs = System.nanoTime();
        String text = req.optString("text", "");
        boolean replace = req.optBoolean("replace", true);
        long key = req.optLong("key", 0);
        long expectedGen = req.optLong("expected_gen", 0);
        boolean allowSecret = req.optBoolean("allow_secret", true);
        long budgetMs = req.optLong("budget_ms", 1000);
        boolean hasDeadline = req.has("deadline_guest_mono_ns");
        long deadlineMonoNs = req.optLong("deadline_guest_mono_ns", 0);

        if (expectedGen != 0 && expectedGen != generation) {
            JSONObject res = new JSONObject();
            res.put("ok", false);
            res.put("error", "stale helper generation");
            return res;
        }
        if (!hasDeadline || (System.nanoTime() - deadlineMonoNs) > 0) {
            JSONObject res = new JSONObject();
            res.put("ok", false);
            res.put("error", "set_text deadline missing or expired");
            return res;
        }

        AccessibilityNodeInfo target = null;
        if (key != 0) {
            target = lastNodes.get(key);
            if (target == null || !target.refresh()) {
                JSONObject res = new JSONObject();
                res.put("ok", false);
                res.put("error", "stale target element");
                return res;
            }
        } else {
            target = ui.findFocus(AccessibilityNodeInfo.FOCUS_INPUT);
        }
        if (target == null) {
            JSONObject res = new JSONObject();
            res.put("ok", false);
            res.put("error", "no focused field");
            return res;
        }

        long targetKey = nodeKey(target);
        Rect bounds = new Rect();
        target.getBoundsInScreen(bounds);
        boolean isSecret = checkAndRememberSecret(target, targetKey, bounds);
        if (!allowSecret && isSecret) {
            JSONObject res = new JSONObject();
            res.put("ok", false);
            res.put("error", "target field is secure");
            return res;
        }

        if (budgetMs > 0 && (System.nanoTime() - startNs) > budgetMs * 1_000_000L) {
            JSONObject res = new JSONObject();
            res.put("ok", false);
            res.put("error", "set_text budget expired");
            return res;
        }

        String nextText = text;
        int caretAfter = text.length();
        if (!replace && !isSecret) {
            boolean showingHint = Build.VERSION.SDK_INT >= 26 && target.isShowingHintText();
            CharSequence curSeq = showingHint ? "" : target.getText();
            String cur = curSeq == null ? "" : curSeq.toString();
            int selStart = target.getTextSelectionStart();
            int selEnd = target.getTextSelectionEnd();
            if (selStart < 0 || selEnd < 0) {
                selStart = cur.length();
                selEnd = cur.length();
            }
            if (selStart > selEnd) {
                int tmp = selStart;
                selStart = selEnd;
                selEnd = tmp;
            }
            selStart = Math.max(0, Math.min(selStart, cur.length()));
            selEnd = Math.max(selStart, Math.min(selEnd, cur.length()));
            nextText = cur.substring(0, selStart) + text + cur.substring(selEnd);
            caretAfter = selStart + text.length();
        }

        Bundle args = new Bundle();
        args.putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, nextText);
        if ((hasDeadline && (System.nanoTime() - deadlineMonoNs) > 0)
            || (budgetMs > 0 && (System.nanoTime() - startNs) > budgetMs * 1_000_000L)) {
            JSONObject res = new JSONObject();
            res.put("ok", false);
            res.put("error", "set_text deadline expired");
            return res;
        }
        boolean ok = target.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args);
        if (ok && !replace && !isSecret) {
            Bundle sel = new Bundle();
            sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, caretAfter);
            sel.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, caretAfter);
            target.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, sel);
        }

        JSONObject res = new JSONObject();
        res.put("ok", ok);
        return res;
    }

    private long nodeKey(AccessibilityNodeInfo node) {
        Long existing = nodeIds.get(node);
        if (existing != null) {
            return existing;
        }
        long id = nextNodeId++;
        nodeIds.put(node, id);
        return id;
    }

    private boolean checkAndRememberSecret(AccessibilityNodeInfo node, long key, Rect bounds) {
        String loc = secretLocationKey(node, bounds);
        boolean isSecret = node.isPassword()
            || isPasswordInputType(node.getInputType())
            || secretIds.contains(key)
            || (loc != null && secretLocations.contains(loc));
        if (isSecret) {
            secretIds.add(key);
            if (loc != null) {
                secretLocations.add(loc);
            }
        }
        return isSecret;
    }

    private static String secretLocationKey(AccessibilityNodeInfo node, Rect bounds) {
        CharSequence pkg = node.getPackageName();
        if (pkg == null || bounds.isEmpty()) {
            return null;
        }
        // Bucket bounds to 16px so tiny layout shifts keep the same location key.
        int bx = bounds.left / 16;
        int by = bounds.top / 16;
        String resId = node.getViewIdResourceName();
        if (resId != null && !resId.isEmpty()) {
            return pkg + "|" + resId;
        }
        return pkg + "|" + bx + "," + by;
    }

    private static boolean isPasswordInputType(int inputType) {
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

    private static int[] displaySize(List<AccessibilityWindowInfo> windows) {
        int maxW = 0;
        int maxH = 0;
        if (windows != null) {
            Rect r = new Rect();
            for (AccessibilityWindowInfo w : windows) {
                if (w == null) {
                    continue;
                }
                int t = w.getType();
                if (t == AccessibilityWindowInfo.TYPE_APPLICATION
                    || t == AccessibilityWindowInfo.TYPE_SYSTEM) {
                    w.getBoundsInScreen(r);
                    if (r.right > maxW) {
                        maxW = r.right;
                    }
                    if (r.bottom > maxH) {
                        maxH = r.bottom;
                    }
                }
            }
        }
        if (maxW == 0 || maxH == 0) {
            try {
                DisplayMetrics dm = Resources.getSystem().getDisplayMetrics();
                if (dm != null && dm.widthPixels > 0 && dm.heightPixels > 0) {
                    maxW = dm.widthPixels;
                    maxH = dm.heightPixels;
                }
            } catch (Throwable ignored) {
            }
        }
        return new int[] { maxW, maxH };
    }

    private static String topApplicationPackage(List<AccessibilityWindowInfo> windows) {
        if (windows == null) {
            return null;
        }
        String fallback = null;
        for (AccessibilityWindowInfo w : windows) {
            if (w == null || w.getType() != AccessibilityWindowInfo.TYPE_APPLICATION) {
                continue;
            }
            AccessibilityNodeInfo root = w.getRoot();
            if (root == null) {
                continue;
            }
            CharSequence pkg = root.getPackageName();
            if (pkg == null || pkg.length() == 0) {
                continue;
            }
            String s = pkg.toString();
            if (w.isFocused() || w.isActive()) {
                return s;
            }
            if (fallback == null) {
                fallback = s;
            }
        }
        return fallback;
    }

    private static JSONObject computeIme(
        List<AccessibilityWindowInfo> windows,
        int displayW,
        int displayH
    ) throws Exception {
        JSONObject ime = new JSONObject();
        if (windows == null || windows.isEmpty()) {
            ime.put("state", "unknown");
            return ime;
        }
        Rect union = null;
        List<Rect> systemRects = new ArrayList<Rect>();
        for (AccessibilityWindowInfo w : windows) {
            if (w == null) {
                continue;
            }
            Rect r = new Rect();
            w.getBoundsInScreen(r);
            if (w.getType() == AccessibilityWindowInfo.TYPE_INPUT_METHOD) {
                if (r.isEmpty() || r.left < 0 || r.top < 0
                    || (displayW > 0 && r.right > displayW)
                    || (displayH > 0 && r.bottom > displayH)) {
                    ime.put("state", "unknown");
                    return ime;
                }
                if (union == null) {
                    union = new Rect(r);
                } else {
                    union.union(r);
                }
            } else if (w.getType() == AccessibilityWindowInfo.TYPE_SYSTEM && !r.isEmpty()) {
                systemRects.add(r);
            }
        }
        if (union == null) {
            ime.put("state", "hidden");
            return ime;
        }
        // Union any adjacent bottom navigation bar touching the docked IME.
        for (Rect sys : systemRects) {
            if (sys.top <= union.bottom && sys.bottom >= union.bottom
                && sys.top >= union.top && sys.height() <= Math.max(256, displayH / 6)) {
                union.union(sys);
            }
        }
        ime.put("state", "at");
        ime.put("rect", rectArray(union));
        return ime;
    }

    private static JSONArray rectArray(Rect r) {
        JSONArray a = new JSONArray();
        a.put(r.left);
        a.put(r.top);
        a.put(r.right);
        a.put(r.bottom);
        return a;
    }

    private static void putOptString(JSONObject obj, String key, CharSequence value) throws Exception {
        if (value != null && value.length() > 0) {
            obj.put(key, value.toString());
        }
    }

    private static void writeHello(OutputStream out, long generation) throws IOException {
        out.write(HELLO_MAGIC);
        byte[] gen = new byte[8];
        putLongLE(gen, 0, generation);
        out.write(gen);
    }

    private void writeResponse(OutputStream out, int status, long reqId, byte[] body)
        throws IOException {
        byte[] hdr = new byte[28];
        putIntLE(hdr, 0, RESP_MAGIC);
        putShortLE(hdr, 4, PROTOCOL_VERSION);
        putShortLE(hdr, 6, status);
        putLongLE(hdr, 8, reqId);
        putLongLE(hdr, 16, generation);
        putIntLE(hdr, 24, body.length);
        out.write(hdr);
        out.write(body);
    }

    private static boolean readFullyOrEof(InputStream in, byte[] buf) throws IOException {
        int offset = 0;
        while (offset < buf.length) {
            int n = in.read(buf, offset, buf.length - offset);
            if (n < 0) {
                if (offset == 0) {
                    return false;
                }
                throw new EOFException("truncated frame");
            }
            offset += n;
        }
        return true;
    }

    private static int getShortLE(byte[] b, int o) {
        return (b[o] & 0xff) | ((b[o + 1] & 0xff) << 8);
    }

    private static int getIntLE(byte[] b, int o) {
        return (b[o] & 0xff)
            | ((b[o + 1] & 0xff) << 8)
            | ((b[o + 2] & 0xff) << 16)
            | ((b[o + 3] & 0xff) << 24);
    }

    private static long getLongLE(byte[] b, int o) {
        long lo = getIntLE(b, o) & 0xffffffffL;
        long hi = getIntLE(b, o + 4) & 0xffffffffL;
        return lo | (hi << 32);
    }

    private static void putShortLE(byte[] b, int o, int v) {
        b[o] = (byte) (v & 0xff);
        b[o + 1] = (byte) ((v >>> 8) & 0xff);
    }

    private static void putIntLE(byte[] b, int o, int v) {
        b[o] = (byte) (v & 0xff);
        b[o + 1] = (byte) ((v >>> 8) & 0xff);
        b[o + 2] = (byte) ((v >>> 16) & 0xff);
        b[o + 3] = (byte) ((v >>> 24) & 0xff);
    }

    private static void putLongLE(byte[] b, int o, long v) {
        putIntLE(b, o, (int) v);
        putIntLE(b, o + 4, (int) (v >>> 32));
    }
}
