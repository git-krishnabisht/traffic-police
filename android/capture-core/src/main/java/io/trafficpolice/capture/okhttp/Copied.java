package io.trafficpolice.capture.okhttp;

import io.trafficpolice.capture.core.Txn;
import okio.Buffer;

/**
 * Bytes in the app's {@link Buffer}, copied from it without taking them out: {@code copyTo} shares
 * the buffer's segments, and only the read into the captured chunk moves bytes.
 */
final class Copied implements Txn.Body.Source {
    private final Buffer shared = new Buffer();
    private Buffer from;
    private long at;

    /** The bytes of {@code buffer} from {@code offset} on. */
    Copied of(Buffer buffer, long offset) {
        from = buffer;
        at = offset;
        return this;
    }

    /** Lets the app's buffer go. */
    void done() {
        from = null;
    }

    @Override
    public void copy(byte[] to, int pos, int len) {
        shared.clear(); // empty, unless the copy before failed
        from.copyTo(shared, at, len);
        at += len;
        while (len > 0) {
            int n = shared.read(to, pos, len);
            if (n < 0) {
                throw new IllegalStateException(len + " bytes short");
            }
            pos += n;
            len -= n;
        }
    }
}
