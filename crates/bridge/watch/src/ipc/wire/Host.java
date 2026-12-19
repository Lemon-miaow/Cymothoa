package ipc.wire;

import ipc.wire.core.HostException;
import ipc.wire.core.Reflect;

final class Host {
    private static final String MOBILE_QQ = "mqq.app.MobileQQ";
    private static final String KERNEL_SERVICE = "com.tencent.qqnt.kernel.api.IKernelService";
    private static final String WT_LOGIN_SERVICE = "com.tencent.qqnt.account.wtlogin.api.IWtLoginService";
    private static final String NET_CONN_INFO = "com.tencent.mobileqq.msf.core.NetConnInfoCenter";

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
        // The app keeps MSF offline until its privacy screen is accepted, so a fetch would vanish silently.
        if (!Boolean.TRUE.equals(Reflect.call(app, "isUserAllow"))) {
            throw new HostException("privacy policy not accepted on host screen");
        }
        Object wtLogin = runtimeService(runtime, WT_LOGIN_SERVICE);
        Object appId = Reflect.call(app, "getAppId");
        return (Integer) Reflect.call(wtLogin, "fetchCodeSigVerifyLogin", appId, null);
    }

    long serverTimeMillis() throws Exception {
        return (Long) Reflect.callStatic(type(NET_CONN_INFO), "getServerTimeMillis");
    }

    private Object application() throws Exception {
        return type(MOBILE_QQ).getField("sMobileQQ").get(null);
    }

    private Object runtimeService(Object runtime, String iface) throws Exception {
        return Reflect.call(runtime, "getRuntimeService", type(iface), "");
    }
}
