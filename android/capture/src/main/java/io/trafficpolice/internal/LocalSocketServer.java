package io.trafficpolice.internal;

import android.net.Credentials;
import android.net.LocalServerSocket;
import android.net.LocalSocket;
import android.util.Log;
import io.trafficpolice.capture.core.CaptureRuntime;
import io.trafficpolice.capture.core.Transport;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.LinkedHashMap;
import java.util.Map;

/**
 * Listens on the abstract socket {@code @traffic-police_<package>_<pid>} (PROTOCOL.md §2). Only
 * peers running as root (UID 0) or the shell user (UID 2000, which is what adbd connects as for
 * {@code adb forward}) are served; anyone else, such as another app, is closed before a single
 * byte is sent.
 */
final class LocalSocketServer implements Runnable {
    private static final int ROOT_UID = 0;
    private static final int SHELL_UID = 2000;

    private final CaptureRuntime rt;
    private final String name;
    private boolean warnedRejected;

    private LocalSocketServer(CaptureRuntime rt, String name) {
        this.rt = rt;
        this.name = name;
    }

    static void start(CaptureRuntime rt, String name) {
        rt.thread(new LocalSocketServer(rt, name), "traffic-police-server").start();
    }

    @Override
    public void run() {
        LocalServerSocket server;
        try {
            server = new LocalServerSocket(name);
        } catch (IOException e) {
            Map<String, String> data = new LinkedHashMap<>();
            data.put("socket", "@" + name);
            rt.diag("error", "internal_error", "cannot listen on @" + name + ": " + e.getMessage(), data);
            Log.e(AndroidRuntime.TAG, "cannot listen on @" + name, e);
            return;
        }
        while (true) {
            LocalSocket socket = null;
            try {
                socket = server.accept();
                serve(socket);
            } catch (Throwable t) {
                // the socket's own failure, or no memory for the thread that serves it: the server
                // goes on, and the host tries again
                if (socket != null) {
                    close(socket);
                }
                rt.internalError("server", t);
                try {
                    Thread.sleep(250);
                } catch (InterruptedException ie) {
                    return;
                }
            }
        }
    }

    private void serve(LocalSocket socket) {
        int uid;
        try {
            Credentials peer = socket.getPeerCredentials();
            uid = peer.getUid();
        } catch (IOException e) {
            close(socket);
            return;
        }
        if (uid != ROOT_UID && uid != SHELL_UID) {
            close(socket);
            if (!warnedRejected) {
                warnedRejected = true;
                Log.w(AndroidRuntime.TAG, "refused a connection from uid " + uid + " (only adb and root may connect)");
            }
            return;
        }
        rt.serve(new SocketTransport(socket));
    }

    private static void close(LocalSocket s) {
        try {
            s.close();
        } catch (IOException ignored) {
            // nothing to do
        }
    }

    private static final class SocketTransport implements Transport {
        private final LocalSocket socket;

        SocketTransport(LocalSocket socket) {
            this.socket = socket;
        }

        @Override
        public InputStream input() throws IOException {
            return socket.getInputStream();
        }

        @Override
        public OutputStream output() throws IOException {
            return socket.getOutputStream();
        }

        @Override
        public void setReadTimeout(int millis) throws IOException {
            socket.setSoTimeout(millis);
        }

        @Override
        public void close() throws IOException {
            // closing alone does not wake a thread blocked in read on a LocalSocket
            try {
                socket.shutdownInput();
            } catch (IOException ignored) {
                // already shut
            }
            try {
                socket.shutdownOutput();
            } catch (IOException ignored) {
                // already shut
            }
            socket.close();
        }
    }
}
