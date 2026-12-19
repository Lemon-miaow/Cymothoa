package ipc.wire;

import ipc.wire.core.HostCall;
import ipc.wire.core.HostException;
import ipc.wire.core.Reflect;
import ipc.wire.core.Trees;

import java.util.Arrays;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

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
