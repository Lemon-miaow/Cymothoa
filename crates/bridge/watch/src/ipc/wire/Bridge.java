package ipc.wire;

import ipc.wire.core.Frames;
import ipc.wire.core.Generation;
import ipc.wire.core.LoginState;
import ipc.wire.core.Marshal;
import ipc.wire.core.MediaWatch;
import ipc.wire.core.PushWatch;
import ipc.wire.core.QrLogin;
import ipc.wire.core.Reflect;
import ipc.wire.core.SendWatch;
import ipc.wire.core.Trees;
import ipc.wire.core.ValueWatch;

import java.util.Base64;
import java.util.List;
import java.util.Map;
import java.util.concurrent.Executors;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.SynchronousQueue;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;

/** One attach generation: owns login polling, listener registration and the engine link. */
final class Bridge implements Link.Peer, QrObserver.Listener {
    private static final long POLL_MS = 1000;
    private static final int RPC_WORKERS = 32;
    private static final long RPC_IDLE_SECONDS = 30;
    private static final int QR_SCANNED = 53;
    private static final int AUTO_QR_REFRESHES = 3;

    final Host host;
    final LoginState state = new LoginState();
    final SendWatch sends = new SendWatch();
    final MediaWatch media = new MediaWatch();
    final ValueWatch<Object> groups = new ValueWatch<>();
    final PushWatch<Map<String, Object>> groupDetails = new PushWatch<>();
    final PushWatch<Map<String, Object>> groupNotifies = new PushWatch<>();
    final PushWatch<Map<String, Object>> fileLists = new PushWatch<>();
    final PushWatch<Map<String, Object>> bulletinLists = new PushWatch<>();
    final PushWatch<List<Object>> devices = new PushWatch<>();
    final PushWatch<Map<String, Object>> doubtBuddyReqs = new PushWatch<>();

    private final String generation;
    private final Link link;
    private final ScheduledExecutorService loop = Executors.newSingleThreadScheduledExecutor(Daemons.factory("ipc-wire-loop"));
    // Direct handoff: a call starts now or is refused, so none runs after the engine gave up on it.
    private final ThreadPoolExecutor workers = new ThreadPoolExecutor(0, RPC_WORKERS, RPC_IDLE_SECONDS, TimeUnit.SECONDS,
            new SynchronousQueue<Runnable>(), Daemons.factory("ipc-wire-rpc"));
    private final QrObserver qrObserver = new QrObserver(this);
    private final QrLogin qr = new QrLogin();
    private final KernelListeners listeners;
    private final Rpc rpc;

    private Object watchedRuntime;
    private Object linkListener;
    private volatile Object session;
    private boolean awaitingLogout;
    private volatile boolean stopped;

    private Bridge(String sockPath, String generation, ClassLoader hostLoader) {
        this.generation = generation;
        this.host = new Host(hostLoader);
        this.link = new Link(sockPath, this);
        this.listeners = new KernelListeners(host, new KernelEvents(this));
        this.rpc = new Rpc(this);
    }

    static void launch(String sockPath, String generation, ClassLoader hostLoader) {
        try {
            Bridge bridge = new Bridge(sockPath, generation, hostLoader);
            bridge.loop.scheduleWithFixedDelay(bridge::poll, 0, POLL_MS, TimeUnit.MILLISECONDS);
            bridge.link.start();
        } catch (Throwable ignored) {
        }
    }

    Object session() {
        return session;
    }

    @Override
    public List<String> replay() {
        return state.replay(!Generation.loginTried());
    }

    @Override
    public boolean isCurrent() {
        if (Generation.isCurrent(generation)) {
            return true;
        }
        post(this::stop);
        return false;
    }

    @Override
    public void onLine(String line, long connection) {
        Frames.Call call = Frames.parseCall(line);
        if (call == null || stopped) {
            return;
        }
        try {
            workers.execute(() -> link.reply(connection, answer(call)));
        } catch (RejectedExecutionException e) {
            link.reply(connection, Frames.encodeLine(Frames.replyErr(call.id, "bridge busy")));
        }
    }

    @Override
    public void onQrImage(byte[] png, long expireSec, long querySec) {
        post(() -> {
            qr.image(now(), expireSec, querySec);
            String encoded = Base64.getEncoder().encodeToString(png);
            if (state.qrImage(encoded)) {
                emit(LoginState.qrImageLine(encoded));
            }
        });
    }

    @Override
    public void onQrStatus(int ret, String account) {
        post(() -> {
            qr.status(now(), ret, account);
            if (ret == QR_SCANNED && state.markScanned()) {
                Generation.markLoginTried();
                emit(Frames.event("qr_scanned"));
            }
        });
    }

    @Override
    public void onQrSigned(int ret) {
        post(() -> qr.signed(now(), ret));
    }

    int refreshQr() throws Exception {
        int result = host.refreshQr();
        post(() -> qr.grant(AUTO_QR_REFRESHES));
        return result;
    }

    void onKicked(String tips) {
        post(() -> {
            String heldQr = logout();
            awaitingLogout = true;
            emit(LoginState.logoutLine(tips));
            announceQr(heldQr);
        });
    }

    void onLink(boolean up) {
        post(() -> {
            state.link(up);
            emit(LoginState.linkLine(up));
        });
    }

    void onOnlineStatus(boolean online) {
        post(() -> {
            if (state.loggedIn()) {
                state.online(online);
                emit(LoginState.onlineLine(online));
            }
        });
    }

    void emitRaw(String event, Object hostValue) {
        if (hostValue != null && isCurrent()) {
            link.send(() -> Frames.encodeLine(Frames.rawEvent(event, Marshal.toTree(hostValue))));
        }
    }

    void emitTree(String event, Object tree) {
        if (isCurrent()) {
            link.send(() -> Frames.encodeLine(Frames.rawEvent(event, tree)));
        }
    }

    void emitMsgUpdate(Object record) {
        if (record == null || !isCurrent()) {
            return;
        }
        if (sends.idle()) {
            emitRaw("msg_update", record);
            return;
        }
        Map<String, Object> tree = Trees.object(Marshal.toTree(record));
        sends.offer(tree);
        link.send(() -> Frames.encodeLine(Frames.rawEvent("msg_update", tree)));
    }

    void emitMediaDone(Object info) {
        if (info == null || !isCurrent()) {
            return;
        }
        Map<String, Object> tree = Trees.object(Marshal.toTree(info));
        media.offer(tree);
        link.send(() -> Frames.encodeLine(Frames.rawEvent("rich_media_complete", tree)));
    }

    private void emit(String line) {
        if (isCurrent()) {
            link.send(() -> Frames.encodeLine(line));
        }
    }

    private byte[] answer(Frames.Call call) {
        String line;
        try {
            line = Frames.replyOk(call.id, rpc.dispatch(call.body));
        } catch (Throwable e) {
            line = Frames.replyFailure(call.id, e, describe(e));
        }
        byte[] encoded = Frames.encodeLine(line);
        return encoded != null ? encoded : Frames.encodeLine(Frames.replyErr(call.id, "reply exceeds frame limit"));
    }

    private static String describe(Throwable e) {
        String message = e.getMessage();
        return message == null || message.isEmpty() ? e.getClass().getSimpleName() : message;
    }

    private void poll() {
        try {
            if (!Generation.isCurrent(generation)) {
                stop();
                return;
            }
            Object runtime = host.runtime();
            if (runtime == null) {
                return;
            }
            watchRuntime(runtime);
            watchLink();
            pollLogin(runtime);
            pollSession(runtime);
            pollQr(runtime);
        } catch (Throwable ignored) {
        }
    }

    private void pollQr(Object runtime) throws Exception {
        if (state.loggedIn()) {
            return;
        }
        switch (qr.tick(now())) {
            case QUERY:
                host.queryQr(runtime);
                break;
            case CONFIRM:
                host.loginWithQr(runtime, qr.account());
                break;
            case REFRESH:
                host.refreshQr();
                break;
            default:
                break;
        }
    }

    // AppRuntime keeps observers weakly, so the strong reference lives in this field.
    private void watchRuntime(Object runtime) throws Exception {
        if (runtime == watchedRuntime) {
            return;
        }
        unobserve();
        host.observe(runtime, qrObserver);
        watchedRuntime = runtime;
    }

    // Login must keep working on a client without these callbacks.
    private void watchLink() {
        if (linkListener != null) {
            return;
        }
        try {
            linkListener = host.watchLink(new LinkEvents(this));
        } catch (Exception ignored) {
        }
    }

    private void pollLogin(Object runtime) throws Exception {
        if (!host.isLogin(runtime)) {
            awaitingLogout = false;
            if (state.loggedIn()) {
                String heldQr = logout();
                emit(LoginState.logoutLine(""));
                announceQr(heldQr);
            }
            if (state.openLogin()) {
                emit(LoginState.connectedLine(!Generation.loginTried()));
            }
            return;
        }
        if (awaitingLogout || state.loggedIn()) {
            return;
        }
        String uin = host.account(runtime);
        String uid = host.currentUid(runtime);
        if (isBlank(uin) || "0".equals(uin) || isBlank(uid)) {
            return;
        }
        if (state.login(uin, uid)) {
            Generation.markLoginTried();
            emit(LoginState.loginLine(uin, uid));
            // Only the app's login screen marks the account for auto-login, so a bridge-finished login does it here.
            if (qr.loggedIn()) {
                host.keepAutoLogin(uin);
            }
        }
    }

    private void pollSession(Object runtime) throws Exception {
        if (!state.loggedIn()) {
            return;
        }
        Object wrapper = host.wrapperSession(runtime);
        Object msgService = wrapper == null ? null : Reflect.call(wrapper, "getMsgService");
        if (msgService == null) {
            dropSession();
            return;
        }
        if (wrapper != session) {
            attachSession(wrapper);
        }
        if (state.markSessionReady()) {
            emit(Frames.event("session_ready"));
        }
    }

    private void attachSession(Object wrapper) throws Exception {
        listeners.detach();
        session = null;
        try {
            listeners.attach(wrapper);
        } catch (Exception e) {
            listeners.detach();
            throw e;
        }
        session = wrapper;
    }

    private void dropSession() {
        if (session == null) {
            return;
        }
        listeners.detach();
        session = null;
        state.sessionLost();
        emit(Frames.event("session_lost"));
    }

    private String logout() {
        listeners.detach();
        groups.reset();
        session = null;
        return state.logout();
    }

    private void announceQr(String png) {
        if (png != null) {
            emit(LoginState.qrImageLine(png));
        }
    }

    private void unobserve() {
        if (watchedRuntime == null) {
            return;
        }
        try {
            host.unobserve(watchedRuntime, qrObserver);
        } catch (Exception ignored) {
        }
        watchedRuntime = null;
    }

    private void stop() {
        if (stopped) {
            return;
        }
        stopped = true;
        link.close();
        listeners.detach();
        unobserve();
        linkListener = null;
        workers.shutdownNow();
        loop.shutdownNow();
    }

    private void post(Runnable task) {
        try {
            loop.execute(() -> {
                try {
                    task.run();
                } catch (Throwable ignored) {
                }
            });
        } catch (RejectedExecutionException ignored) {
        }
    }

    private static boolean isBlank(String s) {
        return s == null || s.trim().isEmpty();
    }

    private static long now() {
        return TimeUnit.NANOSECONDS.toMillis(System.nanoTime());
    }
}
