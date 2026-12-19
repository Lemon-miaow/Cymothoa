package mqq.observer;

public interface BusinessObserver {
    void onReceive(int type, boolean isSuccess, android.os.Bundle data);
}
