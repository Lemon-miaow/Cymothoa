package ipc.wire;

import ipc.wire.core.HostCall;
import ipc.wire.core.HostException;
import ipc.wire.core.Marshal;
import ipc.wire.core.Reflect;
import ipc.wire.core.Trees;

import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

/** Kernel services of the current wrapper session, addressed by bridge service names. */
final class Services {
    private static final Map<String, String> GETTERS = new HashMap<>();
    private static final Map<String, Integer> CHAT_TYPES = new HashMap<>();

    static {
        GETTERS.put("msg", "getMsgService");
        GETTERS.put("group", "getGroupService");
        GETTERS.put("buddy", "getBuddyService");
        GETTERS.put("profile", "getProfileService");
        GETTERS.put("rich_media", "getRichMediaService");
        GETTERS.put("ticket", "getTicketService");
        GETTERS.put("online_status", "getOnlineStatusService");
        GETTERS.put("recent_contact", "getRecentContactService");
        GETTERS.put("robot", "getRobotService");
        GETTERS.put("collection", "getCollectionService");
        GETTERS.put("album", "getAlbumService");
        GETTERS.put("flash", "getFlashTransferService");
        CHAT_TYPES.put("c2c", 1);
        CHAT_TYPES.put("group", 2);
        CHAT_TYPES.put("temp", 100);
    }

    private final Bridge bridge;

    Services(Bridge bridge) {
        this.bridge = bridge;
    }

    /** Returns null for names the watch host does not expose. */
    Object get(String name) throws Exception {
        String getter = GETTERS.get(name);
        if (getter == null) {
            return null;
        }
        Object session = bridge.session();
        if (session == null) {
            throw new HostException("session not ready");
        }
        if (Reflect.methods(session.getClass(), getter).isEmpty()) {
            return null;
        }
        return Reflect.call(session, getter);
    }

    HostCall start(String service, String fn, Object... args) throws Exception {
        return start(service, fn, Arrays.asList(args));
    }

    HostCall start(String service, String fn, List<?> args) throws Exception {
        return HostCall.start(get(service), service + "." + fn, fn, args);
    }

    Object callTree(String service, String fn, Object... args) throws Exception {
        return start(service, fn, args).resultTree(HostCall.CALLBACK_TIMEOUT_MS);
    }

    Object[] callArgs(String service, String fn, Object... args) throws Exception {
        return start(service, fn, args).await(HostCall.CALLBACK_TIMEOUT_MS);
    }

    /** Returns the stored message record, or an empty map when the host cannot produce it in time. */
    Map<String, Object> record(Map<String, Object> contact, String msgId, long waitMs) {
        try {
            Object[] args = start("msg", "getMsgsByMsgId", contact, Collections.singletonList(msgId)).await(waitMs);
            List<Object> records = Trees.list(Marshal.toTree(args.length > 2 ? args[2] : null));
            return records.isEmpty() ? Collections.<String, Object>emptyMap() : Trees.object(records.get(0));
        } catch (Exception e) {
            return Collections.emptyMap();
        }
    }

    /** Fails the wait for a push as soon as the callback reports that the host refused the call. */
    static void failOnHostError(HostCall call, CompletableFuture<?> pushed, String what) {
        call.reply().thenAccept(args -> {
            int code = HostCall.code(args);
            if (code != 0) {
                String message = HostCall.message(args);
                pushed.completeExceptionally(new HostException(what + " failed: " + (message.isEmpty() ? code : message)));
            }
        });
    }

    static Map<String, Object> await(CompletableFuture<Map<String, Object>> pushed, long ms, String timeout)
            throws Exception {
        try {
            return pushed.get(ms, TimeUnit.MILLISECONDS);
        } catch (TimeoutException e) {
            throw new HostException(timeout);
        } catch (ExecutionException e) {
            Throwable cause = e.getCause();
            throw cause instanceof Exception ? (Exception) cause : new HostException(String.valueOf(cause));
        }
    }

    static Map<String, Object> contact(Map<String, Object> peer) throws HostException {
        Integer chatType = CHAT_TYPES.get(Trees.string(peer, "chat_type"));
        if (chatType == null) {
            throw new HostException("unsupported chat_type: " + Trees.string(peer, "chat_type"));
        }
        Map<String, Object> contact = new LinkedHashMap<>();
        contact.put("chatType", chatType);
        contact.put("peerUid", Trees.string(peer, "peer_uid"));
        contact.put("guildId", Trees.string(peer, "guild_id"));
        return contact;
    }
}
