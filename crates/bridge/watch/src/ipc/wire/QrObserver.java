package ipc.wire;

import android.os.Bundle;

import com.tencent.qqnt.account.wtlogin.QrWtLoginExtObserver;

/** Receives the app's QR broadcasts, which AppRuntime only delivers to QrWtLoginExtObserver subclasses. */
final class QrObserver extends QrWtLoginExtObserver {
    private static final int TYPE_IMAGE = 1;
    private static final int TYPE_STATUS = 2;
    private static final int TYPE_SIGNED = 3;
    private static final int RET_OK = 0;

    interface Listener {
        void onQrImage(byte[] png, long expireSec, long querySec);

        void onQrStatus(int ret, String account);

        void onQrSigned(int ret);
    }

    private final Listener listener;

    QrObserver(Listener listener) {
        this.listener = listener;
    }

    @Override
    public void onReceive(int type, boolean isSuccess, Bundle data) {
        if (data == null) {
            return;
        }
        try {
            int ret = data.getInt("ret", -1);
            byte[] png = data.getByteArray("picBuf");
            if (type == TYPE_IMAGE && ret == RET_OK && png != null) {
                listener.onQrImage(png, data.getLong("expireTime"), data.getLong("queryTime"));
            } else if (type == TYPE_STATUS) {
                listener.onQrStatus(ret, data.getString("account"));
            } else if (type == TYPE_SIGNED) {
                listener.onQrSigned(ret);
            }
        } catch (Throwable ignored) {
        }
    }
}
