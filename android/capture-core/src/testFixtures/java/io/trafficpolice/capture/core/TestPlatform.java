package io.trafficpolice.capture.core;

import java.util.concurrent.atomic.AtomicLong;

/**
 * A platform for JVM tests. With {@link #frozen} the clock only moves when the test moves it,
 * which makes encoded frames reproducible (protocol goldens); otherwise it follows real time.
 */
public final class TestPlatform implements Platform {
    public static final long BASE_TS = 5_800_000_000_000L;
    public static final long BASE_WALL_MS = 1_790_658_600_000L;

    public final AtomicLong clock = new AtomicLong(BASE_TS);
    public final boolean frozen;
    public volatile long[] traffic;
    private final long start = System.nanoTime();
    private volatile Thread failingThread;
    private int readingsLeft;

    public TestPlatform(boolean frozen) {
        this.frozen = frozen;
    }

    public void advanceMillis(long ms) {
        clock.addAndGet(ms * 1_000_000L);
    }

    /**
     * Memory runs out at the {@code n}th reading of the clock on this thread from now on, once:
     * capture reads it before each thing it records. 0 takes that back.
     */
    public void failReading(int n) {
        readingsLeft = n;
        failingThread = n == 0 ? null : Thread.currentThread();
    }

    /** Whether {@link #failReading}'s reading came. */
    public boolean failed() {
        return failingThread == null;
    }

    @Override
    public long nanoTime() {
        if (Thread.currentThread() == failingThread && --readingsLeft == 0) {
            failingThread = null;
            throw new OutOfMemoryError("simulated");
        }
        return frozen ? clock.get() : BASE_TS + (System.nanoTime() - start);
    }

    @Override
    public long wallMillis() {
        return BASE_WALL_MS + (nanoTime() - BASE_TS) / 1_000_000L;
    }

    @Override
    public long[] trafficCounters() {
        return traffic;
    }

    @Override
    public AppInfo app() {
        return new AppInfo("io.trafficpolice.test", "io.trafficpolice.test", 4242, 10123, true);
    }

    @Override
    public DeviceInfo device() {
        return new DeviceInfo(36, "16", "traffic-police", "JVM test", "arm64-v8a", new String[] {"arm64-v8a"});
    }

    @Override
    public void log(int level, String message, Throwable error) {
        if (level >= LOG_WARN) {
            System.err.println("[traffic-police] " + message);
            if (error != null) {
                error.printStackTrace();
            }
        }
    }

    /** A started runtime for tests; stop it after the test. */
    public static CaptureRuntime runtime(TestPlatform platform, boolean okhttp) {
        CaptureRuntime.Options o = new CaptureRuntime.Options();
        o.okhttp = okhttp;
        o.clients.put("okhttp", okhttp ? "test" : null);
        o.instance = "0123456789abcdef0123456789abcdef";
        o.sampleTraffic = false;
        CaptureRuntime current = CaptureRuntime.current();
        if (current != null) {
            current.stop();
        }
        return CaptureRuntime.start(platform, o);
    }

    /** Rules (a JSON array of wire-form rules) as a connected host's, without one. */
    public static void rules(CaptureRuntime rt, String array) {
        rt.setRules(new Object(), RuleSet.compile(JsonParser.parseObject("{\"version\":\"v\",\"rules\":" + array + "}")));
    }

    /** Waits until the writer thread has taken everything queued so far. */
    public static void awaitWriter(final CaptureRuntime rt) throws InterruptedException {
        while (true) {
            final java.util.concurrent.CountDownLatch done = new java.util.concurrent.CountDownLatch(1);
            final boolean[] idle = new boolean[1];
            rt.writer.post(new Runnable() {
                @Override
                public void run() {
                    idle[0] = rt.queue.isEmpty();
                    done.countDown();
                }
            });
            if (!done.await(10, java.util.concurrent.TimeUnit.SECONDS)) {
                throw new AssertionError("the writer thread is stuck");
            }
            if (idle[0]) {
                return;
            }
        }
    }

    /** Parses a JSON object (tests use the runtime's own parser). */
    public static java.util.Map<String, Object> json(String text) {
        return JsonParser.parseObject(text);
    }
}
