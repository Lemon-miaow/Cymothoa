package ipc.wire;

import ipc.wire.core.ProxyHandler;
import ipc.wire.core.Reflect;

import java.util.ArrayList;
import java.util.List;

final class KernelListeners {
    private static final String PACKAGE = "com.tencent.qqnt.kernel.nativeinterface.";
    private static final String[] KINDS = {"Msg", "Group", "Buddy"};

    private final Host host;
    private final ProxyHandler handler;
    private final List<Registration> active = new ArrayList<>();

    KernelListeners(Host host, ProxyHandler handler) {
        this.host = host;
        this.handler = handler;
    }

    void attach(Object session) throws Exception {
        for (String kind : KINDS) {
            Object service = Reflect.call(session, "get" + kind + "Service");
            Object proxy = ProxyHandler.create(host.type(PACKAGE + "IKernel" + kind + "Listener"), handler);
            Object id = Reflect.call(service, "addKernel" + kind + "Listener", proxy);
            active.add(new Registration(service, "removeKernel" + kind + "Listener", id));
        }
    }

    void detach() {
        for (Registration r : active) {
            try {
                Reflect.call(r.service, r.removeMethod, r.id);
            } catch (Exception ignored) {
            }
        }
        active.clear();
    }

    private static final class Registration {
        final Object service;
        final String removeMethod;
        final Object id;

        Registration(Object service, String removeMethod, Object id) {
            this.service = service;
            this.removeMethod = removeMethod;
            this.id = id;
        }
    }
}
