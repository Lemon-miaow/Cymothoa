package ipc.wire.core;

import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

/** Completes a host call that answers either with its return value or later through a Done/Failed/Timeout promise. */
public final class PromiseCall extends ProxyHandler {
    private final String label;
    private final CompletableFuture<Object> answer = new CompletableFuture<>();

    public PromiseCall(String label) {
        this.label = label;
    }

    public Object promise(Class<?> promiseType) {
        return create(promiseType, this);
    }

    public Object await(Object returned, long timeoutMs) throws Exception {
        if (returned != null) {
            return returned;
        }
        try {
            return answer.get(timeoutMs, TimeUnit.MILLISECONDS);
        } catch (TimeoutException e) {
            throw new HostException(label + " did not answer within " + timeoutMs + " ms");
        } catch (ExecutionException e) {
            throw (HostException) e.getCause();
        }
    }

    @Override
    protected void handle(String method, Object[] args) {
        Object value = args.length > 0 ? args[0] : null;
        if ("Done".equals(method)) {
            answer.complete(value);
            return;
        }
        answer.completeExceptionally(new HostException(label + " " + method + ": " + describe(value)));
    }

    private static String describe(Object error) {
        try {
            return Reflect.call(error, "getType") + " " + Reflect.call(error, "getMessage");
        } catch (Exception e) {
            return String.valueOf(error);
        }
    }
}
