package ipc.wire;

import ipc.wire.core.HostException;
import ipc.wire.core.ProxyHandler;
import ipc.wire.core.Reflect;

import java.io.File;
import java.util.Collections;
import java.util.List;

final class Host {
    private static final String MOBILE_QQ = "mqq.app.MobileQQ";
    private static final String KERNEL_SERVICE = "com.tencent.qqnt.kernel.api.IKernelService";
    private static final String WT_LOGIN_SERVICE = "com.tencent.qqnt.account.wtlogin.api.IWtLoginService";
    private static final String NET_CONN_INFO = "com.tencent.mobileqq.msf.core.NetConnInfoCenter";
    private static final String PRIVACY_POLICY = "com.tencent.mobileqq.app.PrivacyPolicyHelper";
    private static final String AUTO_LOGIN = "mqq.app.AutoLoginUtil";
    private static final String WRAPPER_UTIL = "com.tencent.qqnt.kernel.nativeinterface.QQNTWrapperUtil$CppProxy";
    private static final String TICKET_SERVICE = "com.tencent.qqnt.account.login.api.ITicketRuntimeService";
    private static final String ROUTE = "com.tencent.mobileqq.qroute.QRoute";
    private static final String LINK_HELPER = "com.tencent.qqnt.watch.mainframe.api.IMsfConnHelper";
    private static final String LINK_LISTENER = "com.tencent.qqnt.watch.mainframe.api.IMsfConnPushListener";
    static final String TICKET_PROMISE = "oicq.wlogin_sdk.request.WtTicketPromise";

    private final ClassLoader loader;

    Host(ClassLoader loader) {
        this.loader = loader;
    }

    Class<?> type(String name) throws ClassNotFoundException {
        return Class.forName(name, true, loader);
    }

    Object runtime() throws Exception {
        Object app = application();
        return app == null ? null : Reflect.call(app, "peekAppRuntime");
    }

    boolean isLogin(Object runtime) throws Exception {
        return Boolean.TRUE.equals(Reflect.call(runtime, "isLogin"));
    }

    String account(Object runtime) throws Exception {
        return (String) Reflect.call(runtime, "getAccount");
    }

    String currentUid(Object runtime) throws Exception {
        return (String) Reflect.call(runtime, "getCurrentUid");
    }

    void observe(Object runtime, QrObserver observer) throws Exception {
        Reflect.call(runtime, "registObserver", observer);
    }

    void unobserve(Object runtime, QrObserver observer) throws Exception {
        Reflect.call(runtime, "unRegistObserver", observer);
    }

    /** Returns the registered listener, which the caller must hold because the client keeps it weakly. */
    Object watchLink(ProxyHandler handler) throws Exception {
        Object helper = Reflect.callStatic(type(ROUTE), "api", type(LINK_HELPER));
        Object listener = ProxyHandler.create(type(LINK_LISTENER), handler);
        Reflect.call(helper, "addPushListenerWeak", listener);
        return listener;
    }

    /** Returns the kernel wrapper session once the kernel reports itself initialised. */
    Object wrapperSession(Object runtime) throws Exception {
        Object kernel = runtimeService(runtime, KERNEL_SERVICE);
        if (kernel == null || !Boolean.TRUE.equals(Reflect.call(kernel, "isInit"))) {
            return null;
        }
        return Reflect.call(kernel, "getWrapperSession");
    }

    int refreshQr() throws Exception {
        Object runtime = runtime();
        if (runtime == null) {
            throw new IllegalStateException("app runtime not ready");
        }
        Object app = application();
        acceptPrivacyPolicy(app);
        Object appId = Reflect.call(app, "getAppId");
        return (Integer) Reflect.call(wtLogin(runtime), "fetchCodeSigVerifyLogin", appId, null);
    }

    void queryQr(Object runtime) throws Exception {
        Reflect.call(wtLogin(runtime), "queryCodeResult", (Object) null);
    }

    void loginWithQr(Object runtime, String account) throws Exception {
        Object appId = Reflect.call(application(), "getAppId");
        Reflect.call(wtLogin(runtime), "getStWithQrSig", account, appId, null);
    }

    Object tickets(Object runtime) throws Exception {
        return runtimeService(runtime, TICKET_SERVICE);
    }

    /** Returns the accounts the app's own login screen offers, empty until the first login. */
    List<?> savedAccounts() throws Exception {
        List<?> accounts = (List<?>) Reflect.call(application(), "getAllAccounts");
        return accounts == null ? Collections.emptyList() : accounts;
    }

    void login(Object runtime, Object savedAccount) throws Exception {
        Reflect.call(runtime, "login", savedAccount);
    }

    void keepAutoLogin(String uin) throws Exception {
        Reflect.callStatic(type(AUTO_LOGIN), "setAutoLogin", uin, Boolean.TRUE);
    }

    long serverTimeMillis() throws Exception {
        return (Long) Reflect.callStatic(type(NET_CONN_INFO), "getServerTimeMillis");
    }

    File cacheDir() throws Exception {
        return (File) Reflect.call(application(), "getCacheDir");
    }

    String fileMd5(String path) throws Exception {
        return (String) Reflect.callStatic(type(WRAPPER_UTIL), "genFileMd5Hex", path);
    }

    private Object application() throws Exception {
        return type(MOBILE_QQ).getField("sMobileQQ").get(null);
    }

    // MSF stays offline until this is accepted, and the console's refresh request stands in for the app's consent screen.
    private void acceptPrivacyPolicy(Object app) throws Exception {
        if (userAllowed(app)) {
            return;
        }
        Reflect.callStatic(type(PRIVACY_POLICY), "b", "1");
        if (!userAllowed(app)) {
            throw new HostException("privacy policy consent did not take effect");
        }
    }

    private static boolean userAllowed(Object app) throws Exception {
        return Boolean.TRUE.equals(Reflect.call(app, "isUserAllow"));
    }

    private Object wtLogin(Object runtime) throws Exception {
        return runtimeService(runtime, WT_LOGIN_SERVICE);
    }

    private Object runtimeService(Object runtime, String iface) throws Exception {
        return Reflect.call(runtime, "getRuntimeService", type(iface), "");
    }
}
