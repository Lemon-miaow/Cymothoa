package ipc.wire.core;

import java.lang.reflect.Field;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.util.ArrayList;
import java.util.List;

/** Public-member reflection over host objects whose concrete classes may be package-private. */
public final class Reflect {
    private Reflect() {}

    public static List<Method> methods(Class<?> type, String name) {
        List<Method> out = new ArrayList<>();
        for (Method m : type.getMethods()) {
            if (m.getName().equals(name)) {
                m.setAccessible(true);
                out.add(m);
            }
        }
        return out;
    }

    public static Object call(Object target, String name, Object... args) throws Exception {
        if (target == null) {
            throw new HostException("host method unavailable: " + name);
        }
        return invoke(match(target.getClass(), name, args), target, args);
    }

    public static Object callStatic(Class<?> type, String name, Object... args) throws Exception {
        Method m = match(type, name, args);
        if (!Modifier.isStatic(m.getModifiers())) {
            throw new HostException("host method is not static: " + name);
        }
        return invoke(m, null, args);
    }

    public static Object invoke(Method m, Object target, Object[] args) throws Exception {
        try {
            return m.invoke(target, args);
        } catch (InvocationTargetException e) {
            Throwable cause = e.getCause();
            if (cause instanceof Exception) {
                throw (Exception) cause;
            }
            throw new HostException(m.getName() + " failed: " + cause);
        }
    }

    public static Object field(Object target, String name) throws Exception {
        Field f = target.getClass().getField(name);
        f.setAccessible(true);
        return f.get(target);
    }

    public static void setField(Object target, String name, Object value) throws Exception {
        if (target == null) {
            throw new HostException("host field unavailable: " + name);
        }
        Field f = target.getClass().getField(name);
        f.setAccessible(true);
        f.set(target, value);
    }

    private static Method match(Class<?> type, String name, Object[] args) throws HostException {
        for (Method m : methods(type, name)) {
            if (accepts(m.getParameterTypes(), args)) {
                return m;
            }
        }
        throw new HostException("host method unavailable: " + type.getSimpleName() + "." + name);
    }

    private static boolean accepts(Class<?>[] params, Object[] args) {
        if (params.length != args.length) {
            return false;
        }
        for (int i = 0; i < params.length; i++) {
            Class<?> p = params[i];
            Object a = args[i];
            if (a == null ? p.isPrimitive() : !Defaults.boxed(p).isInstance(a)) {
                return false;
            }
        }
        return true;
    }
}
