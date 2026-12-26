package io.trafficpolice.capture.core;

import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.LinkedHashSet;
import java.util.List;

/**
 * The bounded queue between app threads and the writer (ARCHITECTURE.md §4.5). App threads
 * never wait: when the byte budget is exceeded the oldest events are dropped and counted, and
 * the writer reports them in a {@code dropped} event. It also keeps the bodies that gathered
 * short writes (Txn.Body), so that the writer sends those bytes when they are due.
 */
final class EventQueue {
    private static final int MAX_DROPPED_TXNS = 100;

    private ArrayDeque<Event> queue = new ArrayDeque<>();
    private final long maxBytes;
    private long bytes;
    private boolean woken;
    /** The writer waits with nothing to do; only then does an offer wake it (a system call). */
    private boolean idle;

    private long droppedEvents;
    private long droppedBytes;
    private final LinkedHashSet<Long> droppedTxns = new LinkedHashSet<>();
    private boolean droppedTxnsTruncated;

    /** Bodies holding gathered bytes, all due when the first of them is (by the writer's clock). */
    private final ArrayList<Txn.Body> gathering = new ArrayList<>();
    private long gatheringDue;

    EventQueue(long maxBytes) {
        this.maxBytes = maxBytes;
    }

    void offer(Event e) {
        e.queued = e.size(); // sized before taking the lock, which every app thread that records takes
        add(e);
    }

    private synchronized void add(Event e) {
        queue.addLast(e);
        bytes += e.queued;
        while (bytes > maxBytes && queue.size() > 1) {
            Event old = queue.pollFirst();
            bytes -= old.queued;
            lost(old);
        }
        if (idle) {
            idle = false;
            notifyAll();
        }
    }

    /**
     * Counts an event that will not reach the host: dropped here, or one the writer took and could
     * not encode (out of memory).
     */
    synchronized void lost(Event e) {
        droppedEvents++;
        droppedBytes += e.queued;
        if (e.txn != 0) {
            lostTxn(e.txn);
        }
    }

    private void lostTxn(long txn) {
        if (!droppedTxns.contains(txn)) {
            if (droppedTxns.size() < MAX_DROPPED_TXNS) {
                droppedTxns.add(txn);
            } else {
                droppedTxnsTruncated = true;
            }
        }
    }

    /**
     * A body gathered bytes (Txn.Body.GATHER_NS): they are due for the writer that long after the
     * first body on the list started gathering. A writer that waits without a timeout is woken to
     * take one.
     */
    synchronized void gathering(Txn.Body body) {
        gathering.add(body);
        if (gathering.size() == 1) {
            gatheringDue = System.nanoTime() + Txn.Body.GATHER_NS;
            if (idle) {
                notifyAll();
            }
        }
    }

    /**
     * Takes every queued event, in order, and leaves {@code empty} to collect the next ones: app
     * threads, which need the lock to record, wait for no copying (until 0.5.2 each event was moved
     * to the writer's list under it). The bodies whose gathered bytes are due go to {@code due}.
     * With no event queued, waits for one, for {@link #wake()}, or until the gathered bytes are
     * due; with none gathered, as long as it takes: an idle app's writer does not wake up at all.
     */
    synchronized ArrayDeque<Event> take(ArrayDeque<Event> empty, List<Txn.Body> due) throws InterruptedException {
        if (queue.isEmpty() && !woken) {
            long millis = 0; // no timeout
            if (!gathering.isEmpty()) {
                millis = (gatheringDue - System.nanoTime() + 999_999) / 1_000_000;
            }
            if (gathering.isEmpty() || millis > 0) {
                idle = true;
                try {
                    wait(millis);
                } finally {
                    idle = false;
                }
            }
        }
        woken = false;
        if (!gathering.isEmpty() && System.nanoTime() - gatheringDue >= 0) {
            due.addAll(gathering);
            gathering.clear();
        }
        ArrayDeque<Event> taken = queue;
        queue = empty;
        bytes = 0;
        return taken;
    }

    synchronized boolean isEmpty() {
        return queue.isEmpty();
    }

    /** What the queued events take, by their estimates (tests). */
    synchronized long bytes() {
        return bytes;
    }

    /** Makes a waiting {@link #take} return so the writer can run its tasks. */
    synchronized void wake() {
        woken = true;
        notifyAll();
    }

    /** Drops since the last call, as a {@code dropped} event, or null. */
    synchronized Event.Dropped takeDropped(long now) {
        if (droppedEvents == 0) {
            return null;
        }
        long[] txns = new long[droppedTxns.size()];
        int i = 0;
        for (long txn : droppedTxns) {
            txns[i++] = txn;
        }
        Event.Dropped d = new Event.Dropped(now, droppedEvents, droppedBytes, txns, droppedTxnsTruncated);
        droppedEvents = 0;
        droppedBytes = 0;
        droppedTxns.clear();
        droppedTxnsTruncated = false;
        return d;
    }

    /** The writer could not send {@code d}: its losses go with the next one. */
    synchronized void notReported(Event.Dropped d) {
        droppedEvents += d.events;
        droppedBytes += d.bytes;
        droppedTxnsTruncated |= d.txnsTruncated;
        for (long txn : d.txns) {
            lostTxn(txn);
        }
    }
}
