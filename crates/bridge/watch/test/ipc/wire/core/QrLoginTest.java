package ipc.wire.core;

import static ipc.wire.core.CoreTest.check;
import static ipc.wire.core.CoreTest.equal;

import ipc.wire.core.QrLogin.Action;

final class QrLoginTest {
    private static final long QUERY_SEC = 2;
    private static final long EXPIRE_SEC = 60;

    private QrLoginTest() {}

    static void run() {
        pollsAtTheServerInterval();
        reissuesLostQueries();
        stepsBackWhileTheAppPolls();
        confirmsOnceAfterGrace();
        leavesSigningToTheApp();
        refreshesWithinGrantedBudget();
        retriesARefreshThatBroughtNoCode();
        treatsRejectedCodesAsExpired();
        timesOutUnansweredSigning();
        reportsWhoFinishedTheLogin();
        defaultsMissingExpiry();
        keepsPollingThroughTransportErrors();
        creditsLateRepliesToEarlierQueries();
        skipsConfirmWhenTheAppAnswersDuringGrace();
        waitsOutAcceptedSignIns();
        dropsTheBudgetOnLogin();
    }

    private static QrLogin started() {
        QrLogin qr = new QrLogin();
        qr.image(0, EXPIRE_SEC, QUERY_SEC);
        return qr;
    }

    private static void pollsAtTheServerInterval() {
        QrLogin qr = started();
        equal(Action.QUERY, qr.tick(0), "first query right after the image");
        qr.status(300, 48, null);
        equal(Action.NONE, qr.tick(1000), "waits for the interval");
        equal(Action.QUERY, qr.tick(2000), "queries again after the interval");
        qr.status(2300, 53, null);
        equal(Action.QUERY, qr.tick(4000), "keeps polling once scanned");
    }

    private static void reissuesLostQueries() {
        QrLogin qr = started();
        qr.tick(0);
        equal(Action.NONE, qr.tick(4000), "holds while a reply is pending");
        equal(Action.QUERY, qr.tick(QrLogin.LOST_REPLY_MS), "reissues after the reply is lost");
    }

    private static void stepsBackWhileTheAppPolls() {
        QrLogin qr = started();
        qr.tick(0);
        qr.status(200, 48, null);
        qr.status(400, 48, null);
        equal(Action.NONE, qr.tick(2000), "an unrequested reply pauses polling");
        qr.status(2100, 48, null);
        equal(Action.NONE, qr.tick(6000), "app traffic keeps the bridge paused");
        equal(Action.QUERY, qr.tick(2100 + 3 * QUERY_SEC * 1000), "resumes once the app goes quiet");
    }

    private static void confirmsOnceAfterGrace() {
        QrLogin qr = started();
        qr.tick(0);
        qr.status(500, 0, "10001");
        equal(Action.NONE, qr.tick(1000), "waits out the grace period");
        equal(Action.CONFIRM, qr.tick(500 + QrLogin.CONFIRM_GRACE_MS), "confirms after grace");
        equal("10001", qr.account(), "confirms the scanned account");
        equal(Action.NONE, qr.tick(4000), "confirms only once");
    }

    private static void leavesSigningToTheApp() {
        QrLogin qr = started();
        qr.tick(0);
        qr.status(500, 0, "10001");
        qr.signed(900, 0);
        equal(Action.NONE, qr.tick(500 + QrLogin.CONFIRM_GRACE_MS), "the app already asked for the session");

        QrLogin polledByApp = started();
        polledByApp.tick(0);
        polledByApp.status(200, 48, null);
        polledByApp.status(400, 0, "10001");
        equal(Action.NONE, polledByApp.tick(5000), "a confirmation the app polled for is left to the app");
        check(!polledByApp.loggedIn(), "the app finished that login");
    }

    private static void refreshesWithinGrantedBudget() {
        QrLogin unattended = started();
        equal(Action.NONE, unattended.tick(EXPIRE_SEC * 1000), "app-fetched codes are not replaced");

        QrLogin qr = new QrLogin();
        qr.grant(2);
        for (int round = 0; round < 2; round++) {
            qr.image(0, EXPIRE_SEC, QUERY_SEC);
            equal(Action.REFRESH, qr.tick(EXPIRE_SEC * 1000), "replaces expired code " + round);
            equal(Action.NONE, qr.tick(EXPIRE_SEC * 1000 + 1000), "one refresh per expiry " + round);
        }
        qr.image(0, EXPIRE_SEC, QUERY_SEC);
        equal(Action.NONE, qr.tick(EXPIRE_SEC * 1000), "stops when the budget is spent");
    }

    private static void retriesARefreshThatBroughtNoCode() {
        QrLogin qr = started();
        qr.grant(2);
        long expiry = EXPIRE_SEC * 1000;
        equal(Action.REFRESH, qr.tick(expiry), "replaces the expired code");
        equal(Action.NONE, qr.tick(expiry + QrLogin.REFRESH_TIMEOUT_MS - 1), "waits for the new code");
        equal(Action.REFRESH, qr.tick(expiry + QrLogin.REFRESH_TIMEOUT_MS), "asks again when none arrived");
        equal(Action.NONE, qr.tick(expiry + 2 * QrLogin.REFRESH_TIMEOUT_MS), "stops when the budget is spent");
    }

    private static void treatsRejectedCodesAsExpired() {
        QrLogin qr = started();
        qr.grant(1);
        qr.tick(0);
        qr.status(300, 54, null);
        equal(Action.REFRESH, qr.tick(1000), "a rejected code is replaced");

        QrLogin failed = started();
        failed.grant(1);
        failed.tick(0);
        failed.status(300, 0, "10001");
        long confirmAt = 300 + QrLogin.CONFIRM_GRACE_MS;
        failed.tick(confirmAt);
        failed.signed(confirmAt + 500, 1);
        equal(Action.REFRESH, failed.tick(confirmAt + 1000), "a failed sign-in is replaced");
    }

    private static void timesOutUnansweredSigning() {
        QrLogin qr = started();
        qr.grant(1);
        qr.tick(0);
        qr.status(300, 0, "10001");
        long confirmAt = 300 + QrLogin.CONFIRM_GRACE_MS;
        qr.tick(confirmAt);
        equal(Action.NONE, qr.tick(confirmAt + QrLogin.SIGN_TIMEOUT_MS - 1), "waits for the session");
        equal(Action.REFRESH, qr.tick(confirmAt + QrLogin.SIGN_TIMEOUT_MS), "gives up on a silent sign-in");
    }

    private static void reportsWhoFinishedTheLogin() {
        QrLogin qr = started();
        qr.tick(0);
        qr.status(300, 0, "10001");
        qr.tick(300 + QrLogin.CONFIRM_GRACE_MS);
        check(qr.loggedIn(), "the bridge finished this login");
        check(!qr.loggedIn(), "login is reported once");
        equal(Action.NONE, qr.tick(EXPIRE_SEC * 1000), "idle after login");
    }

    private static void defaultsMissingExpiry() {
        QrLogin qr = new QrLogin();
        qr.grant(1);
        qr.image(0, 0, 0);
        equal(Action.QUERY, qr.tick(0), "polls without server timings");
        qr.status(100, 48, null);
        equal(Action.QUERY, qr.tick(1000), "falls back to a one-second interval");
        long expiry = QrLogin.DEFAULT_EXPIRE_SEC * 1000;
        check(qr.tick(expiry - 1) != Action.REFRESH, "valid until the default expiry");
        equal(Action.REFRESH, qr.tick(expiry), "expires at the default");
    }

    private static void keepsPollingThroughTransportErrors() {
        QrLogin qr = started();
        qr.grant(1);
        qr.tick(0);
        qr.status(300, -1000, null);
        equal(Action.QUERY, qr.tick(2000), "a transport error keeps the code alive");
    }

    private static void creditsLateRepliesToEarlierQueries() {
        QrLogin qr = started();
        qr.tick(0);
        equal(Action.QUERY, qr.tick(QrLogin.LOST_REPLY_MS), "reissues a slow query");
        qr.status(12_000, 53, null);
        qr.status(12_200, 0, "10001");
        equal(Action.CONFIRM, qr.tick(12_200 + QrLogin.CONFIRM_GRACE_MS), "late replies still count as the bridge's");
    }

    private static void skipsConfirmWhenTheAppAnswersDuringGrace() {
        QrLogin qr = started();
        qr.tick(0);
        qr.status(500, 0, "10001");
        qr.status(800, 0, "10001");
        equal(Action.NONE, qr.tick(500 + QrLogin.CONFIRM_GRACE_MS), "the polling app signs on its own");
        check(!qr.loggedIn(), "the app finished that login");
    }

    private static void waitsOutAcceptedSignIns() {
        QrLogin qr = started();
        qr.grant(1);
        qr.tick(0);
        qr.status(300, 0, "10001");
        long confirmAt = 300 + QrLogin.CONFIRM_GRACE_MS;
        qr.tick(confirmAt);
        qr.signed(confirmAt + 500, 0);
        qr.signed(confirmAt + 900, 1);
        equal(Action.NONE, qr.tick(confirmAt + 2 * QrLogin.SIGN_TIMEOUT_MS), "an accepted sign-in is never replaced");
        check(qr.loggedIn(), "the bridge still owns that login");
    }

    private static void dropsTheBudgetOnLogin() {
        QrLogin qr = started();
        qr.grant(3);
        qr.loggedIn();
        qr.image(0, EXPIRE_SEC, QUERY_SEC);
        equal(Action.NONE, qr.tick(EXPIRE_SEC * 1000), "a later app-fetched code is not replaced");
    }
}
