package ipc.wire;

import ipc.wire.core.HostException;
import ipc.wire.core.PromiseCall;
import ipc.wire.core.Reflect;

import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/** Web cookies (pskey) from the host's own wtlogin ticket store, refreshed by the host when they expire. */
final class Tickets {
    static final String DEFAULT_DOMAIN = "qun.qq.com";
    private static final long QQ_APP_ID = 16L;
    private static final long WAIT_MS = 10_000;

    private final Bridge bridge;

    Tickets(Bridge bridge) {
        this.bridge = bridge;
    }

    /** Answers in the desktop shape {domainPskeyMap: {domain: pskey}, uin}. */
    Map<String, Object> pskeys(List<Object> requested) throws Exception {
        List<String> domains = new ArrayList<>();
        for (Object domain : requested) {
            String name = domain == null ? "" : String.valueOf(domain).trim();
            if (!name.isEmpty()) {
                domains.add(name);
            }
        }
        if (domains.isEmpty()) {
            domains.add(DEFAULT_DOMAIN);
        }
        Object runtime = bridge.host.runtime();
        String account = runtime == null ? null : bridge.host.account(runtime);
        if (account == null || account.isEmpty() || "0".equals(account)) {
            throw new HostException("not logged in");
        }
        Object ticket = fetch(bridge.host.tickets(runtime), account, domains);
        Map<String, Object> keys = new LinkedHashMap<>();
        for (String domain : domains) {
            keys.put(domain, pskey(ticket, domain));
        }
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("domainPskeyMap", keys);
        out.put("uin", account);
        return out;
    }

    String pskey(String domain) throws Exception {
        Map<?, ?> keys = (Map<?, ?>) pskeys(Collections.<Object>singletonList(domain)).get("domainPskeyMap");
        return (String) keys.get(domain);
    }

    // The host rewrites the domain array while checking expiry, so every call gets a fresh one.
    private Object fetch(Object service, String account, List<String> domains) throws Exception {
        PromiseCall call = new PromiseCall("pskey fetch");
        Object promise = call.promise(bridge.host.type(Host.TICKET_PROMISE));
        Object returned = Reflect.call(service, "getPskey", account, QQ_APP_ID, domains.toArray(new String[0]), promise);
        return call.await(returned, WAIT_MS);
    }

    private static String pskey(Object ticket, String domain) throws Exception {
        Object keys = ticket == null ? null : Reflect.field(ticket, "_pskey_map");
        Object raw = keys instanceof Map ? ((Map<?, ?>) keys).get(domain) : null;
        if (raw instanceof byte[] && ((byte[]) raw).length > 0) {
            return new String((byte[]) raw, StandardCharsets.UTF_8);
        }
        throw new HostException("host returned no pskey for " + domain);
    }
}
