package ipc.wire.core;

import java.lang.reflect.Method;
import java.lang.reflect.Type;
import java.util.Collection;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

/** Invokes a host method with JSON arguments, completing through its trailing callback when it has one. */
public final class HostCall {
    public static final long CALLBACK_TIMEOUT_MS = 15_000;

    private final String label;
    private final String callbackName;
    private final CompletableFuture<Object[]> reply = new CompletableFuture<>();

    private HostCall(String label, String callbackName) {
        this.label = label;
        this.callbackName = callbackName;
    }

    public static HostCall start(Object target, String label, String name, List<?> args) throws Exception {
        if (target == null) {
            throw HostException.unavailable(label);
        }
        List<Method> candidates = Reflect.methods(target.getClass(), name);
        if (candidates.isEmpty()) {
            throw HostException.unavailable(label);
        }
        IllegalArgumentException mismatch = null;
        for (boolean withCallback : new boolean[] {false, true}) {
            for (Method m : candidates) {
                if (!fits(m, args.size(), withCallback)) {
                    continue;
                }
                Object[] converted;
                try {
                    converted = convert(genericParams(m), args, m.getParameterTypes().length);
                } catch (IllegalArgumentException e) {
                    mismatch = mismatch == null ? e : mismatch;
                    continue;
                }
                return invoke(target, label, m, converted, withCallback);
            }
        }
        if (mismatch != null) {
            throw new HostException("bad arguments for " + label + ": " + mismatch.getMessage());
        }
        throw new HostException("no " + label + " overload takes " + args.size() + " arguments");
    }

    private static HostCall invoke(Object target, String label, Method m, Object[] args, boolean withCallback)
            throws Exception {
        if (!withCallback) {
            HostCall call = new HostCall(label, null);
            call.reply.complete(new Object[] {Reflect.invoke(m, target, args)});
            return call;
        }
        Class<?> callbackType = m.getParameterTypes()[args.length - 1];
        CallbackShape.requireNames(label, callbackType.getSimpleName());
        HostCall call = new HostCall(label, callbackType.getSimpleName());
        args[args.length - 1] = ProxyHandler.create(callbackType, call.new Reply());
        Reflect.invoke(m, target, args);
        return call;
    }

    private static boolean fits(Method m, int argCount, boolean withCallback) {
        Class<?>[] params = m.getParameterTypes();
        if (!withCallback) {
            return params.length == argCount;
        }
        return params.length == argCount + 1 && isCallback(params[argCount]);
    }

    private static boolean isCallback(Class<?> type) {
        return type.isInterface()
                && !Collection.class.isAssignableFrom(type)
                && !Map.class.isAssignableFrom(type);
    }

    // Interface declarations keep generic signatures even when the implementing proxy class loses them.
    private static Type[] genericParams(Method m) {
        for (Class<?> iface : m.getDeclaringClass().getInterfaces()) {
            try {
                return iface.getMethod(m.getName(), m.getParameterTypes()).getGenericParameterTypes();
            } catch (NoSuchMethodException ignored) {
            }
        }
        return m.getGenericParameterTypes();
    }

    private static Object[] convert(Type[] params, List<?> args, int slots) {
        Object[] out = new Object[slots];
        for (int i = 0; i < args.size(); i++) {
            out[i] = Marshal.fromTree(args.get(i), params[i]);
        }
        return out;
    }

    public boolean hasCallback() {
        return callbackName != null;
    }

    public CompletableFuture<Object[]> reply() {
        return reply;
    }

    /** Returns the callback arguments, or a single-element array holding the direct return value. */
    public Object[] await(long timeoutMs) throws Exception {
        try {
            return reply.get(timeoutMs, TimeUnit.MILLISECONDS);
        } catch (TimeoutException e) {
            throw new HostException("host callback timed out: " + label);
        } catch (ExecutionException e) {
            throw new HostException(label + " failed: " + e.getCause());
        }
    }

    public Object resultTree(long timeoutMs) throws Exception {
        Object[] args = await(timeoutMs);
        return hasCallback() ? CallbackShape.toTree(callbackName, args) : Marshal.toTree(args[0]);
    }

    public static int code(Object[] callbackArgs) {
        return callbackArgs.length > 0 && callbackArgs[0] instanceof Integer ? (Integer) callbackArgs[0] : 0;
    }

    public static String message(Object[] callbackArgs) {
        return callbackArgs.length > 1 && callbackArgs[1] != null ? String.valueOf(callbackArgs[1]) : "";
    }

    private final class Reply extends ProxyHandler {
        @Override
        protected void handle(String method, Object[] args) {
            reply.complete(args.clone());
        }
    }
}
