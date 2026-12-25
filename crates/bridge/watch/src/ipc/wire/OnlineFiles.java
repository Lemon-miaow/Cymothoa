package ipc.wire;

import ipc.wire.core.HostCall;
import ipc.wire.core.HostException;
import ipc.wire.core.Reflect;
import ipc.wire.core.Trees;

import java.io.File;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/** Sends a peer-to-peer online file, which the kernel never confirms, by watching the chat's online file list. */
final class OnlineFiles {
    private static final int ELEMENT = 23;
    private static final int POLLS = 10;
    private static final long POLL_MS = 1000;

    private final Bridge bridge;
    private final Services services;

    OnlineFiles(Bridge bridge, Services services) {
        this.bridge = bridge;
        this.services = services;
    }

    Object send(Map<String, Object> peer, String path, String fileName) throws Exception {
        if (path.isEmpty()) {
            throw new HostException("sendOnlineFile needs a staged file");
        }
        // A chat whose files cannot be listed could never confirm the send, so it fails before anything goes out.
        messages(peer);
        File file = new File(path);
        Map<String, Object> fileElement = new LinkedHashMap<>();
        fileElement.put("fileName", fileName.isEmpty() ? file.getName() : fileName);
        fileElement.put("filePath", path);
        fileElement.put("fileSize", String.valueOf(file.length()));
        Map<String, Object> element = new LinkedHashMap<>();
        element.put("elementType", ELEMENT);
        element.put("elementId", "");
        element.put("fileElement", fileElement);
        int chatType = (int) Trees.number(peer, "chatType", 1);
        Object msgId = Reflect.call(services.get("msg"), "generateMsgUniqueId", chatType, bridge.host.serverTimeMillis());
        HostCall send = services.start("msg", "sendMsg", msgId, peer, Collections.singletonList(element),
                Collections.emptyMap());
        for (int i = 0; i < POLLS; i++) {
            Thread.sleep(POLL_MS);
            failIfRejected(send);
            Map<String, Object> sent = sentFile(messages(peer), String.valueOf(msgId));
            if (sent != null) {
                return sent;
            }
        }
        throw new HostException("the online file never showed up in the chat");
    }

    private List<Object> messages(Map<String, Object> peer) throws Exception {
        Map<String, Object> reply = Trees.object(services.callTree("msg", "getOnlineFileMsgs", peer));
        long code = Trees.number(reply, "result", 0);
        if (code != 0) {
            throw new HostException("getOnlineFileMsgs failed: " + code + " " + Trees.string(reply, "errMsg"));
        }
        if (!reply.containsKey("msgList")) {
            throw new HostException("getOnlineFileMsgs returned no message list");
        }
        return Trees.list(reply, "msgList");
    }

    private static Map<String, Object> sentFile(List<Object> messages, String msgId) {
        for (Object item : messages) {
            Map<String, Object> msg = Trees.object(item);
            if (!msgId.equals(Trees.string(msg, "msgId"))) {
                continue;
            }
            for (Object raw : Trees.list(msg, "elements")) {
                Map<String, Object> el = Trees.object(raw);
                if (Trees.number(el, "elementType", -1) == ELEMENT) {
                    Map<String, Object> out = new LinkedHashMap<>();
                    out.put("msgId", msgId);
                    out.put("elementId", Trees.string(el, "elementId"));
                    return out;
                }
            }
        }
        return null;
    }

    private static void failIfRejected(HostCall send) throws HostException {
        Object[] args = send.reply().getNow(null);
        if (args != null && HostCall.code(args) != 0) {
            String message = HostCall.message(args);
            throw new HostException("sendMsg failed: " + (message.isEmpty() ? HostCall.code(args) : message));
        }
    }
}
