package ipc.wire.core;

import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/** Login and session progress, replayed to every new engine connection. */
public final class LoginState {
    private boolean loginOpen;
    private String qrPng;
    private boolean scanned;
    private String uin;
    private String uid;
    private boolean sessionReady;
    private boolean linkLost;
    private Boolean online;

    public synchronized boolean loggedIn() {
        return uin != null;
    }

    public synchronized String uin() {
        return uin;
    }

    public synchronized String uid() {
        return uid;
    }

    /** Returns true the first time the app is seen waiting for a login, and again after each login. */
    public synchronized boolean openLogin() {
        if (loginOpen) {
            return false;
        }
        loginOpen = true;
        return true;
    }

    /** Returns true when the image should be announced now; while logged in it is held until logout. */
    public synchronized boolean qrImage(String png) {
        qrPng = png;
        scanned = false;
        return uin == null;
    }

    public synchronized boolean markScanned() {
        if (scanned || uin != null) {
            return false;
        }
        scanned = true;
        return true;
    }

    public synchronized boolean login(String newUin, String newUid) {
        if (newUin.equals(uin) && newUid.equals(uid)) {
            return false;
        }
        uin = newUin;
        uid = newUid;
        loginOpen = false;
        qrPng = null;
        scanned = false;
        linkLost = false;
        online = null;
        return true;
    }

    public synchronized void link(boolean up) {
        linkLost = !up;
    }

    public synchronized void online(boolean value) {
        online = value;
    }

    /** Returns the QR image held since login, which is now due for announcement. */
    public synchronized String logout() {
        uin = null;
        uid = null;
        sessionReady = false;
        scanned = false;
        online = null;
        return qrPng;
    }

    public synchronized boolean markSessionReady() {
        if (sessionReady || uin == null) {
            return false;
        }
        sessionReady = true;
        return true;
    }

    public synchronized void sessionLost() {
        sessionReady = false;
    }

    public synchronized List<String> replay(boolean fresh) {
        List<String> lines = new ArrayList<>();
        lines.add(Frames.hello());
        if (loginOpen) {
            lines.add(connectedLine(fresh));
        }
        if (qrPng != null && uin == null) {
            lines.add(qrImageLine(qrPng));
        }
        if (scanned) {
            lines.add(Frames.event("qr_scanned"));
        }
        if (uin != null) {
            lines.add(loginLine(uin, uid));
        }
        if (linkLost) {
            lines.add(linkLine(false));
        }
        if (online != null) {
            lines.add(onlineLine(online));
        }
        if (sessionReady) {
            lines.add(Frames.event("session_ready"));
        }
        return lines;
    }

    public synchronized Map<String, Object> snapshot() {
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("connected", true);
        out.put("qr_url", null);
        out.put("scanned", scanned);
        out.put("uin", uin);
        out.put("uid", uid);
        out.put("session_ready", sessionReady);
        out.put("last_error", null);
        return out;
    }

    /** {@code fresh} holds until the host process sees its first sign-in, scan or quick-login call. */
    public static String connectedLine(boolean fresh) {
        return Frames.event("login_connected", Collections.<String, Object>singletonMap("fresh", fresh));
    }

    public static String qrImageLine(String png) {
        return Frames.event("qr_image", Collections.<String, Object>singletonMap("png", png));
    }

    public static String linkLine(boolean up) {
        return Frames.event(up ? "login_connected" : "login_disconnected");
    }

    public static String onlineLine(boolean online) {
        return Frames.event("online_status", Collections.<String, Object>singletonMap("online", online));
    }

    /** Empty tips mean the client gave no reason. */
    public static String logoutLine(String tips) {
        return Frames.event("kicked_offline", Collections.<String, Object>singletonMap("tips", tips));
    }

    public static String loginLine(String uin, String uid) {
        Map<String, Object> fields = new LinkedHashMap<>();
        fields.put("uin", uin);
        fields.put("uid", uid);
        return Frames.event("login_ready", fields);
    }
}
