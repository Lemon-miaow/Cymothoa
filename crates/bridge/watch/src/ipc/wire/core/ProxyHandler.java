package ipc.wire.core;

import java.lang.reflect.InvocationHandler;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;

/** Base for host interface proxies that never throw back into native code. */
public abstract class ProxyHandler implements InvocationHandler {
    private static final Object[] NO_ARGS = new Object[0];

    public static Object create(Class<?> iface, ProxyHandler handler) {
        return Proxy.newProxyInstance(iface.getClassLoader(), new Class<?>[] {iface}, handler);
    }

    protected abstract void handle(String method, Object[] args);

    @Override
    public final Object invoke(Object proxy, Method method, Object[] args) {
        if (method.getDeclaringClass() == Object.class) {
            return objectMethod(proxy, method.getName(), args);
        }
        try {
            handle(method.getName(), args == null ? NO_ARGS : args);
        } catch (Throwable ignored) {
        }
        return Defaults.of(method.getReturnType());
    }

    private static Object objectMethod(Object proxy, String name, Object[] args) {
        switch (name) {
            case "equals": return proxy == args[0];
            case "hashCode": return System.identityHashCode(proxy);
            default: return "Proxy@" + Integer.toHexString(System.identityHashCode(proxy));
        }
    }
}
