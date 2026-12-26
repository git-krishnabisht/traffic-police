package io.trafficpolice.capture.core;

import java.io.IOException;
import java.io.InputStream;
import java.util.ArrayList;
import java.util.List;

/**
 * A response's body as the network sent it, for the rules that edit it ({@link RuleRun#read}) and,
 * from its first byte, for the app. The rules read it first, in pieces, and what they read stays
 * here, so the app reads what it would without them: all of a body that is too large for them, or
 * that they have no memory for, and of one that breaks off, what came before that and then the
 * same exception. (Until 0.5.2 it could get the network's own stream, without its start.)
 */
public final class OriginalBody extends InputStream {
    private final InputStream in;
    /** What was read and the app does not have yet: pieces of {@link #piece} bytes, the last one filled in part. */
    private final List<byte[]> pieces = new ArrayList<>();
    private int piece = 64 * 1024;
    private int size;
    /** How much of it the app has. */
    private int given;
    /** The network's stream is at its end, and closed. */
    private boolean ended;
    /** What the network's stream failed with: the app's read fails with it at the same place. */
    private Throwable failure;

    public OriginalBody(InputStream in) {
        this.in = in;
    }

    /**
     * Reads it whole, up to {@code limit} bytes; null when it is larger. The app reads the array
     * too. Any failure leaves what was read for the app.
     *
     * <p>Where memory runs out matters. When there is none for a piece, the network's stream is as
     * it was, and the app reads on in it. When that stream itself fails for want of it, what it
     * gives afterwards may be wrong (it may have counted bytes that it did not hand over): the
     * app's read fails there, too.
     */
    byte[] load(int limit) throws IOException {
        while (!ended) {
            if (size == pieces.size() * piece) {
                pieces.add(new byte[piece]); // before the read, so that nothing read has no place
            }
            int at = size % piece;
            int n;
            try {
                n = in.read(pieces.get(pieces.size() - 1), at, piece - at);
            } catch (IOException | RuntimeException | Error e) {
                failure = e;
                throw e;
            }
            if (n == -1) {
                ended = true;
                close(in);
            } else {
                size += n;
                if (size > limit) {
                    return null;
                }
            }
        }
        byte[] whole = new byte[size];
        for (int i = 0; i * piece < size; i++) {
            System.arraycopy(pieces.get(i), 0, whole, i * piece, Math.min(piece, size - i * piece));
        }
        pieces.clear();
        pieces.add(whole);
        piece = Math.max(1, size);
        return whole;
    }

    /** At its end closing only gives the connection back: a failure of that is nobody's. */
    private static void close(InputStream in) {
        try {
            in.close();
        } catch (IOException | RuntimeException ignored) {
            // read whole
        }
    }

    @Override
    public int read() throws IOException {
        byte[] one = new byte[1];
        return read(one, 0, 1) == -1 ? -1 : one[0] & 0xff;
    }

    @Override
    public int read(byte[] b, int off, int len) throws IOException {
        if (len == 0) {
            return 0;
        }
        if (given == size) {
            if (failure instanceof IOException) {
                throw (IOException) failure;
            } else if (failure instanceof RuntimeException) {
                throw (RuntimeException) failure;
            } else if (failure != null) {
                // the rule took the memory, so it is not for the app to die of it
                throw new IOException("out of memory while a traffic-police rule read the response body", failure);
            }
            return ended ? -1 : in.read(b, off, len);
        }
        int i = given / piece;
        int at = given % piece;
        int n = Math.min(len, Math.min(piece - at, size - given));
        System.arraycopy(pieces.get(i), at, b, off, n);
        given += n;
        if (at + n == piece || given == size) {
            pieces.set(i, null); // the app has it
        }
        return n;
    }

    @Override
    public int available() throws IOException {
        return given < size ? size - given : ended || failure != null ? 0 : in.available();
    }

    @Override
    public void close() throws IOException {
        given = size;
        pieces.clear();
        in.close();
    }
}
