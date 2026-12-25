package ipc.wire.core;

import java.util.ArrayDeque;

/** Finishes a QR login itself, yielding whenever unrequested replies show the app's own login screen is polling. */
public final class QrLogin {
    public enum Action { NONE, QUERY, CONFIRM, REFRESH }

    private enum Phase { IDLE, POLLING, CONFIRMING, SIGNING, DEAD, REFRESHING }

    static final long DEFAULT_EXPIRE_SEC = 120;
    static final long CONFIRM_GRACE_MS = 3000;
    static final long LOST_REPLY_MS = 10_000;
    // MSF drops an unanswered query after 30 s and wtlogin answers -1000 after 40 s.
    static final long REPLY_WINDOW_MS = 45_000;
    static final long SIGN_TIMEOUT_MS = 45_000;
    static final long REFRESH_TIMEOUT_MS = 15_000;
    static final long MIN_FOREIGN_SILENCE_MS = 5_000;

    private static final int CONFIRMED = 0;
    private static final int WAITING = 48;
    private static final int SCANNED = 53;

    private final ArrayDeque<Long> queries = new ArrayDeque<>();
    private Phase phase = Phase.IDLE;
    private long intervalMs;
    private long expiresAt;
    private long nextQueryAt;
    private long lastStatusAt;
    private boolean foreign;
    private long confirmAt;
    private long signingSince;
    private boolean signAccepted;
    private String account;
    private boolean signedByBridge;
    private int refreshes;
    private long refreshingSince;

    /** Allows this many automatic replacements of expired or rejected codes. */
    public void grant(int count) {
        refreshes = count;
    }

    public void image(long now, long expireSec, long querySec) {
        phase = Phase.POLLING;
        intervalMs = Math.max(querySec, 1) * 1000;
        expiresAt = now + (expireSec > 0 ? expireSec : DEFAULT_EXPIRE_SEC) * 1000;
        nextQueryAt = now;
        queries.clear();
        lastStatusAt = now;
        foreign = false;
        signAccepted = false;
        account = null;
        signedByBridge = false;
    }

    /** Negative codes are transport failures, after which the app keeps polling the same code. */
    public void status(long now, int ret, String scannedAccount) {
        lastStatusAt = now;
        if (!claimReply(now)) {
            foreign = true;
        }
        if (phase != Phase.POLLING || ret < 0 || ret == WAITING || ret == SCANNED) {
            return;
        }
        if (ret != CONFIRMED) {
            phase = Phase.DEAD;
        } else if (foreign) {
            startSigning(now);
        } else {
            phase = Phase.CONFIRMING;
            confirmAt = now + CONFIRM_GRACE_MS;
            account = scannedAccount;
        }
    }

    /** A failure after an accepted sign-in comes from a duplicate request and is ignored. */
    public void signed(long now, int ret) {
        if (phase == Phase.IDLE || phase == Phase.DEAD || phase == Phase.REFRESHING) {
            return;
        }
        if (ret == CONFIRMED) {
            startSigning(now);
            signAccepted = true;
        } else if (!signAccepted) {
            phase = Phase.DEAD;
        }
    }

    public Action tick(long now) {
        switch (phase) {
            case POLLING: return poll(now);
            case CONFIRMING: return confirm(now);
            case SIGNING:
                if (!signAccepted && now - signingSince >= SIGN_TIMEOUT_MS) {
                    return expire(now);
                }
                return Action.NONE;
            case DEAD: return expire(now);
            case REFRESHING: return now - refreshingSince >= REFRESH_TIMEOUT_MS ? expire(now) : Action.NONE;
            default: return Action.NONE;
        }
    }

    /** The account to pass along with {@link Action#CONFIRM}. */
    public String account() {
        return account;
    }

    /** Ends the attempt once the app reports a login; true when the bridge requested that session. */
    public boolean loggedIn() {
        boolean ours = signedByBridge;
        phase = Phase.IDLE;
        signedByBridge = false;
        refreshes = 0;
        return ours;
    }

    private Action poll(long now) {
        if (now >= expiresAt) {
            return expire(now);
        }
        if (foreign && now - lastStatusAt >= Math.max(3 * intervalMs, MIN_FOREIGN_SILENCE_MS)) {
            foreign = false;
        }
        forgetStaleQueries(now);
        Long last = queries.peekLast();
        boolean replyPending = last != null && now - last < LOST_REPLY_MS;
        if (foreign || replyPending || now < nextQueryAt) {
            return Action.NONE;
        }
        queries.addLast(now);
        nextQueryAt = now + intervalMs;
        return Action.QUERY;
    }

    // The app's login screen signs on every confirmation it receives, so a foreign reply means it already has.
    private Action confirm(long now) {
        if (now < confirmAt) {
            return Action.NONE;
        }
        startSigning(now);
        if (foreign) {
            return Action.NONE;
        }
        signedByBridge = true;
        return Action.CONFIRM;
    }

    private Action expire(long now) {
        if (refreshes <= 0) {
            phase = Phase.IDLE;
            return Action.NONE;
        }
        refreshes--;
        phase = Phase.REFRESHING;
        refreshingSince = now;
        return Action.REFRESH;
    }

    private void startSigning(long now) {
        phase = Phase.SIGNING;
        signingSince = now;
    }

    private boolean claimReply(long now) {
        forgetStaleQueries(now);
        return queries.pollFirst() != null;
    }

    private void forgetStaleQueries(long now) {
        while (!queries.isEmpty() && now - queries.peekFirst() >= REPLY_WINDOW_MS) {
            queries.pollFirst();
        }
    }
}
