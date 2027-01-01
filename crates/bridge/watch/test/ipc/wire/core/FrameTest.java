package ipc.wire.core;

import static ipc.wire.core.CoreTest.check;
import static ipc.wire.core.CoreTest.equal;

import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.List;

final class FrameTest {
    private FrameTest() {}

    static void run() {
        encodesEventsAndReplies();
        limitsOutgoingLines();
        parsesOnlyCallFrames();
        splitsIncomingLines();
        rejectsOversizedIncomingLines();
        replaysLoginState();
        replaysPresenceBeforeSessionReady();
        replaysLoginPage();
    }

    private static void encodesEventsAndReplies() {
        equal("{\"kind\":\"event\",\"event\":\"hello\",\"protocol\":1}", Frames.hello(), "hello frame");
        equal("{\"kind\":\"event\",\"event\":\"qr_scanned\"}", Frames.event("qr_scanned"), "bare event");
        equal("{\"kind\":\"event\",\"event\":\"recv_msg\",\"raw\":{\"msgId\":\"1\"}}",
                Frames.rawEvent("recv_msg", Collections.singletonMap("msgId", "1")), "raw event");
        equal("{\"kind\":\"reply\",\"id\":7,\"reply\":{\"status\":\"ok\",\"data\":{\"result\":0}}}",
                Frames.replyOk(7, Collections.singletonMap("result", 0)), "ok reply");
        equal("{\"kind\":\"reply\",\"id\":8,\"reply\":{\"status\":\"ok\",\"data\":null}}",
                Frames.replyOk(8, null), "null data reply");
        equal("{\"kind\":\"reply\",\"id\":9,\"reply\":{\"status\":\"err\",\"message\":\"bad \\\"x\\\"\"}}",
                Frames.replyErr(9, "bad \"x\""), "err reply escapes message");
        HostException unsupported = HostException.unsupported("poke", "no nudge call");
        check(unsupported.isUnsupported() && !new HostException("x").isUnsupported(), "unsupported flag");
        equal("{\"kind\":\"reply\",\"id\":10,\"reply\":{\"status\":\"unsupported\","
                + "\"message\":\"poke is not supported by the watch host: no nudge call\"}}",
                Frames.replyFailure(10, unsupported, unsupported.getMessage()), "unsupported reply");
        equal("{\"kind\":\"reply\",\"id\":11,\"reply\":{\"status\":\"err\",\"message\":\"x\"}}",
                Frames.replyFailure(11, new HostException("x"), "x"), "host failure stays an error");
        equal("{\"kind\":\"reply\",\"id\":12,\"reply\":{\"status\":\"err\",\"message\":\"boom\"}}",
                Frames.replyFailure(12, new IllegalStateException("boom"), "boom"), "other failure stays an error");
        equal("{\"kind\":\"event\",\"event\":\"qr_image\",\"png\":\"iVBO\"}", LoginState.qrImageLine("iVBO"), "qr_image");
        equal("{\"kind\":\"event\",\"event\":\"login_ready\",\"uin\":\"10001\",\"uid\":\"u_a\"}",
                LoginState.loginLine("10001", "u_a"), "login_ready keeps strings");
    }

    private static void limitsOutgoingLines() {
        byte[] line = Frames.encodeLine("{\"a\":\"中\"}");
        equal("{\"a\":\"中\"}\n", new String(line, StandardCharsets.UTF_8), "line gets newline");
        char[] fill = new char[Frames.MAX_LINE_BYTES];
        Arrays.fill(fill, 'a');
        check(Frames.encodeLine(new String(fill)) != null, "exactly at limit accepted");
        check(Frames.encodeLine(new String(fill) + "a") == null, "one byte over limit dropped");
    }

    private static void parsesOnlyCallFrames() {
        Frames.Call call = Frames.parseCall("{\"kind\":\"call\",\"id\":42,\"call\":{\"method\":\"get_login_state\"}}");
        check(call != null, "call parsed");
        equal(42L, call == null ? null : call.id, "call id");
        equal("get_login_state", call == null ? null : call.method(), "call method");
        check(Frames.parseCall("{\"kind\":\"reply\",\"id\":1,\"reply\":{}}") == null, "reply ignored");
        check(Frames.parseCall("{\"kind\":\"call\",\"call\":{}}") == null, "missing id ignored");
        check(Frames.parseCall("not json") == null, "garbage ignored");
    }

    private static void splitsIncomingLines() {
        List<String> lines = new ArrayList<>();
        LineSplitter splitter = new LineSplitter(64);
        byte[] han = "中".getBytes(StandardCharsets.UTF_8);
        byte[] first = concat("a\nb".getBytes(StandardCharsets.UTF_8), new byte[] {han[0]});
        byte[] second = concat(new byte[] {han[1], han[2]}, "c\n\n".getBytes(StandardCharsets.UTF_8));
        check(splitter.feed(first, 0, first.length, lines::add), "first chunk accepted");
        check(splitter.feed(second, 0, second.length, lines::add), "second chunk accepted");
        equal(Arrays.asList("a", "b中c"), lines, "lines split across chunks and blank lines skipped");
    }

    private static void rejectsOversizedIncomingLines() {
        List<String> lines = new ArrayList<>();
        LineSplitter splitter = new LineSplitter(8);
        byte[] exact = "12345678\n".getBytes(StandardCharsets.UTF_8);
        check(splitter.feed(exact, 0, exact.length, lines::add), "line at limit accepted");
        equal(Collections.singletonList("12345678"), lines, "limit line delivered");
        byte[] over = "123456789".getBytes(StandardCharsets.UTF_8);
        check(!splitter.feed(over, 0, over.length, lines::add), "line over limit rejected");
    }

    private static void replaysLoginState() {
        LoginState state = new LoginState();
        equal(Collections.singletonList(Frames.hello()), state.replay(true), "fresh replay is hello only");
        check(state.qrImage("PNG"), "qr image announced before login");
        check(state.markScanned(), "first scan announced");
        check(!state.markScanned(), "repeat scan suppressed");
        equal(Arrays.asList(Frames.hello(), LoginState.qrImageLine("PNG"), Frames.event("qr_scanned")),
                state.replay(false), "replay with cached qr and scan");
        check(state.login("10001", "u_a"), "login announced");
        check(!state.login("10001", "u_a"), "same login suppressed");
        check(!state.qrImage("PNG2"), "qr image held while logged in");
        check(state.markSessionReady(), "session ready announced");
        equal(Arrays.asList(Frames.hello(), LoginState.loginLine("10001", "u_a"), Frames.event("session_ready")),
                state.replay(false), "replay while logged in hides qr");
        equal("PNG2", state.logout(), "logout releases qr held during login");
        equal(Arrays.asList(Frames.hello(), LoginState.qrImageLine("PNG2")), state.replay(false),
                "replay offers released qr");
        check(!state.markSessionReady(), "session ready requires login");
        check(state.login("10002", "u_b"), "second login announced");
        equal(null, state.logout(), "login discards earlier qr");
        equal(Collections.singletonList(Frames.hello()), state.replay(false),
                "logout without held qr replays hello only");
    }

    private static void replaysLoginPage() {
        LoginState state = new LoginState();
        check(state.openLogin(), "login page announced");
        check(!state.openLogin(), "open login page announced once");
        String fresh = "{\"kind\":\"event\",\"event\":\"login_connected\",\"fresh\":true}";
        String used = "{\"kind\":\"event\",\"event\":\"login_connected\",\"fresh\":false}";
        equal(Arrays.asList(Frames.hello(), fresh), state.replay(true), "replay before any login");
        equal(Arrays.asList(Frames.hello(), used), state.replay(false), "replay after a login attempt");
        check(state.login("10001", "u_a"), "login from the login page");
        equal(Arrays.asList(Frames.hello(), LoginState.loginLine("10001", "u_a")), state.replay(false),
                "replay while logged in hides the login page");
        state.logout();
        check(state.openLogin(), "login page announced again after logout");
    }

    private static void replaysPresenceBeforeSessionReady() {
        LoginState state = new LoginState();
        state.login("10001", "u_a");
        state.markSessionReady();
        state.link(false);
        state.online(false);
        String login = LoginState.loginLine("10001", "u_a");
        String ready = Frames.event("session_ready");
        String lost = "{\"kind\":\"event\",\"event\":\"login_disconnected\"}";
        String offline = "{\"kind\":\"event\",\"event\":\"online_status\",\"online\":false}";
        equal(Arrays.asList(Frames.hello(), login, lost, offline, ready), state.replay(false),
                "replay while the account is down");
        state.link(true);
        state.online(true);
        equal(Arrays.asList(Frames.hello(), login, LoginState.onlineLine(true), ready), state.replay(false),
                "replay once it is back");
        state.link(false);
        state.online(false);
        state.logout();
        state.login("10002", "u_b");
        equal(Arrays.asList(Frames.hello(), LoginState.loginLine("10002", "u_b")), state.replay(false),
                "a new login starts clean");
        equal("{\"kind\":\"event\",\"event\":\"login_connected\"}", LoginState.linkLine(true), "link restored");
        equal("{\"kind\":\"event\",\"event\":\"kicked_offline\",\"tips\":\"\"}", LoginState.logoutLine(""), "logout without tips");
    }

    private static byte[] concat(byte[] a, byte[] b) {
        byte[] out = Arrays.copyOf(a, a.length + b.length);
        System.arraycopy(b, 0, out, a.length, b.length);
        return out;
    }
}
