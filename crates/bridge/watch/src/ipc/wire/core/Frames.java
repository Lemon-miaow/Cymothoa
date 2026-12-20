package ipc.wire.core;

import java.nio.charset.StandardCharsets;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.Map;

/** NDJSON BridgeFrame encoding shared with the Rust bridge server. */
public final class Frames {
    public static final int MAX_LINE_BYTES = 4 * 1024 * 1024;
    public static final int PROTOCOL = 1;

    private Frames() {}

    public static String event(String name) {
        return event(name, Collections.<String, Object>emptyMap());
    }

    public static String event(String name, Map<String, Object> fields) {
        Map<String, Object> frame = new LinkedHashMap<>();
        frame.put("kind", "event");
        frame.put("event", name);
        frame.putAll(fields);
        return Json.write(frame);
    }

    public static String rawEvent(String name, Object rawTree) {
        return event(name, Collections.singletonMap("raw", rawTree));
    }

    public static String hello() {
        return event("hello", Collections.<String, Object>singletonMap("protocol", PROTOCOL));
    }

    public static String replyOk(long id, Object data) {
        Map<String, Object> reply = new LinkedHashMap<>();
        reply.put("status", "ok");
        reply.put("data", data);
        return reply(id, reply);
    }

    public static String replyErr(long id, String message) {
        Map<String, Object> reply = new LinkedHashMap<>();
        reply.put("status", "err");
        reply.put("message", message);
        return reply(id, reply);
    }

    public static String replyFailure(long id, Throwable cause, String message) {
        boolean unsupported = cause instanceof HostException && ((HostException) cause).isUnsupported();
        Map<String, Object> reply = new LinkedHashMap<>();
        reply.put("status", unsupported ? "unsupported" : "err");
        reply.put("message", message);
        return reply(id, reply);
    }

    private static String reply(long id, Map<String, Object> reply) {
        Map<String, Object> frame = new LinkedHashMap<>();
        frame.put("kind", "reply");
        frame.put("id", id);
        frame.put("reply", reply);
        return Json.write(frame);
    }

    /** Returns the newline-terminated UTF-8 line, or null when it exceeds the frame limit. */
    public static byte[] encodeLine(String json) {
        byte[] body = json.getBytes(StandardCharsets.UTF_8);
        if (body.length > MAX_LINE_BYTES) {
            return null;
        }
        byte[] line = new byte[body.length + 1];
        System.arraycopy(body, 0, line, 0, body.length);
        line[body.length] = '\n';
        return line;
    }

    /** Returns the call carried by a line, or null for anything that is not a call frame. */
    public static Call parseCall(String line) {
        Object tree;
        try {
            tree = Json.parse(line);
        } catch (IllegalArgumentException e) {
            return null;
        }
        if (!(tree instanceof Map)) {
            return null;
        }
        Map<?, ?> frame = (Map<?, ?>) tree;
        Object id = frame.get("id");
        Object body = frame.get("call");
        if (!"call".equals(frame.get("kind")) || !(id instanceof Number) || !(body instanceof Map)) {
            return null;
        }
        return new Call(((Number) id).longValue(), Trees.object(body));
    }

    public static final class Call {
        public final long id;
        public final Map<String, Object> body;

        Call(long id, Map<String, Object> body) {
            this.id = id;
            this.body = body;
        }

        public String method() {
            return Trees.string(body, "method");
        }
    }
}
