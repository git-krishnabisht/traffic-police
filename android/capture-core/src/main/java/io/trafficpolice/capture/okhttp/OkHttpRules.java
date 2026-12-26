package io.trafficpolice.capture.okhttp;

import io.trafficpolice.capture.core.CaptureRuntime;
import io.trafficpolice.capture.core.OriginalBody;
import io.trafficpolice.capture.core.RuleRun;
import io.trafficpolice.capture.core.Txn;
import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import okhttp3.Call;
import okhttp3.HttpUrl;
import okhttp3.MediaType;
import okhttp3.Request;
import okhttp3.Response;
import okhttp3.ResponseBody;
import okio.BufferedSource;
import okio.Okio;

/**
 * Rules in the network interceptor (PROTOCOL.md §8.4): {@code proceed()} runs once, or not at
 * all when a {@code fail} applies; body actions read the original in full, close it, and deliver
 * the new body without Content-Encoding; status and header actions leave the body streaming.
 */
final class OkHttpRules {
    private OkHttpRules() {}

    /** The rules for a request as it goes on the wire, or null. */
    static RuleRun find(Request request) {
        HttpUrl url = request.url();
        Map<String, List<String>> query = new LinkedHashMap<>();
        for (String name : url.queryParameterNames()) {
            List<String> values = new ArrayList<>();
            for (String v : url.queryParameterValues(name)) {
                values.add(v == null ? "" : v);
            }
            query.put(name, values);
        }
        return RuleRun.find(request.method(), url.scheme(), url.host(), url.port(), url.encodedPath(), query);
    }

    static RuleRun.Cancel cancel(final Call call) {
        return new RuleRun.Cancel() {
            @Override
            public boolean canceled() {
                return call.isCanceled();
            }
        };
    }

    /**
     * Applies the response actions. When {@code txn} is not null its {@code resp} is already
     * recorded; this records the body and completes it (or hands the body to the tee), and the
     * rule reports what changed. Whatever fails, the app gets a response with all of its body, or
     * as much of it as the network gave (the app's own read then fails where the network did).
     */
    static Response apply(RuleRun rules, Request request, Response response, Txn txn, Call call, boolean marks) {
        boolean promisesBody = CaptureInterceptor.promisesBody(request, response);
        ResponseBody body = response.body();
        if (!rules.editsBody()) {
            return apply(rules, response, null, false, promisesBody, txn, call, marks);
        }
        if (body == null || !promisesBody) {
            return apply(rules, response, new byte[0], false, promisesBody, txn, call, marks);
        }
        // read or not, the app gets the original through this: made before the first read
        OriginalBody from = new OriginalBody(body.byteStream());
        Response asItCame = response.newBuilder().body(new StreamBody(body, from)).build();
        try {
            byte[] original = rules.read(from);
            return apply(rules, asItCame, original, original != null, promisesBody, txn, call, marks);
        } catch (Throwable t) {
            // with no memory at all even a catch below can fail (the name it reports is made on
            // its first use): this one needs none
            return asItCame;
        }
    }

    /**
     * {@code original} is the body when it was {@code read} whole, empty when the response has
     * none, or null: then body actions are skipped (or there are none), and the app streams it.
     */
    private static Response apply(RuleRun rules, Response response, byte[] original, boolean read,
            boolean promisesBody, Txn txn, Call call, boolean marks) {
        Response out = response;
        if (txn != null && read) {
            try {
                if (marks) {
                    txn.mark("resp_body_start");
                }
                txn.response.whole(original);
                if (marks) {
                    txn.mark("resp_body_end");
                }
            } catch (Throwable t) {
                internal("okhttp.rules.record", t);
            }
        }
        try {
            RuleRun.Delivered d = rules.editResponse(response.code(), response.message(),
                    OkHttpCompat.headers(response.headers()), original, txn);
            if (d != null) {
                out = edited(out, d);
            }
        } catch (Throwable t) {
            internal("okhttp.rules.edit", t); // the app gets the response as it came
        }
        if (txn != null) {
            try {
                if (original == null && out.body() != null && promisesBody && out.body().contentLength() != 0) {
                    return out.newBuilder().body(new TeeResponseBody(out.body(), txn, call, marks)).build();
                }
                if (!read) {
                    txn.response.end("none");
                }
                txn.done();
            } catch (Throwable t) {
                internal("okhttp.rules.end", t);
            }
        }
        return out;
    }

    /** {@code site} is a constant: with no memory left, a name put together here would throw. */
    private static void internal(String site, Throwable t) {
        CaptureRuntime rt = CaptureRuntime.current();
        if (rt != null) {
            rt.internalError(site, t);
        }
    }

    private static Response edited(Response response, RuleRun.Delivered d) {
        Response.Builder b = response.newBuilder().code(d.code).message(d.message == null ? "" : d.message);
        for (String[] op : d.headerOps) {
            if ("set".equals(op[0])) {
                b.header(op[1], op[2]);
            } else if ("add".equals(op[0])) {
                b.addHeader(op[1], op[2]);
            } else {
                b.removeHeader(op[1]);
            }
        }
        if (d.body != null) {
            b.body(new BytesBody(mediaType(d.headers), d.body));
        }
        return b.build();
    }

    private static MediaType mediaType(String[] headers) {
        for (int i = 0; i + 1 < headers.length; i += 2) {
            if ("Content-Type".equalsIgnoreCase(headers[i])) {
                try {
                    return MediaType.parse(headers[i + 1]);
                } catch (Throwable t) {
                    return null;
                }
            }
        }
        return null;
    }

    /** A body from bytes in memory. */
    static final class BytesBody extends ResponseBody {
        private final MediaType type;
        private final byte[] bytes;
        private BufferedSource source;

        BytesBody(MediaType type, byte[] bytes) {
            this.type = type;
            this.bytes = bytes;
        }

        @Override
        public MediaType contentType() {
            return type;
        }

        @Override
        public long contentLength() {
            return bytes.length;
        }

        @Override
        public synchronized BufferedSource source() {
            if (source == null) {
                // read from the array as the app reads: a buffer would hold all of it once more
                source = Okio.buffer(Okio.source(new ByteArrayInputStream(bytes)));
            }
            return source;
        }
    }

    /** The original body, from the stream that has what was read of it. */
    static final class StreamBody extends ResponseBody {
        private final ResponseBody original;
        private final InputStream in;
        private BufferedSource source;

        StreamBody(ResponseBody original, InputStream in) {
            this.original = original;
            this.in = in;
        }

        @Override
        public MediaType contentType() {
            return original.contentType();
        }

        @Override
        public long contentLength() {
            return original.contentLength();
        }

        @Override
        public synchronized BufferedSource source() {
            if (source == null) {
                source = Okio.buffer(Okio.source(in));
            }
            return source;
        }

        @Override
        public void close() {
            try {
                in.close();
            } catch (IOException ignored) {
                // closing anyway
            }
            original.close();
        }
    }
}
