package ipc.wire.core;

import static ipc.wire.core.CoreTest.check;
import static ipc.wire.core.CoreTest.equal;
import static ipc.wire.core.CoreTest.raises;

import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;

final class SendWatchTest {
    private static final String SELF = "u_self";
    private static final long START = 1_700_000_000L;
    private static final int FAILED = 0;
    private static final int SENDING = 1;
    private static final int SENT = 2;

    private SendWatchTest() {}

    static void run() throws Exception {
        settlesSendsByMessageId();
        confirmsForwardsWithTheirOwnCard();
        ignoresCardsOfEarlierRequests();
        ignoresTheLateCardOfAnAbandonedForward();
        forwardsToOneChatTakeTurns();
    }

    private static void settlesSendsByMessageId() throws Exception {
        SendWatch watch = new SendWatch();
        CompletableFuture<Map<String, Object>> sent = watch.expectSend("100");
        watch.offer(record("100", "g1", SENDING));
        check(!sent.isDone(), "sending status ignored");
        watch.offer(record("100", "g1", SENT));
        equal("100", confirmedId(sent), "sent status completes");
        CompletableFuture<Map<String, Object>> failed = watch.expectSend("101");
        watch.offer(record("101", "g1", FAILED));
        raises(ExecutionException.class, "sendStatus=0", failed::get, "failed status rejects");
        CompletableFuture<Map<String, Object>> abandoned = watch.expectSend("102");
        check(!watch.idle(), "still waiting");
        watch.forget(abandoned);
        check(watch.idle(), "forget removes waiter");
    }

    private static void confirmsForwardsWithTheirOwnCard() throws Exception {
        SendWatch watch = new SendWatch();
        CompletableFuture<Map<String, Object>> forward = watch.expectForward("g2", SELF, START, 0);
        watch.offer(record("899", "g2", SENT));
        check(!forward.isDone(), "ordinary message ignored");
        watch.offer(card("900", "g1", SELF, START, SENT));
        check(!forward.isDone(), "forward on another peer ignored");
        watch.offer(card("901", "g2", "u_other", START, SENT));
        check(!forward.isDone(), "forward card posted by someone else ignored");
        watch.offer(card("902", "g2", SELF, START, SENT));
        equal("902", confirmedId(forward), "multi-forward ark on target peer completes");
        check(watch.idle(), "all waiters consumed");
    }

    private static void ignoresCardsOfEarlierRequests() throws Exception {
        SendWatch watch = new SendWatch();
        CompletableFuture<Map<String, Object>> first = watch.expectForward("g1", SELF, START, 0);
        watch.offer(card("700", "g1", SELF, START, SENT));
        equal("700", confirmedId(first), "first forward confirmed");
        CompletableFuture<Map<String, Object>> cardSend = watch.expectSend("701");
        watch.offer(card("701", "g1", SELF, START, SENT));
        equal("701", confirmedId(cardSend), "card sent as an ordinary message confirmed");

        CompletableFuture<Map<String, Object>> second = watch.expectForward("g1", SELF, START, 0);
        watch.offer(card("700", "g1", SELF, START, SENT));
        watch.offer(card("701", "g1", SELF, START, SENT));
        check(!second.isDone(), "repeated updates of answered cards ignored");
        watch.offer(card("650", "g1", SELF, START - 1, SENT));
        check(!second.isDone(), "card older than the request ignored");
        watch.offer(card("702", "g1", SELF, START, SENT));
        equal("702", confirmedId(second), "second forward gets its own card");
    }

    private static void ignoresTheLateCardOfAnAbandonedForward() throws Exception {
        SendWatch watch = new SendWatch();
        CompletableFuture<Map<String, Object>> slow = watch.expectForward("g1", SELF, START, 0);
        watch.offer(card("800", "g1", SELF, START, SENDING));
        watch.forget(slow);
        CompletableFuture<Map<String, Object>> next = watch.expectForward("g1", SELF, START, 0);
        watch.offer(card("800", "g1", SELF, START, SENT));
        check(!next.isDone(), "late card belongs to the abandoned forward");
        watch.offer(card("801", "g1", SELF, START, FAILED));
        raises(ExecutionException.class, "sendStatus=0", next::get, "failed card rejects its own forward");
    }

    private static void forwardsToOneChatTakeTurns() throws Exception {
        SendWatch watch = new SendWatch();
        CompletableFuture<Map<String, Object>> first = watch.expectForward("g1", SELF, START, 0);
        raises(HostException.class, "another forward", () -> watch.expectForward("g1", SELF, START, 20),
                "second forward to a busy chat");
        CompletableFuture<Map<String, Object>> elsewhere = watch.expectForward("g2", SELF, START, 0);
        watch.offer(card("500", "g2", SELF, START, SENT));
        equal("500", confirmedId(elsewhere), "another chat is not held up");
        Thread release = new Thread(() -> watch.forget(first));
        release.start();
        CompletableFuture<Map<String, Object>> second = watch.expectForward("g1", SELF, START, 5_000);
        release.join();
        watch.offer(card("501", "g1", SELF, START, SENT));
        equal("501", confirmedId(second), "second forward runs once the first settles");
    }

    private static String confirmedId(CompletableFuture<Map<String, Object>> future) {
        return future.isDone() ? Trees.string(future.join(), "msgId") : null;
    }

    private static Map<String, Object> card(String msgId, String peerUid, String sender, long time, int status) {
        Map<String, Object> element = new LinkedHashMap<>();
        element.put("elementType", 10);
        element.put("arkElement", Collections.singletonMap("bytesData", "{\"app\":\"com.tencent.multimsg\"}"));
        Map<String, Object> r = record(msgId, peerUid, status);
        r.put("senderUid", sender);
        r.put("msgTime", String.valueOf(time));
        r.put("elements", Collections.singletonList(element));
        return r;
    }

    private static Map<String, Object> record(String msgId, String peerUid, int status) {
        Map<String, Object> r = new LinkedHashMap<>();
        r.put("msgId", msgId);
        r.put("peerUid", peerUid);
        r.put("senderUid", SELF);
        r.put("msgTime", String.valueOf(START));
        r.put("sendStatus", status);
        r.put("elements", Collections.emptyList());
        return r;
    }
}
