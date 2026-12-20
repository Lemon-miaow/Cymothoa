package ipc.wire;

import ipc.wire.core.FileRelay;
import ipc.wire.core.HostException;
import ipc.wire.core.OutboundMedia;
import ipc.wire.core.Trees;

import java.io.File;
import java.util.Base64;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

/** Rich media downloads and the file relay that carries bytes between the engine and host paths. */
final class MediaRpc implements OutboundMedia.Kernel {
    // Stays under the engine's 30 s media timeout so the host's reason reaches it.
    private static final long DOWNLOAD_WAIT_MS = 25_000;
    private static final long LOOKUP_WAIT_MS = 3_000;
    private static final long ORIGIN = 1;
    private static final String UPLOAD_DIR = "ipc_wire";

    private final Bridge bridge;
    private final Services services;
    private FileRelay files;

    MediaRpc(Bridge bridge, Services services) {
        this.bridge = bridge;
        this.services = services;
    }

    Object download(Map<String, Object> params) throws Exception {
        String local = localCopy(params);
        if (!local.isEmpty()) {
            return Collections.singletonMap("filePath", local);
        }
        CompletableFuture<Map<String, Object>> done = bridge.media.expect(
                Trees.string(params, "msgId"), Trees.string(params, "elementId"),
                Trees.number(params, "downloadType", ORIGIN));
        try {
            services.start("msg", "downloadRichMedia", params);
            return done.get(DOWNLOAD_WAIT_MS, TimeUnit.MILLISECONDS);
        } catch (TimeoutException e) {
            throw new HostException("rich media download timed out");
        } catch (ExecutionException e) {
            Throwable cause = e.getCause();
            throw cause instanceof Exception ? (Exception) cause : new HostException(String.valueOf(cause));
        } finally {
            bridge.media.forget(done);
        }
    }

    Object read(Map<String, Object> call) throws Exception {
        return files().read(Trees.string(call, "path"), Trees.number(call, "offset", 0), Trees.number(call, "length", 0));
    }

    Object write(Map<String, Object> call) throws Exception {
        byte[] data = Base64.getDecoder().decode(Trees.string(call, "data"));
        return files().write(Trees.string(call, "path"), Trees.string(call, "ext"), Trees.number(call, "offset", 0),
                data, System.currentTimeMillis());
    }

    OutboundMedia outbound() throws Exception {
        return new OutboundMedia(this, files());
    }

    @Override
    public String fileMd5(String path) throws Exception {
        return bridge.host.fileMd5(path);
    }

    @Override
    public String sendPath(int elementType, int subType, String md5, String fileName, int downloadType, int thumbSize)
            throws Exception {
        Map<String, Object> info = new LinkedHashMap<>();
        info.put("elementType", elementType);
        info.put("elementSubType", subType);
        info.put("md5HexStr", md5);
        info.put("fileName", fileName);
        info.put("downloadType", downloadType);
        info.put("thumbSize", thumbSize);
        info.put("fileUuid", "");
        info.put("needCreate", true);
        Object path = services.start("msg", "getRichMediaFilePathForMobileQQSend", info).await(LOOKUP_WAIT_MS)[0];
        return path == null ? "" : path.toString();
    }

    private synchronized FileRelay files() throws Exception {
        if (files == null) {
            files = new FileRelay(new File(bridge.host.cacheDir(), UPLOAD_DIR));
        }
        return files;
    }

    // The host may not announce a download for a file it already holds, such as media this account sent.
    private String localCopy(Map<String, Object> params) {
        Map<String, Object> contact = new LinkedHashMap<>();
        contact.put("chatType", params.get("chatType"));
        contact.put("peerUid", Trees.string(params, "peerUid"));
        contact.put("guildId", "");
        String elementId = Trees.string(params, "elementId");
        Map<String, Object> record = services.record(contact, Trees.string(params, "msgId"), LOOKUP_WAIT_MS);
        for (Object item : Trees.list(record, "elements")) {
            Map<String, Object> el = Trees.object(item);
            if (!elementId.equals(Trees.string(el, "elementId"))) {
                continue;
            }
            String path = OutboundMedia.localPath(el);
            File file = new File(path);
            return !path.isEmpty() && file.isFile() && file.length() > 0 ? path : "";
        }
        return "";
    }
}
