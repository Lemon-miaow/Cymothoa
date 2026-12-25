package ipc.wire.core;

import static ipc.wire.core.CoreTest.check;
import static ipc.wire.core.CoreTest.equal;
import static ipc.wire.core.CoreTest.raises;

import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;

final class MediaWatchTest {
    private static final long ORIGIN = 1;
    private static final long THUMB = 2;

    private MediaWatchTest() {}

    static void run() throws Exception {
        completesTheMatchingDownload();
        completesGroupFilesByModelId();
        ignoresThumbnailsAndOtherElements();
        failsOnHostErrorCodes();
        matchesUnsignedEngineIds();
        rejectsNonNumericIds();
        completesEveryWaiterForOneElement();
        forgetsAbandonedWaits();
    }

    private static void completesTheMatchingDownload() throws Exception {
        MediaWatch watch = new MediaWatch();
        CompletableFuture<Map<String, Object>> done = watch.expect("7449", "8001", ORIGIN);
        Map<String, Object> info = info("7449", "8001", ORIGIN, "0");
        watch.offer(info);
        equal(info, done.getNow(null), "completion delivered");
        check(watch.idle(), "waiter removed");
    }

    private static void completesGroupFilesByModelId() {
        MediaWatch watch = new MediaWatch();
        CompletableFuture<Map<String, Object>> done = watch.expectModel("model-1");
        watch.offer(info("0", "0", ORIGIN, "0"));
        watch.offer(modelInfo("model-2"));
        check(!done.isDone(), "completions of other files ignored");
        Map<String, Object> mine = modelInfo("model-1");
        watch.offer(mine);
        equal(mine, done.getNow(null), "group file completion delivered");
    }

    private static Map<String, Object> modelInfo(String fileModelId) {
        Map<String, Object> info = info("0", "0", ORIGIN, "0");
        info.put("commonFileInfo", Collections.singletonMap("fileModelId", fileModelId));
        return info;
    }

    private static void ignoresThumbnailsAndOtherElements() {
        MediaWatch watch = new MediaWatch();
        CompletableFuture<Map<String, Object>> done = expect(watch, "7449", "8001");
        watch.offer(info("7449", "8001", THUMB, "0"));
        watch.offer(info("7449", "8002", ORIGIN, "0"));
        watch.offer(info("7450", "8001", ORIGIN, "0"));
        check(!done.isDone(), "unrelated completions ignored");
        check(!watch.idle(), "still waiting");
    }

    private static void failsOnHostErrorCodes() throws Exception {
        MediaWatch watch = new MediaWatch();
        CompletableFuture<Map<String, Object>> done = expect(watch, "7449", "8001");
        Map<String, Object> info = info("7449", "8001", ORIGIN, "-5");
        info.put("fileErrMsg", "expired");
        watch.offer(info);
        raises(HostException.class, "expired", () -> unwrap(done), "error message surfaced");
        CompletableFuture<Map<String, Object>> bare = expect(watch, "7449", "8001");
        watch.offer(info("7449", "8001", ORIGIN, "-5"));
        raises(HostException.class, "-5", () -> unwrap(bare), "error code when no message");
    }

    private static void matchesUnsignedEngineIds() {
        MediaWatch watch = new MediaWatch();
        CompletableFuture<Map<String, Object>> done = expect(watch, "18446744073709551615", "8001");
        watch.offer(info("-1", "8001", ORIGIN, "0"));
        check(done.isDone(), "unsigned engine id matches the signed host id");
    }

    private static void rejectsNonNumericIds() {
        MediaWatch watch = new MediaWatch();
        raises(HostException.class, "msgId", () -> watch.expect("abc", "1", ORIGIN), "bad msgId");
        raises(HostException.class, "elementId", () -> watch.expect("1", "", ORIGIN), "empty elementId");
        check(watch.idle(), "nothing registered");
    }

    private static void completesEveryWaiterForOneElement() {
        MediaWatch watch = new MediaWatch();
        CompletableFuture<Map<String, Object>> first = expect(watch, "7449", "8001");
        CompletableFuture<Map<String, Object>> second = expect(watch, "7449", "8001");
        watch.offer(info("7449", "8001", ORIGIN, "0"));
        check(first.isDone() && second.isDone(), "both requests answered");
    }

    private static void forgetsAbandonedWaits() {
        MediaWatch watch = new MediaWatch();
        CompletableFuture<Map<String, Object>> done = expect(watch, "7449", "8001");
        watch.forget(done);
        watch.offer(info("7449", "8001", ORIGIN, "0"));
        check(!done.isDone() && watch.idle(), "forgotten waiter untouched");
    }

    private static CompletableFuture<Map<String, Object>> expect(MediaWatch watch, String msgId, String elementId) {
        try {
            return watch.expect(msgId, elementId, ORIGIN);
        } catch (HostException e) {
            throw new IllegalStateException(e);
        }
    }

    private static Map<String, Object> info(String msgId, String elementId, long downType, String errCode) {
        Map<String, Object> info = new LinkedHashMap<>();
        info.put("msgId", msgId);
        info.put("msgElementId", elementId);
        info.put("fileDownType", downType);
        info.put("fileErrCode", errCode);
        info.put("filePath", "/data/qq/" + elementId + ".jpg");
        return info;
    }

    private static void unwrap(CompletableFuture<?> future) throws Exception {
        try {
            future.getNow(null);
        } catch (CompletionException e) {
            throw (Exception) e.getCause();
        }
    }
}
