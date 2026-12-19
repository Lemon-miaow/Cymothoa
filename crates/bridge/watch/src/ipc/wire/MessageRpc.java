package ipc.wire;

import ipc.wire.core.HostCall;
import ipc.wire.core.HostException;
import ipc.wire.core.Marshal;
import ipc.wire.core.Reflect;
import ipc.wire.core.Trees;

import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

/** send_msg and multi_forward, confirmed through the message update stream like the desktop bridge. */
final class MessageRpc {
    private static final long SEND_WAIT_MS = 15_000;
    private static final int ELEMENT_REPLY = 7;
    private static final int ELEMENT_PIC = 2;
    private static final int ELEMENT_VIDEO = 5;

    private final Bridge bridge;
    private final Services services;

    MessageRpc(Bridge bridge, Services services) {
        this.bridge = bridge;
        this.services = services;
    }

    Object sendMsg(Map<String, Object> call) throws Exception {
        Map<String, Object> contact = Services.contact(Trees.object(call, "peer"));
        List<Object> elements = prepareElements(Trees.list(call, "elements"), contact);
        long waitMs = Trees.number(call, "wait_ms", 0);
        Object msgService = services.get("msg");
        Object msgId = Reflect.call(msgService, "generateMsgUniqueId", contact.get("chatType"), bridge.host.serverTimeMillis());
        CompletableFuture<Map<String, Object>> confirmed = bridge.sends.expectSend(String.valueOf(msgId));
        try {
            HostCall send = services.start("msg", "sendMsg", msgId, contact, elements, Collections.emptyMap());
            failOnHostError(send, confirmed, "sendMsg");
            Map<String, Object> record = await(confirmed, waitMs > 0 ? waitMs : SEND_WAIT_MS, "sendMsg confirmation timed out");
            return sendResult(record);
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
        CompletableFuture<Map<String, Object>> confirmed = bridge.sends.expectForward(Trees.string(dst, "peerUid"));
        try {
            HostCall forward = services.start("msg", "multiForwardMsgWithComment",
                    infos, src, dst, Collections.emptyList(), Collections.emptyMap());
            failOnHostError(forward, confirmed, "multiForward");
            return sendResult(await(confirmed, SEND_WAIT_MS, "multiForward confirmation timed out"));
        } finally {
            bridge.sends.forget(confirmed);
        }
    }

    private List<Object> prepareElements(List<Object> elements, Map<String, Object> contact) throws HostException {
        List<Object> out = new ArrayList<>(elements.size());
        for (Object item : elements) {
            Map<String, Object> el = Trees.object(item);
            long type = Trees.number(el, "elementType", -1);
            if (type >= ELEMENT_PIC && type <= ELEMENT_VIDEO) {
                throw new HostException("media send unsupported on watch host");
            }
            out.add(type == ELEMENT_REPLY ? withReplySource(el, contact) : item);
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
        Map<String, Object> target = quotedRecord(contact, msgId);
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

    private Map<String, Object> quotedRecord(Map<String, Object> contact, String msgId) {
        try {
            Object[] args = services.callArgs("msg", "getMsgsByMsgId", contact, Collections.singletonList(msgId));
            List<Object> records = Trees.list(Marshal.toTree(args.length > 2 ? args[2] : null));
            return records.isEmpty() ? Collections.<String, Object>emptyMap() : Trees.object(records.get(0));
        } catch (Exception e) {
            return Collections.emptyMap();
        }
    }

    private static void failOnHostError(HostCall call, CompletableFuture<?> confirmed, String what) {
        call.reply().thenAccept(args -> {
            int code = HostCall.code(args);
            if (code != 0) {
                String message = HostCall.message(args);
                confirmed.completeExceptionally(new HostException(what + " failed: " + (message.isEmpty() ? code : message)));
            }
        });
    }

    private static Map<String, Object> await(CompletableFuture<Map<String, Object>> future, long ms, String timeout)
            throws Exception {
        try {
            return future.get(ms, TimeUnit.MILLISECONDS);
        } catch (TimeoutException e) {
            throw new HostException(timeout);
        } catch (ExecutionException e) {
            Throwable cause = e.getCause();
            throw cause instanceof Exception ? (Exception) cause : new HostException(String.valueOf(cause));
        }
    }

    private static Map<String, Object> sendResult(Map<String, Object> record) {
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("msgId", Trees.string(record, "msgId"));
        out.put("sendStatus", 2);
        out.put("raw", record);
        return out;
    }
}
