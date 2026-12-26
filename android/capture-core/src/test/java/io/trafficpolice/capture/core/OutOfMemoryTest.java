package io.trafficpolice.capture.core;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;
import static org.junit.Assume.assumeTrue;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.InputStream;
import java.util.Arrays;
import java.util.List;
import java.util.concurrent.TimeUnit;
import org.junit.After;
import org.junit.Test;

/**
 * An app that runs out of memory while it is captured: capture gives back what it keeps, loses at
 * most the events it was at (and says so), and never ends the app. Until 0.5.2 the writer's
 * thread died of it, on Android the app with it (CI's API 29 emulator, whose apps get 16 MB).
 */
public final class OutOfMemoryTest {
    /** A platform on which writing a log line fails too, as formatting a stack trace does. */
    private static final class NoMemoryPlatform implements Platform {
        final TestPlatform real = new TestPlatform(false);

        @Override
        public long nanoTime() {
            return real.nanoTime();
        }

        @Override
        public long wallMillis() {
            return real.wallMillis();
        }

        @Override
        public long[] trafficCounters() {
            return null;
        }

        @Override
        public AppInfo app() {
            return real.app();
        }

        @Override
        public DeviceInfo device() {
            return real.device();
        }

        @Override
        public void log(int level, String message, Throwable error) {
            if (level >= LOG_WARN) {
                throw new OutOfMemoryError("simulated: no memory for a log line");
            }
        }
    }

    private CaptureRuntime rt;

    private CaptureRuntime start(Platform platform) {
        CaptureRuntime.Options o = new CaptureRuntime.Options();
        o.sampleTraffic = false;
        CaptureRuntime current = CaptureRuntime.current();
        if (current != null) {
            current.stop();
        }
        rt = CaptureRuntime.start(platform, o);
        return rt;
    }

    @After
    public void stop() {
        if (rt != null) {
            rt.stop();
        }
    }

    private static Txn request(CaptureRuntime rt, String url) {
        Recorder.RequestInfo r = new Recorder.RequestInfo();
        r.call = rt.recorder().newCallId();
        r.method = "GET";
        r.url = url;
        r.clientKind = "okhttp";
        Txn t = rt.recorder().start(r);
        t.request.end("none");
        t.response(200, "OK", "h2", new String[0], null);
        return t;
    }

    /** Hooks report their errors from their {@code catch}, on the app's threads. */
    @Test
    public void reportingAnErrorNeverThrows() throws Exception {
        CaptureRuntime rt = start(new NoMemoryPlatform());
        rt.internalError("test", new OutOfMemoryError("simulated"));
        rt.internalError("test", new IllegalStateException("simulated"));
        try (TestHost host = TestHost.connect(rt)) {
            Txn t = request(rt, "https://example.com/after");
            t.done();
            host.await(m -> "done".equals(m.t()) && m.txn == t.id, 5000);
        }
    }

    /** The event that fails is counted as dropped, and those after it arrive. */
    @Test
    public void theWriterGoesOnAfterAnEventItCannotEncode() throws Exception {
        CaptureRuntime rt = start(new NoMemoryPlatform());
        try (TestHost host = TestHost.connect(rt)) {
            final Txn t = request(rt, "https://example.com/lost");
            rt.queue.offer(new Event(rt.platform.nanoTime(), t.id) {
                @Override
                byte[] encode(long seq) {
                    throw new OutOfMemoryError("simulated");
                }
            });
            t.done();
            host.await(m -> "done".equals(m.t()) && m.txn == t.id, 5000);
            // told with the next events
            request(rt, "https://example.com/next").done();
            TestHost.Msg dropped = host.awaitType("dropped", 5000);
            assertEquals(1, dropped.num("events"));
            assertEquals(Arrays.<Object>asList(t.id), dropped.list("txns"));
        }
    }

    /** What the VM freed is not replayed and costs nothing; what follows is kept. */
    @Test
    public void theRingGivesItsMemoryBack() {
        ReplayRing ring = new ReplayRing(100, 1 << 20);
        long seq = 1;
        for (long txn = 1; txn <= 3; txn++, seq++) {
            Event e = new Event.Mark(seq, txn, "m");
            ring.add(seq, e, e.encode(seq));
        }
        assertEquals(3, ring.after(0).size());
        ring.free();
        assertEquals("freed frames are not replayed", 0, ring.after(0).size());
        // transaction 3 goes on, and 4 starts
        for (long txn = 3; txn <= 4; txn++, seq++) {
            Event e = new Event.Mark(seq, txn, "m");
            ring.add(seq, e, e.encode(seq));
        }
        List<ReplayRing.Entry> kept = ring.after(0);
        assertEquals(2, kept.size());
        assertEquals(4, kept.get(0).seq);
        long cost = 0;
        for (ReplayRing.Entry e : kept) {
            cost += ReplayRing.TXN_OVERHEAD + ReplayRing.FRAME_OVERHEAD + e.frame.length;
        }
        assertEquals("only what is kept counts", cost, ring.bytes());
        ring.clear();
        assertEquals(0, ring.bytes());
        assertEquals(0, ring.after(0).size());
    }

    /** Bytes that could not be copied are a gap where they were, not a shorter body. */
    @Test
    public void bytesThatCouldNotBeCopiedAreAGap() throws Exception {
        CaptureRuntime rt = start(new TestPlatform(false));
        try (TestHost host = TestHost.connect(rt)) {
            Txn t = request(rt, "https://example.com/gap");
            byte[] hundred = new byte[100];
            t.response.write(hundred, 0, 100);
            try {
                t.response.write((to, at, len) -> {
                    throw new OutOfMemoryError("simulated");
                }, 50);
            } catch (OutOfMemoryError expected) {
                // the hook reports it
            }
            t.response.write(hundred, 0, 100);
            t.response.end("complete");
            t.done();
            host.await(m -> "done".equals(m.t()) && m.txn == t.id, 5000);
            StringBuilder offsets = new StringBuilder();
            for (TestHost.Msg m : host.ofTxn(t.id)) {
                if (m.data != null) {
                    offsets.append(m.offset).append('+').append(m.data.length).append(' ');
                }
            }
            assertEquals("0+100 150+100 ", offsets.toString());
            TestHost.Msg end = host.await(m -> "body_end".equals(m.t()) && m.txn == t.id && "response".equals(m.str("dir")), 1000);
            assertEquals(250, end.num("bytes"));
            assertEquals("the device sent more than arrived: the host shows a gap", 250, end.num("captured"));
        }
    }

    /** Budgets follow the heap: a quarter of it for the ring and a sixteenth for the queue, at most 32 and 8 MB. */
    @Test
    public void budgetsFollowTheHeap() {
        CaptureRuntime.Options o = new CaptureRuntime.Options();
        long heap = Runtime.getRuntime().maxMemory();
        assertEquals(Math.min(32L << 20, heap / 4), o.ringBytes);
        assertEquals(Math.min(8L << 20, heap / 16), o.queueBytes);
    }

    /**
     * The real thing: a process with a 16 MB heap downloads 60 MB while it is captured, next to
     * memory of its own, and then runs its heap full. It is still there, capture still works, and
     * no thread died.
     */
    @Test
    public void aProcessWithASmallHeapLives() throws Exception {
        assumeTrue("once is enough: it does not depend on OkHttp", System.getProperty("trafficpolice.okhttp") == null);
        String java = System.getProperty("java.home") + File.separator + "bin" + File.separator + "java";
        Process p = new ProcessBuilder(java, "-Xmx16m", "-cp", System.getProperty("java.class.path"),
                SmallHeap.class.getName()).redirectErrorStream(true).start();
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        byte[] buf = new byte[8192];
        try (InputStream in = p.getInputStream()) {
            for (int n; (n = in.read(buf)) != -1; ) {
                out.write(buf, 0, n);
            }
        }
        assertTrue("ends by itself", p.waitFor(30, TimeUnit.SECONDS));
        String text = out.toString("UTF-8");
        assertEquals(text, 0, p.exitValue());
        assertTrue(text, text.contains("lives"));
        assertFalse(text, text.contains("UNCAUGHT"));
    }

    /** What {@link #aProcessWithASmallHeapLives} runs. */
    public static final class SmallHeap {
        public static void main(String[] args) throws Exception {
            Thread.setDefaultUncaughtExceptionHandler((thread, e) -> {
                System.out.println("UNCAUGHT in " + thread.getName() + ": " + e);
                System.exit(3); // as Android does
            });
            TestPlatform platform = new TestPlatform(false);
            CaptureRuntime rt = TestPlatform.runtime(platform, true);
            byte[] own = new byte[6 << 20]; // the app's
            byte[] read = new byte[8192];
            Arrays.fill(read, (byte) 'x');
            for (int file = 0; file < 12; file++) {
                Txn t = request(rt, "https://example.com/model" + file);
                for (int at = 0; at < 5 << 20; at += read.length) {
                    try {
                        t.response.write(read, 0, read.length);
                    } catch (Throwable e) {
                        rt.internalError("test.write", e); // as the hooks do
                    }
                }
                t.response.end("complete");
                t.done();
            }
            // now the app itself fills the heap, as far as it goes
            java.util.ArrayList<byte[]> filled = new java.util.ArrayList<>();
            try {
                while (true) {
                    filled.add(new byte[64 << 10]);
                    request(rt, "https://example.com/full").done();
                }
            } catch (OutOfMemoryError e) {
                filled.clear();
            }
            try (TestHost host = TestHost.connect(rt)) {
                Txn t = request(rt, "https://example.com/after");
                t.done();
                host.await(m -> "done".equals(m.t()) && m.txn == t.id, 10_000);
            }
            System.out.println("lives, with " + own.length + " bytes of its own");
            System.exit(0);
        }
    }

    /** Chunks are the frames of PROTOCOL.md §5, whatever they were made from. */
    @Test
    public void aChunkFromASourceIsTheSameFrame() {
        final byte[] bytes = new byte[5000];
        for (int i = 0; i < bytes.length; i++) {
            bytes[i] = (byte) (i * 7);
        }
        byte[] frame = Frames.body(bytes.length);
        System.arraycopy(bytes, 0, frame, Frames.BODY_AT, bytes.length);
        byte[] sent = new Event.Chunk(77, 3, Frames.DIR_REQUEST, 1234, frame).encode(9);
        assertEquals(bytes.length + Frames.BODY_HEADER + 1, new java.math.BigInteger(1, Arrays.copyOf(sent, 4)).intValue());
        assertEquals(Frames.TYPE_BODY, sent[4]);
        assertEquals(9, Frames.getLong(sent, 5));
        assertEquals(3, Frames.getLong(sent, 13));
        assertEquals(Frames.DIR_REQUEST, sent[21]);
        assertEquals(77, Frames.getLong(sent, 23));
        assertEquals(1234, Frames.getLong(sent, 31));
        assertArrayEquals(bytes, Arrays.copyOfRange(sent, Frames.BODY_AT, sent.length));
    }
}
