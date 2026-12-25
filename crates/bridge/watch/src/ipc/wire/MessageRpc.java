package ipc.wire;

import ipc.wire.core.HostCall;
import ipc.wire.core.OutboundMedia;
import ipc.wire.core.Reflect;
import ipc.wire.core.Trees;

import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;

/** send_msg and multi_forward, confirmed through the message update stream like the desktop bridge. */
final class MessageRpc {
    private static final long SEND_WAIT_MS = 15_000;
    // The engine recalls the staged messages when it gives up, so a late start would send a broken card.
    private static final long FORWARD_TURN_MS = 5_000;
    private static final long CARD_TIME_SLACK_SEC = 5;
    private static final int ELEMENT_REPLY = 7;

    private final Bridge bridge;
    private final Services services;
    private final MediaRpc media;

    MessageRpc(Bridge bridge, Services services, MediaRpc media) {
        this.bridge = bridge;
        this.services = services;
        this.media = media;
    }

    Object sendMsg(Map<String, Object> call) throws Exception {
        List<Object> elements = Trees.list(call, "elements");
        try {
            Map<String, Object> contact = Services.contact(Trees.object(call, "peer"));
            return send(contact, prepareElements(elements, contact), Trees.number(call, "wait_ms", 0));
        } finally {
            media.discardUploads(elements);
        }
    }

    private Object send(Map<String, Object> contact, List<Object> elements, long waitMs) throws Exception {
        Object msgService = services.get("msg");
        Object msgId = Reflect.call(msgService, "generateMsgUniqueId", contact.get("chatType"), bridge.host.serverTimeMillis());
        CompletableFuture<Map<String, Object>> confirmed = bridge.sends.expectSend(String.valueOf(msgId));
        try {
            HostCall send = services.start("msg", "sendMsg", msgId, contact, elements, Collections.emptyMap());
            Services.failOnHostError(send, confirmed, "sendMsg");
            return sendResult(Services.await(confirmed, waitMs > 0 ? waitMs : SEND_WAIT_MS, "sendMsg confirmation timed out"));
        } finally {
            bridge.sends.forget(confirmed);
        }
    }

    Object multiForward(Map<String, Object> call) throws Exception {
        Map<String, Object> src = Services.contact(Trees.object(call, "src"));
        Map<String, Object> dst = Services.contact(Trees.object(call, "dst"));
        List<Object> infos = new ArrayList<>();
        for (Object id : Trees.list(call, "msg_ids")) {
            Map<String, Object> info = new LinkedHashMap<>();
            info.put("msgId", id);
            info.put("senderShowName", "");
            infos.add(info);
        }
        long sinceSec = bridge.host.serverTimeMillis() / 1000 - CARD_TIME_SLACK_SEC;
        long queuedAt = System.nanoTime();
        CompletableFuture<Map<String, Object>> confirmed = bridge.sends.expectForward(
                Trees.string(dst, "peerUid"), bridge.state.uid(), sinceSec, FORWARD_TURN_MS);
        long waitMs = SEND_WAIT_MS - TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - queuedAt);
        try {
            HostCall forward = services.start("msg", "multiForwardMsgWithComment",
                    infos, src, dst, Collections.emptyList(), Collections.emptyMap());
            Services.failOnHostError(forward, confirmed, "multiForward");
            return sendResult(Services.await(confirmed, waitMs, "multiForward confirmation timed out"));
        } finally {
            bridge.sends.forget(confirmed);
        }
    }

    private List<Object> prepareElements(List<Object> elements, Map<String, Object> contact) throws Exception {
        List<Object> out = new ArrayList<>(elements.size());
        for (Object item : elements) {
            Map<String, Object> el = Trees.object(item);
            long type = Trees.number(el, "elementType", -1);
            if (OutboundMedia.handles(type)) {
                out.add(media.outbound().prepare(el));
            } else {
                out.add(type == ELEMENT_REPLY ? withReplySource(el, contact) : item);
            }
        }
        return out;
    }

    // The kernel needs the quoted message's seq and sender, which the engine only knows by msgId.
    private Map<String, Object> withReplySource(Map<String, Object> el, Map<String, Object> contact) {
        Map<String, Object> reply = new LinkedHashMap<>(Trees.object(el, "replyElement"));
        String msgId = Trees.string(reply, "replayMsgId");
        String seq = Trees.string(reply, "replayMsgSeq");
        if (msgId.isEmpty() || !(seq.isEmpty() || "0".equals(seq))) {
            return el;
        }
        Map<String, Object> target = services.record(contact, msgId, HostCall.CALLBACK_TIMEOUT_MS);
        if (target.isEmpty()) {
            return el;
        }
        reply.put("replayMsgSeq", target.get("msgSeq"));
        reply.put("replyMsgClientSeq", target.get("clientSeq"));
        reply.put("senderUid", target.get("senderUin"));
        reply.put("senderUidStr", target.get("senderUid"));
        Map<String, Object> out = new LinkedHashMap<>(el);
        out.put("replyElement", reply);
        return out;
    }

    private static Map<String, Object> sendResult(Map<String, Object> record) {
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("msgId", Trees.string(record, "msgId"));
        out.put("sendStatus", 2);
        out.put("raw", record);
        return out;
    }
}
