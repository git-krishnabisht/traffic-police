package io.trafficpolice.capture.core;

import java.io.IOException;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.ConcurrentLinkedQueue;

/**
 * The single writer thread (ARCHITECTURE.md §4.5): assigns {@code seq}, encodes, appends to the
 * replay ring, and writes to the attached host. Everything that writes to an attached client
 * runs here, so frames never interleave. Nothing that fails here ends it: out of memory, it loses
 * the event it was at, counted as dropped, and goes on.
 */
final class EventWriter implements Runnable {
    /**
     * After a batch, the writer rests this long so the rest of a burst (a request makes about 20
     * events within milliseconds) arrives without waking it event by event.
     */
    private static final long GATHER_MS = 2;
    /** And after a failure this long, so that one that lasts does not keep the processor busy. */
    private static final long RECOVER_MS = 50;
    /** A deque that held more events than this is not kept: its array would stay as large. */
    private static final int KEEP = 4096;

    private final CaptureRuntime rt;
    private final EventQueue queue;
    private final ReplayRing ring;
    private final ConcurrentLinkedQueue<Runnable> tasks = new ConcurrentLinkedQueue<>();
    private volatile boolean running = true;
    private long nextSeq = 1;
    /** Events taken from the queue and not written yet, and bodies with bytes to send (this thread only). */
    private ArrayDeque<Event> taken = new ArrayDeque<>();
    private final List<Txn.Body> due = new ArrayList<>();
    /** The live client; changed on this thread only. */
    private volatile ClientSession client;

    EventWriter(CaptureRuntime rt, EventQueue queue, ReplayRing ring) {
        this.rt = rt;
        this.queue = queue;
        this.ring = ring;
    }

    @Override
    public void run() {
        while (running) {
            try {
                try {
                    round();
                } catch (InterruptedException e) {
                    throw e;
                } catch (Throwable t) {
                    // out of memory, most likely. Until 0.5.2 this ended the thread, and on Android
                    // a thread that ends so takes the app with it
                    rt.internalError("writer", t);
                    Thread.sleep(RECOVER_MS);
                }
            } catch (InterruptedException e) {
                break;
            }
        }
        runTasks();
    }

    /** Waits for work and does it: tasks, then everything queued. */
    private void round() throws InterruptedException {
        runTasks();
        if (taken.isEmpty()) { // else a round that failed left some, and they come first
            // a timeout only while bodies hold gathered bytes (until they are due): every offer,
            // and every task posted (attach, detach, control, stop), wakes it
            taken = queue.take(taken, due);
        }
        sendGathered();
        Event.Dropped dropped = queue.takeDropped(rt.platform.nanoTime());
        int events = taken.size();
        if (dropped != null && !emit(dropped)) {
            queue.notReported(dropped);
        }
        // each event is let go once it is written: its bytes are in its frame
        for (Event e; (e = taken.pollFirst()) != null; ) {
            if (!emit(e)) {
                queue.lost(e);
            }
        }
        if (events > KEEP) {
            taken = new ArrayDeque<>();
        }
        if (events == 0 && dropped == null) {
            return;
        }
        if (client != null) {
            try {
                client.flush();
            } catch (IOException ex) {
                dropClient();
            }
        }
        Thread.sleep(GATHER_MS);
    }

    /** The bytes bodies gathered that have waited long enough; their chunks go in the next round. */
    private void sendGathered() {
        for (Txn.Body body : due) {
            try {
                body.sendDue();
            } catch (Throwable t) {
                rt.internalError("writer.gathered", t);
            }
        }
        due.clear();
    }

    private void runTasks() {
        Runnable r;
        while ((r = tasks.poll()) != null) {
            try {
                r.run();
            } catch (Throwable t) {
                rt.internalError("writer.task", t);
            }
        }
    }

    /** Encodes, keeps and sends one event; false when it could not be encoded. */
    private boolean emit(Event e) {
        byte[] frame;
        try {
            frame = e.encode(nextSeq);
        } catch (Throwable t) {
            rt.internalError("encode", t);
            return false;
        }
        long seq = nextSeq++;
        try {
            ring.add(seq, e, frame);
        } catch (Throwable t) {
            rt.internalError("ring", t); // a host that connects later misses it
        }
        ClientSession c = client;
        if (c != null) {
            try {
                c.write(frame);
            } catch (IOException ex) {
                dropClient();
            } catch (Throwable t) {
                // the frame may be out in part: the host connects again and resumes
                rt.internalError("writer.send", t);
                dropClient();
            }
        }
        return true;
    }

    private void dropClient() {
        ClientSession c = client;
        if (c != null) {
            client = null;
            c.close();
        }
    }

    /** Replays the ring after {@code resumeAfterSeq} to {@code session}, then streams to it. */
    void attach(final ClientSession session, final long resumeAfterSeq) {
        post(new Runnable() {
            @Override
            public void run() {
                if (client != null && client != session) {
                    client.sayGoodbye("replaced", "another host connected");
                    client.close();
                    client = null;
                }
                try {
                    List<ReplayRing.Entry> backlog = ring.after(resumeAfterSeq);
                    Json begin = new Json().obj().kv("t", "replay").kv("phase", "begin");
                    if (!backlog.isEmpty()) {
                        begin.kv("from_seq", backlog.get(0).seq).kv("to_seq", backlog.get(backlog.size() - 1).seq);
                    }
                    session.write(Frames.json(begin.kv("events", backlog.size()).endObj()));
                    for (ReplayRing.Entry entry : backlog) {
                        session.write(entry.frame);
                    }
                    session.write(Frames.json(new Json().obj().kv("t", "replay").kv("phase", "end").endObj()));
                    session.flush();
                    client = session;
                } catch (IOException ex) {
                    session.close();
                } catch (Throwable t) {
                    // no memory for the backlog, say: the host sees the connection end and tries again
                    session.close();
                    rt.internalError("writer.attach", t);
                }
            }
        });
    }

    void detach(final ClientSession session) {
        post(new Runnable() {
            @Override
            public void run() {
                if (client == session) {
                    client = null;
                }
                session.close();
            }
        });
    }

    /** A control message (ack, pong) for {@code session}, written in order with events. */
    void control(final ClientSession session, final byte[] frame) {
        post(new Runnable() {
            @Override
            public void run() {
                if (client == session) {
                    try {
                        client.write(frame);
                        client.flush();
                    } catch (IOException ex) {
                        dropClient();
                    }
                }
            }
        });
    }

    boolean hasClient() {
        return client != null;
    }

    void stop() {
        running = false;
        post(new Runnable() {
            @Override
            public void run() {
                if (client != null) {
                    client.sayGoodbye("shutdown", null);
                }
                dropClient();
            }
        });
    }

    /** Runs {@code r} on the writer thread before the next event. */
    void post(Runnable r) {
        tasks.add(r);
        queue.wake();
    }
}
