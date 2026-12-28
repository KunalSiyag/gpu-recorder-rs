// XDG Desktop Portal ScreenCast + PipeWire capture helper for HyperGSR.
//
// The helper owns the portal session and the PipeWire stream, and feeds raw
// frames to an FFmpeg child whose output arguments come from the recorder.
// Every frame carries the wall-clock time it was on the screen, so the output
// always lasts as long as the recording did, even when the compositor only
// sends frames on damage or the encoder briefly falls behind, and lines up
// with the sound, which FFmpeg stamps with the same clock.
//
// Usage:
//   hypergsr-pw-capture --protocol
//   hypergsr-pw-capture [--token FILE] [--fps N] [--sources monitor|window|both]
//                       [--cursor embedded|hidden|metadata] [--cursor-track FILE]
//                       [--reset] -- <ffmpeg output args>
//
// With --cursor metadata the video has no cursor; its position and image go
// to the --cursor-track file instead, one line per change:
//   HGSR-CURSOR 1                       header
//   S <id> <w> <h> <hot_x> <hot_y> <hex RGBA, straight alpha>   a new image
//   P <ns> <x> <y> <id>                 hotspot at pixel (x, y) of the video
//                                       from CLOCK_MONOTONIC <ns>; id 0 is hidden
//   T <ns> <w> <h>                      CLOCK_MONOTONIC time of video time zero,
//                                       and the stream size
//
// stdout carries one line per event:
//   READY <width> <height> <ns>  the first frame went to FFmpeg; video time
//                            zero is at CLOCK_MONOTONIC <ns>
//   STALLED <sec>            no new image (or metadata cursor move) for a while;
//                            <sec> is the video time of the last one (a still
//                            screen also stalls)
//   FLOWING                  updates arrive again after STALLED
//   LOST <sec> <message>     the screen-cast stream went away mid-recording; the
//                            file is finalized, and is worth keeping up to <sec>.
//                            The exit code is EXIT_STREAM_LOST.
//   ERROR <message>          the capture failed; the exit code is non-zero
// Closing stdin, SIGINT, or SIGTERM stops the capture and finalizes the file.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#ifdef __SSE2__
#include <emmintrin.h>
#endif

#include <gio/gio.h>
#include <glib-unix.h>
#include <glib.h>

#include <pipewire/pipewire.h>
#include <spa/buffer/meta.h>
#include <spa/param/buffers.h>
#include <spa/param/video/format-utils.h>

#define HELPER_PROTOCOL 6

// libportal.so.1 ABI, declared here so only the shared library is needed.
typedef struct _XdpPortal XdpPortal;
typedef struct _XdpSession XdpSession;
typedef struct _XdpParent XdpParent;

extern XdpPortal *xdp_portal_new(void);
extern void xdp_portal_create_screencast_session(XdpPortal *portal, int outputs, int flags,
                                                 int cursor_mode, int persist_mode,
                                                 const char *restore_token,
                                                 GCancellable *cancellable,
                                                 GAsyncReadyCallback callback, gpointer data);
extern XdpSession *xdp_portal_create_screencast_session_finish(XdpPortal *portal,
                                                               GAsyncResult *result,
                                                               GError **error);
extern void xdp_session_start(XdpSession *session, XdpParent *parent,
                              GCancellable *cancellable, GAsyncReadyCallback callback,
                              gpointer data);
extern gboolean xdp_session_start_finish(XdpSession *session, GAsyncResult *result,
                                         GError **error);
extern const char *xdp_session_get_restore_token(XdpSession *session);
extern GVariant *xdp_session_get_streams(XdpSession *session);
extern int xdp_session_open_pipewire_remote(XdpSession *session);
extern void xdp_session_close(XdpSession *session);

enum {
    XDP_OUTPUT_MONITOR = 1,
    XDP_OUTPUT_WINDOW = 2,
    XDP_CURSOR_MODE_HIDDEN = 1,
    XDP_CURSOR_MODE_EMBEDDED = 2,
    XDP_CURSOR_MODE_METADATA = 4,
    XDP_PERSIST_MODE_PERSISTENT = 2,
};

enum {
    EXIT_PORTAL = 2,
    EXIT_PIPEWIRE = 3,
    EXIT_ENCODER = 4,
    EXIT_NO_FRAMES = 5,
    EXIT_STREAM_LOST = 6,
};

// Seconds to wait for the first frame once the stream is connected.
#define FIRST_FRAME_TIMEOUT_S 15
// Re-send the current frame at least this often so a crash loses little and
// FFmpeg's constant-frame-rate output never stalls on a still screen.
#define KEEPALIVE_NS 250000000ULL
// Report STALLED after this long without a new image.
#define STALL_REPORT_NS 3000000000ULL
// A stream that stays paused this long after it was streaming has lost its
// source; renegotiation pauses it only briefly.
#define PAUSED_LOST_NS 2000000000ULL
// A wall clock that moves this far against the monotonic one was set, or the
// computer slept. FFmpeg stamps the sound with it, so the two parts would no
// longer fit together.
#define CLOCK_MOVED_NS 100000000LL
// Largest cursor image kept from the stream's cursor metadata.
#define CURSOR_MAX 256
// Rows of a turned picture that are set upright at a time; they fit in the cache.
#define UPRIGHT_ROWS 32
#define CURSOR_META_SIZE(w, h)                                                     \
    (sizeof(struct spa_meta_cursor) + sizeof(struct spa_meta_bitmap) + (w) * (h) * 4)

static volatile sig_atomic_t g_stop_requested = 0;
static volatile sig_atomic_t g_stream_lost = 0;
static char g_lost_reason[256];
static uint64_t g_lost_ns;  // up to when all was well
static int g_stop_pipe[2] = {-1, -1};

static void handle_stop_signal(int sig) {
    (void)sig;
    g_stop_requested = 1;
    if (g_stop_pipe[1] >= 0) {
        const char ch = 'q';
        ssize_t r = write(g_stop_pipe[1], &ch, 1);
        (void)r;
    }
}

// The source of a running stream went away (the compositor's portal crashed
// or ended the share). The writer finalizes the file and reports LOST.
static void stream_lost(const char *reason, uint64_t at_ns) {
    if (!g_stream_lost) {
        snprintf(g_lost_reason, sizeof(g_lost_reason), "%s", reason);
        g_lost_ns = at_ns;
        __atomic_store_n(&g_stream_lost, 1, __ATOMIC_RELEASE);
    }
    handle_stop_signal(0);
}

// A picture taken out of the stream, as NV12: h rows of w bytes of brightness,
// then h / 2 rows of w bytes of color, nothing between. Both sizes are even.
typedef struct {
    uint8_t *data;
    size_t size;
    uint32_t w, h;
    uint64_t at_ns;  // CLOCK_MONOTONIC time it was on the screen
} Picture;

static size_t nv12_size(uint32_t w, uint32_t h) {
    return (size_t)w * h * 3 / 2;
}

typedef struct {
    GMainLoop *glib_loop;
    XdpPortal *portal;
    XdpSession *session;
    const char *token_path;
    bool reset_token;
    int sources;
    int cursor_mode;
    int target_fps;
    char **ffmpeg_tail;
    int ffmpeg_tail_len;

    uint32_t pw_node_id;
    int pw_fd;
    bool portal_ok;

    struct pw_main_loop *pw_loop;
    struct pw_context *pw_ctx;
    struct pw_core *pw_core;
    struct pw_stream *pw_stream;
    struct spa_hook stream_listener;
    struct pw_registry *pw_registry;
    struct spa_hook registry_listener;
    struct spa_video_info format;
    bool cosmic;        // the desktop is COSMIC
    uint32_t turned;    // how the pictures lie, see `upright_rows`
    uint32_t *upright;  // scratch for `UPRIGHT_ROWS` rows, where they do not lie upright
    uint32_t upright_cols;
    // Set by the PipeWire thread, read by the writer thread.
    bool ever_streamed;
    uint64_t paused_since_ns;

    // Pictures change hands by swapping: the PipeWire thread fills `incoming`
    // and trades it for `latest`, which the writer trades for the one it shows.
    Picture incoming;
    pthread_mutex_t frame_lock;
    pthread_cond_t frame_ready;
    Picture latest;
    bool has_new_picture;
    uint64_t pictures;  // how many arrived

    // Cursor track (metadata mode). Written by the PipeWire thread; the
    // writer thread adds the time-zero line and closes it.
    pthread_mutex_t track_lock;
    FILE *track;
    uint64_t track_flushed_ns;
    uint32_t shape_id;
    uint32_t shape_w, shape_h;
    int32_t shape_hx, shape_hy;
    uint8_t *shape;      // straight-alpha RGBA, shape_w * shape_h * 4
    uint8_t *shape_tmp;  // conversion scratch, CURSOR_MAX^2 * 4
    bool bitmap_hidden;
    int32_t last_x, last_y;
    uint32_t last_id;
    uint32_t frame_w, frame_h;  // the recorded size, from time zero on
    // Counts cursor updates; with a metadata cursor they show the stream
    // is alive while the image is still.
    uint64_t cursor_updates;
} CaptureApp;

// Protocol lines come from the PipeWire and writer threads; one write(2)
// per line keeps them from interleaving.
static void emit(const char *fmt, ...) {
    char line[1024];
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(line, sizeof(line) - 1, fmt, ap);
    va_end(ap);
    if (n < 0) return;
    if ((size_t)n > sizeof(line) - 2) n = (int)sizeof(line) - 2;
    line[n++] = '\n';
    for (const char *p = line; n > 0;) {
        ssize_t w = write(STDOUT_FILENO, p, (size_t)n);
        if (w < 0 && errno == EINTR) continue;
        if (w <= 0) return;
        p += w;
        n -= (int)w;
    }
}

static void log_err(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    fputs("hypergsr-pw-capture: ", stderr);
    vfprintf(stderr, fmt, ap);
    va_end(ap);
    fputc('\n', stderr);
}

static uint64_t monotonic_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static void sleep_ns(uint64_t ns) {
    struct timespec req = {(time_t)(ns / 1000000000ULL), (long)(ns % 1000000000ULL)};
    while (nanosleep(&req, &req) < 0 && errno == EINTR) {
    }
}

// FFmpeg may stall (a hung GPU encoder); give up after this long without progress.
#define WRITE_STALL_NS 10000000000ULL
// Once a stop is requested, a stalled write gets this long to finish.
#define STOP_GRACE_NS 3000000000ULL

static bool stop_signalled(struct pollfd *fds, int nfds);

// Writes to FFmpeg's non-blocking pipe without ever blocking past a stop
// request or a stalled encoder. Sets errno to ETIMEDOUT on a stall.
static bool write_all(int fd, const uint8_t *buf, size_t len, struct pollfd *stop_fds, int nstop) {
    uint64_t last_progress = monotonic_ns();
    uint64_t stop_at = 0;
    while (len > 0) {
        ssize_t n = write(fd, buf, len);
        if (n > 0) {
            buf += n;
            len -= (size_t)n;
            last_progress = monotonic_ns();
            continue;
        }
        if (n < 0 && errno != EAGAIN && errno != EINTR) return false;
        uint64_t now = monotonic_ns();
        if (!stop_at && stop_signalled(stop_fds, nstop)) stop_at = now;
        if (now - last_progress > WRITE_STALL_NS || (stop_at && now - stop_at > STOP_GRACE_NS)) {
            errno = ETIMEDOUT;
            return false;
        }
        struct pollfd out = {.fd = fd, .events = POLLOUT};
        poll(&out, 1, 100);
    }
    return true;
}

static void save_token(const char *path, const char *token) {
    if (!path || !token || !token[0]) return;
    char tmp[4096];
    snprintf(tmp, sizeof(tmp), "%s.tmp", path);
    FILE *f = fopen(tmp, "w");
    if (!f) return;
    fprintf(f, "%s", token);
    if (fclose(f) == 0) rename(tmp, path);
}

static char *load_token(const char *path) {
    if (!path) return NULL;
    FILE *f = fopen(path, "r");
    if (!f) return NULL;
    char buf[256] = {0};
    char *line = fgets(buf, sizeof(buf) - 1, f);
    fclose(f);
    if (!line) return NULL;
    size_t len = strlen(buf);
    while (len > 0 && (buf[len - 1] == '\n' || buf[len - 1] == '\r' || buf[len - 1] == ' ')) {
        buf[--len] = '\0';
    }
    return len > 0 ? g_strdup(buf) : NULL;
}

// ---------------------------------------------------------------------------
// Pixels
// ---------------------------------------------------------------------------

// Every encoder works on NV12, so the pictures are converted as they are taken
// out of the stream. That costs no more than copying them, and everything after
// it moves 1.5 bytes per pixel instead of 4.
//
// The weights are those of BT.601 in video range, which the recorder writes
// into the file, times 1 << 15. `outer` weighs the first and the third color of
// a pixel, which are blue and red or the other way round.
typedef struct {
    int16_t outer[2];
    int16_t green;
} Weights;

typedef struct {
    int skip;  // bits before the first color
    Weights y, u, v;
} PixelLayout;

#define NV12_LUMA(sum) (((sum) + (16 << 15) + (1 << 14)) >> 15)
// Color is the sum of four pixels, so its shift is two more.
#define NV12_COLOR(sum) (((sum) + (128 << 17) + (1 << 16)) >> 17)

static PixelLayout pixel_layout(uint32_t fmt) {
    PixelLayout l = {0, {{3208, 8414}, 16519}, {{14392, -4857}, -9535}, {{-2340, 14392}, -12052}};
    bool first = fmt == SPA_VIDEO_FORMAT_xRGB || fmt == SPA_VIDEO_FORMAT_ARGB ||
                 fmt == SPA_VIDEO_FORMAT_xBGR || fmt == SPA_VIDEO_FORMAT_ABGR;
    bool red_first = fmt == SPA_VIDEO_FORMAT_RGBx || fmt == SPA_VIDEO_FORMAT_RGBA ||
                     fmt == SPA_VIDEO_FORMAT_xRGB || fmt == SPA_VIDEO_FORMAT_ARGB;
    if (first) l.skip = 8;
    if (red_first) {
        Weights *w[] = {&l.y, &l.u, &l.v};
        for (int i = 0; i < 3; i++) {
            int16_t blue = w[i]->outer[0];
            w[i]->outer[0] = w[i]->outer[1];
            w[i]->outer[1] = blue;
        }
    }
    return l;
}

static int32_t weigh(const Weights *w, uint32_t outer, uint32_t green) {
    return (int32_t)(outer & 0xFFFF) * w->outer[0] + (int32_t)(outer >> 16) * w->outer[1] +
           (int32_t)green * w->green;
}

#ifdef __SSE2__
static inline __m128i weigh4(const Weights *w, __m128i outer, __m128i green, int32_t add, int shift) {
    __m128i outer_w = _mm_unpacklo_epi16(_mm_set1_epi16(w->outer[0]), _mm_set1_epi16(w->outer[1]));
    __m128i sum = _mm_add_epi32(_mm_madd_epi16(outer, outer_w),
                                _mm_madd_epi16(green, _mm_set1_epi16(w->green)));
    return _mm_sra_epi32(_mm_add_epi32(sum, _mm_set1_epi32(add)), _mm_cvtsi32_si128(shift));
}

static inline __m128i add_pairs(__m128i a, __m128i b) {
    __m128 fa = _mm_castsi128_ps(a), fb = _mm_castsi128_ps(b);
    return _mm_add_epi16(_mm_castps_si128(_mm_shuffle_ps(fa, fb, 0x88)),
                         _mm_castps_si128(_mm_shuffle_ps(fa, fb, 0xDD)));
}
#endif

// Converts two rows; `w` is even.
static void nv12_rows(const PixelLayout *l, const uint8_t *const src[2], uint8_t *const y[2],
                      uint8_t *uv, uint32_t w) {
    uint32_t x = 0;
#ifdef __SSE2__
    const __m128i skip = _mm_cvtsi32_si128(l->skip);
    for (; x + 16 <= w; x += 16) {
        __m128i outer[4], green[4];
        for (int row = 0; row < 2; row++) {
            __m128i luma[4];
            for (int i = 0; i < 4; i++) {
                __m128i px = _mm_loadu_si128((const __m128i *)(src[row] + (x + 4u * i) * 4));
                px = _mm_srl_epi32(px, skip);
                __m128i o = _mm_and_si128(px, _mm_set1_epi32(0x00FF00FF));
                __m128i g = _mm_and_si128(_mm_srli_epi32(px, 8), _mm_set1_epi32(0xFF));
                luma[i] = weigh4(&l->y, o, g, (16 << 15) + (1 << 14), 15);
                outer[i] = row ? _mm_add_epi16(outer[i], o) : o;
                green[i] = row ? _mm_add_epi16(green[i], g) : g;
            }
            _mm_storeu_si128((__m128i *)(y[row] + x),
                             _mm_packus_epi16(_mm_packs_epi32(luma[0], luma[1]),
                                              _mm_packs_epi32(luma[2], luma[3])));
        }
        __m128i o0 = add_pairs(outer[0], outer[1]), o1 = add_pairs(outer[2], outer[3]);
        __m128i g0 = add_pairs(green[0], green[1]), g1 = add_pairs(green[2], green[3]);
        const int32_t add = (128 << 17) + (1 << 16);
        __m128i u = _mm_packs_epi32(weigh4(&l->u, o0, g0, add, 17), weigh4(&l->u, o1, g1, add, 17));
        __m128i v = _mm_packs_epi32(weigh4(&l->v, o0, g0, add, 17), weigh4(&l->v, o1, g1, add, 17));
        _mm_storeu_si128((__m128i *)(uv + x), _mm_packus_epi16(_mm_unpacklo_epi16(u, v),
                                                               _mm_unpackhi_epi16(u, v)));
    }
#endif
    for (; x < w; x += 2) {
        uint32_t outer = 0, green = 0;
        for (uint32_t i = 0; i < 4; i++) {
            const uint8_t *p = src[i / 2] + (x + i % 2) * 4 + l->skip / 8;
            uint32_t o = p[0] | (uint32_t)p[2] << 16;
            y[i / 2][x + i % 2] = (uint8_t)NV12_LUMA(weigh(&l->y, o, p[1]));
            outer += o;
            green += p[1];
        }
        uv[x] = (uint8_t)NV12_COLOR(weigh(&l->u, outer, green));
        uv[x + 1] = (uint8_t)NV12_COLOR(weigh(&l->v, outer, green));
    }
}

// Converts `rows` rows of four-byte pixels, which are those from row `top` on of
// a picture of `w` x `h`; all of these are even.
static void to_nv12(uint32_t fmt, const uint8_t *src, size_t stride, uint8_t *out, uint32_t w,
                    uint32_t h, uint32_t top, uint32_t rows) {
    const PixelLayout layout = pixel_layout(fmt);
    uint8_t *color = out + (size_t)w * h;
    for (uint32_t row = top; row < top + rows; row += 2, src += 2 * stride) {
        const uint8_t *const in[2] = {src, src + stride};
        uint8_t *const y[2] = {out + (size_t)row * w, out + (size_t)(row + 1) * w};
        nv12_rows(&layout, in, y, color + (size_t)(row / 2) * w, w);
    }
}

// A desktop may hand out a picture as it lies in the memory of a turned monitor.
// `turned` is a value of spa_meta_videotransform_value: it was mirrored left to
// right if 4 is in it, then turned counterclockwise by as many quarters as its
// lower two bits say. This undoes both for `rows` rows from row `top` on, of
// which it writes `cols` pixels each. Upright, the picture is `uw` x `uh` large.
static void upright_rows(const uint8_t *src, size_t stride, uint32_t uw, uint32_t uh, uint32_t turned,
                         uint32_t top, uint32_t rows, uint32_t cols, uint32_t *out) {
    // The upright pixel at x, y is at `src` + x * `dx` + y * `dy`.
    const ptrdiff_t row = (ptrdiff_t)stride, right = (ptrdiff_t)uw - 1, bottom = (ptrdiff_t)uh - 1;
    ptrdiff_t dx = 4, dy = row;
    switch (turned & 3) {
    case 1: src += right * row; dx = -row; dy = 4; break;
    case 2: src += bottom * row + right * 4; dx = -4; dy = -row; break;
    case 3: src += bottom * 4; dx = row; dy = -4; break;
    }
    if (turned & 4) {
        src += right * dx;
        dx = -dx;
    }
    src += (ptrdiff_t)top * dy;
    // Along the rows in memory, which are the columns of a picture that lies on its side.
    if (turned & 1) {
        for (uint32_t x = 0; x < cols; x++, src += dx) {
            const uint8_t *p = src;
            for (uint32_t y = 0; y < rows; y++, p += dy) memcpy(&out[(size_t)y * cols + x], p, 4);
        }
    } else {
        for (uint32_t y = 0; y < rows; y++, src += dy) {
            const uint8_t *p = src;
            for (uint32_t x = 0; x < cols; x++, p += dx) memcpy(out++, p, 4);
        }
    }
}

// The pointer's position in a turned picture that is upright `w` x `h` large.
// Desktops send it upright. Only COSMIC turns it too, and does so clockwise.
static void upright_pointer(int32_t *x, int32_t *y, int32_t w, int32_t h, uint32_t turned) {
    const int32_t px = *x, py = *y;
    switch (turned) {
    case 1: *x = py; *y = h - px; break;
    case 2: *x = w - px; *y = h - py; break;
    case 3: *x = w - py; *y = px; break;
    case 4: *x = w - px; break;
    case 5: *x = py; *y = px; break;
    case 6: *y = h - py; break;
    case 7: *x = w - py; *y = h - px; break;
    }
}

// ---------------------------------------------------------------------------
// The recording's timeline
// ---------------------------------------------------------------------------

// The video has a constant frame rate: one slot per frame, slot 0 at video
// time zero. FFmpeg repeats a picture until the next slot that has one.
typedef struct {
    int fps;
    uint64_t zero_ns;     // CLOCK_MONOTONIC time of slot 0
    uint64_t zero_frame;  // the same moment in frames since 1970
    int64_t offset_ns;    // from CLOCK_MONOTONIC to the wall clock
    int64_t last;         // the newest slot that got a picture
    double seen;          // where the newest picture falls, in slots
    double spacing;       // usual distance between pictures, at most 1
    double phase;         // usual distance of a picture from its slot
} Timeline;

static int64_t clock_offset_ns(void) {
    struct timespec real;
    uint64_t before = monotonic_ns();
    clock_gettime(CLOCK_REALTIME, &real);
    uint64_t mono = before + (monotonic_ns() - before) / 2;
    return (int64_t)real.tv_sec * 1000000000LL + real.tv_nsec - (int64_t)mono;
}

// Puts slot 0 at the full frame nearest to `at_ns`. FFmpeg rounds times to
// full frames since 1970, so any other choice would move the picture against
// the sound and against the time that READY reports.
static void timeline_start(Timeline *t, int fps, uint64_t at_ns) {
    int64_t offset = clock_offset_ns();
    uint64_t real = at_ns + (uint64_t)offset;
    uint64_t rate = (uint64_t)fps, sec = real / 1000000000ULL;
    memset(t, 0, sizeof(*t));
    t->fps = fps;
    t->offset_ns = offset;
    t->zero_frame = sec * rate + (real % 1000000000ULL * rate + 500000000ULL) / 1000000000ULL;
    t->zero_ns = t->zero_frame / rate * 1000000000ULL +
                 t->zero_frame % rate * 1000000000ULL / rate - (uint64_t)offset;
    t->spacing = 1;
}

// The time of a slot in microseconds since 1970.
static uint64_t slot_us(const Timeline *t, int64_t slot) {
    uint64_t frame = t->zero_frame + (uint64_t)slot, rate = (uint64_t)t->fps;
    return frame / rate * 1000000ULL + frame % rate * 1000000ULL / rate;
}

static double timeline_pos(const Timeline *t, uint64_t ns) {
    return (double)((int64_t)ns - (int64_t)t->zero_ns) * t->fps / 1e9;
}

static double within(double v, double limit) {
    return v > limit ? limit : v < -limit ? -limit : v;
}

// Finds the slot for a new picture that was on the screen at `at_ns`, or -1
// when it is early and the picture after it should fit the next slot better.
//
// Rounding to the nearest slot would stutter: when the screen's refresh falls
// between two slots, the least jitter rounds one picture up and the next one
// down, and a frame repeats while another is lost. So the slots follow the
// rhythm of the pictures (`phase`), up to a quarter of their distance.
static int64_t timeline_slot(Timeline *t, uint64_t at_ns) {
    double pos = timeline_pos(t, at_ns);
    double step = pos - t->seen;
    t->seen = pos;
    t->spacing += (within(step, 1) - t->spacing) / 16;
    double limit = t->spacing / 4;
    double late = pos - (double)(t->last + 1);
    double skipped = late - t->phase + t->spacing / 2;
    if (skipped < 0) {
        t->phase = within((t->phase + within(late + t->spacing, limit)) / 2, limit);
        return -1;
    }
    int64_t skip = (int64_t)skipped;
    late -= (double)skip;
    if (skip > 0) {
        t->phase = within((t->phase + within(late, limit)) / 2, limit);
    } else {
        t->phase = within(t->phase + (late - t->phase) / 8, limit);
    }
    return t->last + 1 + skip;
}

// ---------------------------------------------------------------------------
// FFmpeg child
// ---------------------------------------------------------------------------

// Frames travel as uncompressed video in a live Matroska stream, so that each
// one carries its own time. FFmpeg can only stamp raw video when it has read
// it: the first frame late by its start-up time, the others by its load.
typedef struct {
    uint8_t data[512];
    size_t len;
} Ebml;

static void ebml_be(Ebml *e, uint64_t v, int bytes) {
    while (bytes-- > 0) e->data[e->len++] = (uint8_t)(v >> (bytes * 8));
}

// Starts an element of `size` bytes. Ids are written as the specification
// prints them; sizes always take eight bytes here.
static void ebml_start(Ebml *e, uint32_t id, uint64_t size) {
    ebml_be(e, id, id >> 24 ? 4 : id >> 16 ? 3 : id >> 8 ? 2 : 1);
    ebml_be(e, size | 1ULL << 56, 8);
}

static void ebml_uint(Ebml *e, uint32_t id, uint64_t v) {
    ebml_start(e, id, 8);
    ebml_be(e, v, 8);
}

static void ebml_bytes(Ebml *e, uint32_t id, const void *bytes, size_t len) {
    ebml_start(e, id, len);
    memcpy(e->data + e->len, bytes, len);
    e->len += len;
}

enum {
    MKV_CLUSTER = 0x1F43B675,
    MKV_TIMESTAMP = 0xE7,
    MKV_SIMPLE_BLOCK = 0xA3,
};

// Everything before the first frame, up to and including the id of a first
// cluster: that is where FFmpeg stops reading while it opens the input.
static void mkv_head(Ebml *e, uint32_t w, uint32_t h, int fps) {
    Ebml doc = {.len = 0}, info = {.len = 0}, color = {.len = 0}, video = {.len = 0}, track = {.len = 0};
    ebml_bytes(&doc, 0x4282, "matroska", 8);
    ebml_uint(&doc, 0x4287, 4);
    ebml_uint(&doc, 0x4285, 2);
    ebml_uint(&info, 0x2AD7B1, 1000);  // times are in microseconds
    ebml_uint(&color, 0x55B1, 6);  // BT.601
    ebml_uint(&color, 0x55B9, 1);  // video range
    ebml_uint(&color, 0x55BA, 1);  // the curve and the primaries of BT.709
    ebml_uint(&color, 0x55BB, 1);
    ebml_uint(&video, 0xB0, w);
    ebml_uint(&video, 0xBA, h);
    ebml_bytes(&video, 0x2EB524, "NV12", 4);
    ebml_bytes(&video, 0x55B0, color.data, color.len);
    ebml_uint(&track, 0xD7, 1);
    ebml_uint(&track, 0x73C5, 1);
    ebml_uint(&track, 0x83, 1);  // video
    ebml_uint(&track, 0x23E383, 1000000000ULL / (uint64_t)fps);
    ebml_bytes(&track, 0x86, "V_UNCOMPRESSED", 14);
    ebml_bytes(&track, 0xE0, video.data, video.len);

    ebml_bytes(e, 0x1A45DFA3, doc.data, doc.len);
    ebml_be(e, 0x18538067, 4);  // the segment, of unknown size
    ebml_be(e, 0x01FFFFFFFFFFFFFFULL, 8);
    ebml_bytes(e, 0x1549A966, info.data, info.len);
    ebml_start(e, 0x1654AE6B, track.len + 9);
    ebml_bytes(e, 0xAE, track.data, track.len);
    ebml_be(e, MKV_CLUSTER, 4);
}

// What comes before a frame's pixels: a cluster of its own with its time.
static void mkv_frame(Ebml *e, uint64_t us, size_t pixels) {
    ebml_start(e, MKV_CLUSTER, 17 + 9 + 4 + pixels);
    ebml_uint(e, MKV_TIMESTAMP, us);
    ebml_start(e, MKV_SIMPLE_BLOCK, 4 + pixels);
    ebml_be(e, 0x81000080, 4);  // track 1, at the cluster's time, a keyframe
}

typedef struct {
    pid_t pid;
    int fd;
    uint32_t w;
    uint32_t h;
    int fps;
    uint64_t spawned_ns;
    bool head_read;
    bool open;
} Encoder;

// The recorder's sound filters count from this: the time they are set up, which
// comes late and drops the first sounds. The helper puts in the time of slot 0.
#define SOUND_START "RTCSTART/1000000"
// FFmpeg takes this long to start and open the sound; slot 0 comes after it.
#define SOUND_LEAD_NS 200000000ULL

static bool records_sound(const CaptureApp *app) {
    for (int i = 0; i < app->ffmpeg_tail_len; i++) {
        if (strstr(app->ffmpeg_tail[i], SOUND_START)) return true;
    }
    return false;
}

static bool spawn_encoder(CaptureApp *app, Encoder *enc, uint32_t w, uint32_t h,
                          const char *sound_start) {
    // FFmpeg leaves frames waiting while the sound is behind or the encoder
    // starts. Room for up to half a second of them, within 256 MB, keeps the
    // pipe from filling up, which would drop frames.
    uint64_t room = (256ULL << 20) / nv12_size(w, h);
    uint64_t most = (uint64_t)app->target_fps / 2;
    char queue[16];
    snprintf(queue, sizeof(queue), "%d", (int)(room > most ? most : room < 4 ? 4 : room));
    const char *head[] = {
        "ffmpeg", "-hide_banner", "-nostats", "-loglevel", "error", "-y",
        "-f", "matroska", "-thread_queue_size", queue, "-i", "pipe:0",
    };
    GPtrArray *argv = g_ptr_array_new_with_free_func(g_free);
    for (size_t i = 0; i < G_N_ELEMENTS(head); i++) g_ptr_array_add(argv, g_strdup(head[i]));
    for (int i = 0; i < app->ffmpeg_tail_len; i++) {
        char **parts = g_strsplit(app->ffmpeg_tail[i], SOUND_START, -1);
        g_ptr_array_add(argv, g_strjoinv(sound_start, parts));
        g_strfreev(parts);
    }
    g_ptr_array_add(argv, NULL);
    // For frames this large, FFmpeg would get fresh memory from the kernel each
    // time, page by page, which takes longer than reading them. This lets it use
    // the same memory again.
    char **env = g_get_environ();
    env = g_environ_setenv(env, "MALLOC_ARENA_MAX", "1", FALSE);
    env = g_environ_setenv(env, "MALLOC_MMAP_THRESHOLD_", "1073741824", FALSE);
    env = g_environ_setenv(env, "MALLOC_TRIM_THRESHOLD_", "4294967296", FALSE);

    int fds[2];
    if (pipe2(fds, O_CLOEXEC) < 0) {
        g_ptr_array_free(argv, TRUE);
        g_strfreev(env);
        return false;
    }
    pid_t pid = fork();
    if (pid < 0) {
        close(fds[0]);
        close(fds[1]);
        g_ptr_array_free(argv, TRUE);
        g_strfreev(env);
        return false;
    }
    if (pid == 0) {
        // Own process group: a Ctrl+C in the launching terminal must not cut the
        // file short; the helper decides when FFmpeg stops.
        setpgid(0, 0);
        // Only async-signal-safe calls between fork and exec.
        dup2(fds[0], STDIN_FILENO);
        int devnull = open("/dev/null", O_WRONLY | O_CLOEXEC);
        if (devnull >= 0) dup2(devnull, STDOUT_FILENO);
        signal(SIGPIPE, SIG_DFL);
        execvpe("ffmpeg", (char **)argv->pdata, env);
        static const char msg[] = "hypergsr-pw-capture: cannot run ffmpeg\n";
        ssize_t r = write(STDERR_FILENO, msg, sizeof(msg) - 1);
        (void)r;
        _exit(127);
    }
    close(fds[0]);
    g_ptr_array_free(argv, TRUE);
    g_strfreev(env);
    // Set the group from both sides so a kill(-pid) right after ENCODER
    // cannot race the child's own setpgid.
    setpgid(pid, pid);
    // A large pipe lets FFmpeg's demuxer pull whole frames in fewer wakeups.
    fcntl(fds[1], F_SETPIPE_SZ, 1 << 20);
    fcntl(fds[1], F_SETFL, fcntl(fds[1], F_GETFL) | O_NONBLOCK);
    // The recorder kills this process group if the helper itself is killed.
    emit("ENCODER %d", (int)pid);
    enc->pid = pid;
    enc->fd = fds[1];
    enc->w = w;
    enc->h = h;
    enc->fps = app->target_fps;
    enc->spawned_ns = monotonic_ns();
    Ebml e = {.len = 0};
    mkv_head(&e, w, h, enc->fps);
    return write(enc->fd, e.data, e.len) == (ssize_t)e.len;
}

// Whether FFmpeg has opened all its inputs and waits for the first frame; -1
// when it has ended. It reads the head to open the video, and what follows, an
// empty cluster, only once the sound is open too and it begins to work.
static int encoder_open(Encoder *enc) {
    struct pollfd out = {.fd = enc->fd};
    if (poll(&out, 1, 0) > 0) return -1;
    int unread = 0;
    if (enc->open || (ioctl(enc->fd, FIONREAD, &unread) == 0 && unread > 0)) return enc->open;
    if (enc->head_read) return enc->open = true;
    static const uint8_t empty[] = {0x82, 0xEC, 0x80};
    enc->head_read = true;
    return write(enc->fd, empty, sizeof(empty)) == sizeof(empty) ? 0 : -1;
}

// Sends the picture for one slot of the timeline.
static bool send_picture(Encoder *enc, uint64_t us, const uint8_t *pixels, struct pollfd *stop_fds,
                         int nstop) {
    Ebml e = {.len = 0};
    size_t len = nv12_size(enc->w, enc->h);
    mkv_frame(&e, us, len);
    return write_all(enc->fd, e.data, e.len, stop_fds, nstop) &&
           write_all(enc->fd, pixels, len, stop_fds, nstop);
}

// Closes FFmpeg's input and waits for it to write the trailer. Returns true
// when FFmpeg exited cleanly.
static bool finish_encoder(Encoder *enc) {
    if (enc->fd >= 0) {
        close(enc->fd);
        enc->fd = -1;
    }
    if (enc->pid <= 0) return true;

    // EOF on the video input ends the file; audio inputs are live, so the
    // recorder passes -shortest. SIGINT is FFmpeg's own graceful stop.
    const struct {
        int signal;
        int wait_ms;
    } steps[] = {{0, 4000}, {SIGINT, 8000}, {SIGKILL, 2000}};
    for (size_t s = 0; s < sizeof(steps) / sizeof(steps[0]); s++) {
        if (steps[s].signal) kill(enc->pid, steps[s].signal);
        for (int waited = 0; waited < steps[s].wait_ms; waited += 20) {
            int status = 0;
            pid_t r = waitpid(enc->pid, &status, WNOHANG);
            if (r == enc->pid) {
                enc->pid = 0;
                if (!WIFEXITED(status)) return false;
                // FFmpeg exits 255 after a SIGINT, having finalized the file.
                int code = WEXITSTATUS(status);
                return code == 0 || (steps[s].signal == SIGINT && code == 255);
            }
            if (r < 0 && errno != EINTR) {
                enc->pid = 0;
                return false;
            }
            sleep_ns(20000000ULL);
        }
    }
    enc->pid = 0;
    return false;
}

// ---------------------------------------------------------------------------
// Writer thread: paces frames into FFmpeg and owns the process exit.
// ---------------------------------------------------------------------------

static bool stop_signalled(struct pollfd *fds, int nfds) {
    if (g_stop_requested) return true;
    if (nfds == 0) return false;
    if (poll(fds, (nfds_t)nfds, 0) > 0) {
        for (int i = 0; i < nfds; i++) {
            if (fds[i].revents & (POLLIN | POLLHUP | POLLERR)) {
                // Latch it, so later checks without the fds (the tail write)
                // still see the stop.
                g_stop_requested = 1;
                return true;
            }
        }
    }
    return false;
}

static void track_time_zero(CaptureApp *app, uint64_t ns, uint32_t w, uint32_t h) {
    pthread_mutex_lock(&app->track_lock);
    app->frame_w = w;
    app->frame_h = h;
    if (app->track) {
        fprintf(app->track, "T %llu %u %u\n", (unsigned long long)ns, w, h);
        fflush(app->track);
    }
    pthread_mutex_unlock(&app->track_lock);
}

static void track_close(CaptureApp *app) {
    pthread_mutex_lock(&app->track_lock);
    if (app->track) {
        fclose(app->track);
        app->track = NULL;
    }
    pthread_mutex_unlock(&app->track_lock);
}

static double seconds_between(uint64_t from_ns, uint64_t to_ns) {
    return to_ns > from_ns ? (double)(to_ns - from_ns) / 1e9 : 0;
}

// Takes the newest picture, waiting up to `wait_ms` for one. False when the
// screen has not changed.
static bool next_picture(CaptureApp *app, Picture *shown, long wait_ms) {
    pthread_mutex_lock(&app->frame_lock);
    if (!app->has_new_picture) {
        struct timespec deadline;
        clock_gettime(CLOCK_MONOTONIC, &deadline);
        deadline.tv_nsec += wait_ms * 1000000L;
        if (deadline.tv_nsec >= 1000000000L) {
            deadline.tv_sec++;
            deadline.tv_nsec -= 1000000000L;
        }
        pthread_cond_timedwait(&app->frame_ready, &app->frame_lock, &deadline);
    }
    bool fresh = app->has_new_picture;
    if (fresh) {
        Picture old = *shown;
        *shown = app->latest;
        app->latest = old;
        app->has_new_picture = false;
    }
    pthread_mutex_unlock(&app->frame_lock);
    return fresh;
}

// How far into the recorded frame a centered picture begins, in width or in
// height. A larger one begins before the frame does.
static int32_t margin(uint32_t size, uint32_t frame) {
    return size > frame ? -(int32_t)((size - frame) / 4 * 2) : (int32_t)((frame - size) / 4 * 2);
}

// Centers a picture of another size on the recorded one. FFmpeg cannot change
// its input size mid-stream (a resized window).
static void center_picture(const Picture *pic, uint8_t *out, uint32_t w, uint32_t h) {
    uint32_t cw = pic->w < w ? pic->w : w, ch = pic->h < h ? pic->h : h;
    int32_t mx = margin(pic->w, w), my = margin(pic->h, h);
    uint32_t sx = mx < 0 ? (uint32_t)-mx : 0, sy = my < 0 ? (uint32_t)-my : 0;
    uint32_t dx = mx > 0 ? (uint32_t)mx : 0, dy = my > 0 ? (uint32_t)my : 0;
    const uint8_t *from = pic->data;
    memset(out, 16, (size_t)w * h);
    memset(out + (size_t)w * h, 128, (size_t)w * h / 2);
    for (int half = 1; half <= 2; half++) {
        for (uint32_t y = 0; y < ch / half; y++) {
            memcpy(out + (size_t)(dy / half + y) * w + dx,
                   from + (size_t)(sy / half + y) * pic->w + sx, cw);
        }
        out += (size_t)w * h;
        from += (size_t)pic->w * pic->h;
    }
}

static void *encoder_writer_thread(void *arg) {
    CaptureApp *app = (CaptureApp *)arg;

    struct pollfd fds[2];
    int nfds = 0;
    if (g_stop_pipe[0] >= 0) {
        fds[nfds].fd = g_stop_pipe[0];
        fds[nfds].events = POLLIN;
        nfds++;
    }
    struct stat st;
    if (fstat(STDIN_FILENO, &st) == 0 && S_ISFIFO(st.st_mode)) {
        fds[nfds].fd = STDIN_FILENO;
        fds[nfds].events = POLLIN;
        nfds++;
    }

    const uint64_t started_ns = monotonic_ns();
    Encoder enc = {.fd = -1};
    Timeline line = {0};
    Picture pic = {0};       // what the screen shows
    uint8_t *fitted = NULL;  // the same at the recorded size, once that differs
    bool early = false;      // `pic` waits for its slot, or for a better picture
    const bool sound = records_sound(app);
    uint64_t last_write_ns = 0, longest_write_ns = 0, sent = 0;
    bool cut_short = false;
    bool encoder_gone = false;
    uint64_t ready_ns = 0;
    uint64_t last_fresh_ns = 0, clock_right_ns = 0;
    uint64_t seen_cursor_updates = 0;
    bool stalled = false;
    int exit_code = 0;

    while (!stop_signalled(fds, nfds)) {
        bool fresh = next_picture(app, &pic, enc.pid && !enc.open ? 2 : 20);
        uint64_t now = monotonic_ns();
        uint64_t paused = __atomic_load_n(&app->paused_since_ns, __ATOMIC_RELAXED);
        if (paused && now > paused && now - paused > PAUSED_LOST_NS) {
            stream_lost("the screen-cast stream stopped", paused);
            continue;
        }
        if (!pic.data) {
            if (now - started_ns > (uint64_t)FIRST_FRAME_TIMEOUT_S * 1000000000ULL) {
                emit("ERROR no frames arrived from the screen-cast stream");
                exit_code = EXIT_NO_FRAMES;
                break;
            }
            continue;
        }
        if (enc.pid == 0) {
            // Sound and picture begin together, at a time both know beforehand.
            char start[32] = SOUND_START;
            if (sound) {
                timeline_start(&line, app->target_fps, now + SOUND_LEAD_NS);
                uint64_t us = slot_us(&line, 0);
                snprintf(start, sizeof(start), "%llu.%06llu", (unsigned long long)(us / 1000000),
                         (unsigned long long)(us % 1000000));
            }
            if (!spawn_encoder(app, &enc, pic.w, pic.h, start)) {
                emit("ERROR cannot start ffmpeg: %s", strerror(errno));
                exit_code = EXIT_ENCODER;
                break;
            }
        }
        if (fresh && (pic.w != enc.w || pic.h != enc.h)) {
            if (!fitted) {
                log_err("stream resized to %ux%u; centering it in %ux%u", pic.w, pic.h, enc.w, enc.h);
                fitted = malloc(nv12_size(enc.w, enc.h));
            }
            if (fitted) center_picture(&pic, fitted, enc.w, enc.h);
        }
        if (!enc.open) {
            int open = encoder_open(&enc);
            if (open < 0 || now > enc.spawned_ns + WRITE_STALL_NS) {
                emit(sound ? "ERROR the sound could not be opened; check the microphone or turn sound off"
                           : "ERROR the video encoder failed");
                exit_code = EXIT_ENCODER;
                break;
            }
            if (!open) continue;
        }
        if (sound && now < line.zero_ns) continue;
        // The sound follows the wall clock, the picture does not.
        int64_t moved = sound ? clock_offset_ns() - line.offset_ns : 0;
        if (moved > CLOCK_MOVED_NS || moved < -CLOCK_MOVED_NS) {
            stream_lost("the computer slept or its clock was changed", clock_right_ns);
            continue;
        }
        clock_right_ns = now;
        bool fits = pic.w == enc.w && pic.h == enc.h;
        const uint8_t *pixels = fits ? pic.data : fitted;

        // Only new pictures are sent, plus a keepalive on a still screen;
        // FFmpeg fills the slots between them.
        int64_t slot = -1;
        if (!ready_ns) {
            // A still screen may have sent its picture long ago.
            bool recent = now - pic.at_ns < 2000000000ULL / (uint64_t)enc.fps;
            if (!sound) timeline_start(&line, enc.fps, recent ? pic.at_ns : now);
            slot = 0;
        } else if (fresh) {
            slot = timeline_slot(&line, pic.at_ns);
            early = slot < 0;
        } else if (early && timeline_pos(&line, now) > line.seen + 1.5) {
            slot = line.last + 1;
        } else if (now - last_write_ns >= KEEPALIVE_NS) {
            // One slot back, which leaves the current one for a new picture.
            slot = (int64_t)timeline_pos(&line, now) - 1;
            if (slot <= line.last) slot = line.last + 1;
        }
        if (slot >= 0 && pixels) {
            if (!send_picture(&enc, slot_us(&line, slot), pixels, fds, nfds)) {
                // Another frame after one that was cut short would be read as
                // the rest of it, so no tail frame is written.
                cut_short = true;
                if (errno == ETIMEDOUT && stop_signalled(fds, nfds)) break;
                log_err("ffmpeg stopped accepting frames (%s)", strerror(errno));
                encoder_gone = true;
                break;
            }
            if (!ready_ns) {
                ready_ns = line.zero_ns;
                track_time_zero(app, ready_ns, enc.w, enc.h);
                emit("READY %u %u %llu", enc.w, enc.h, (unsigned long long)ready_ns);
                fresh = true;
            }
            line.last = slot;
            early = false;
            last_write_ns = now;
            uint64_t took = monotonic_ns() - now;
            if (took > longest_write_ns) longest_write_ns = took;
            sent++;
        }
        uint64_t cursor_updates = __atomic_load_n(&app->cursor_updates, __ATOMIC_RELAXED);
        bool cursor_moved = cursor_updates != seen_cursor_updates;
        seen_cursor_updates = cursor_updates;
        if (fresh || (cursor_moved && ready_ns)) {
            last_fresh_ns = now;
            if (stalled) emit("FLOWING");
            stalled = false;
        } else if (ready_ns && !stalled && now - last_fresh_ns > STALL_REPORT_NS) {
            emit("STALLED %.3f", seconds_between(ready_ns, last_fresh_ns));
            stalled = true;
        }
    }

    bool lost = __atomic_load_n(&g_stream_lost, __ATOMIC_ACQUIRE);
    // One last copy of the current frame keeps a still tail in the file, for
    // as long as the stream was there: somebody may be talking.
    if (exit_code == 0 && ready_ns && !cut_short) {
        int64_t slot = (int64_t)timeline_pos(&line, lost ? g_lost_ns : monotonic_ns());
        if (early && slot <= line.last) slot = line.last + 1;
        const uint8_t *pixels = pic.w == enc.w && pic.h == enc.h ? pic.data : fitted;
        if (pixels && slot > line.last) send_picture(&enc, slot_us(&line, slot), pixels, fds, nfds);
    }
    // Without a frame there is no file to finish, and FFmpeg may still be busy
    // opening the sound.
    if (!ready_ns && enc.pid > 0) kill(enc.pid, SIGKILL);
    bool clean = finish_encoder(&enc);
    if (ready_ns) {
        // Tells a slow screen from a slow encoder when a video is not smooth.
        log_err("%.1f s: %llu pictures arrived, %llu sent, at most %.0f ms for one",
                seconds_between(ready_ns, last_write_ns), (unsigned long long)app->pictures,
                (unsigned long long)sent, (double)longest_write_ns / 1e6);
    }
    if (exit_code == 0 && encoder_gone) {
        // Whatever is in the file can be played, and the recording can go on in
        // another one. FFmpeg writes nothing before it has two seconds.
        struct stat file;
        if (stat(app->ffmpeg_tail[app->ffmpeg_tail_len - 1], &file) == 0 && file.st_size > 0) {
            emit("LOST %.3f %s", seconds_between(ready_ns, last_write_ns),
                 clean && sound ? "the sound server stopped" : "the video encoder stopped");
            exit_code = EXIT_STREAM_LOST;
        } else {
            emit("ERROR the video encoder failed");
            exit_code = EXIT_ENCODER;
        }
    }
    if (exit_code == 0 && lost) {
        if (last_write_ns) {
            emit("LOST %.3f %s", seconds_between(ready_ns, g_lost_ns), g_lost_reason);
            exit_code = EXIT_STREAM_LOST;
        } else {
            emit("ERROR %s", g_lost_reason);
            exit_code = EXIT_NO_FRAMES;
        }
    }
    if (exit_code == 0 && !clean && last_write_ns) {
        emit("ERROR ffmpeg did not finish the file cleanly");
        exit_code = EXIT_ENCODER;
    }
    free(fitted);
    free(pic.data);
    track_close(app);
    fflush(stdout);
    _exit(exit_code);
    return NULL;
}

// ---------------------------------------------------------------------------
// Portal
// ---------------------------------------------------------------------------

static void on_session_started(GObject *source, GAsyncResult *res, gpointer user_data) {
    (void)source;
    CaptureApp *app = (CaptureApp *)user_data;
    GError *err = NULL;
    if (!xdp_session_start_finish(app->session, res, &err)) {
        emit("ERROR screen sharing was cancelled or denied (%s)", err ? err->message : "unknown");
        if (err) g_error_free(err);
        g_main_loop_quit(app->glib_loop);
        return;
    }

    const char *new_tok = xdp_session_get_restore_token(app->session);
    if (new_tok) save_token(app->token_path, new_tok);

    GVariant *streams = xdp_session_get_streams(app->session);
    if (!streams) {
        emit("ERROR the portal returned no screen-cast stream");
        g_main_loop_quit(app->glib_loop);
        return;
    }
    GVariantIter iter;
    g_variant_iter_init(&iter, streams);
    uint32_t node_id = 0;
    GVariant *props = NULL;
    if (g_variant_iter_next(&iter, "(u@a{sv})", &node_id, &props)) {
        app->pw_node_id = node_id;
        if (props) g_variant_unref(props);
    }
    if (app->pw_node_id == 0) {
        emit("ERROR the portal stream has no PipeWire node");
        g_main_loop_quit(app->glib_loop);
        return;
    }

    app->pw_fd = xdp_session_open_pipewire_remote(app->session);
    if (app->pw_fd < 0) {
        emit("ERROR cannot open the PipeWire remote");
        g_main_loop_quit(app->glib_loop);
        return;
    }
    app->portal_ok = true;
    g_main_loop_quit(app->glib_loop);
}

static void on_session_created(GObject *source, GAsyncResult *res, gpointer user_data) {
    (void)source;
    CaptureApp *app = (CaptureApp *)user_data;
    GError *err = NULL;
    app->session = xdp_portal_create_screencast_session_finish(app->portal, res, &err);
    if (!app->session) {
        emit("ERROR cannot create a screen-cast session (%s)", err ? err->message : "unknown");
        if (err) g_error_free(err);
        g_main_loop_quit(app->glib_loop);
        return;
    }
    xdp_session_start(app->session, NULL, NULL, on_session_started, app);
}

// The portal can block in its picker; a stop request must still end the helper.
static gboolean on_stop_during_portal(gint fd, GIOCondition cond, gpointer user_data) {
    (void)fd;
    (void)cond;
    CaptureApp *app = (CaptureApp *)user_data;
    g_stop_requested = 1;
    g_main_loop_quit(app->glib_loop);
    return G_SOURCE_REMOVE;
}

// ---------------------------------------------------------------------------
// PipeWire stream
// ---------------------------------------------------------------------------

static void on_stream_param_changed(void *userdata, uint32_t id, const struct spa_pod *param) {
    CaptureApp *app = (CaptureApp *)userdata;
    if (!param || id != SPA_PARAM_Format) return;
    if (spa_format_parse(param, &app->format.media_type, &app->format.media_subtype) < 0) return;
    if (app->format.media_type != SPA_MEDIA_TYPE_video ||
        app->format.media_subtype != SPA_MEDIA_SUBTYPE_raw)
        return;
    if (spa_format_video_raw_parse(param, &app->format.info.raw) < 0) return;

    uint32_t w = app->format.info.raw.size.width;
    uint32_t h = app->format.info.raw.size.height;
    if (w == 0 || h == 0) return;

    uint8_t params_buf[2048];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(params_buf, sizeof(params_buf));
    const struct spa_pod *params[4];
    uint32_t n_params = 3;
    params[0] = spa_pod_builder_add_object(
        &b, SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(8, 2, 16),
        SPA_PARAM_BUFFERS_blocks, SPA_POD_Int(1),
        // Rows may have padding at their end; some graphics drivers want that.
        SPA_PARAM_BUFFERS_size,
        SPA_POD_CHOICE_RANGE_Int((int)(w * h * 4), (int)(w * h * 4), INT32_MAX),
        SPA_PARAM_BUFFERS_stride, SPA_POD_CHOICE_RANGE_Int((int)(w * 4), (int)(w * 4), INT32_MAX),
        // No buffers in video memory: without a modifier nobody knows how their
        // pixels are arranged, and the processor reads them very slowly.
        SPA_PARAM_BUFFERS_dataType,
        SPA_POD_CHOICE_FLAGS_Int((1 << SPA_DATA_MemFd) | (1 << SPA_DATA_MemPtr)));
    params[1] = spa_pod_builder_add_object(
        &b, SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Header),
        SPA_PARAM_META_size, SPA_POD_Int(sizeof(struct spa_meta_header)));
    params[2] = spa_pod_builder_add_object(
        &b, SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_VideoTransform),
        SPA_PARAM_META_size, SPA_POD_Int(sizeof(struct spa_meta_videotransform)));
    if (app->track) {
        params[n_params++] = spa_pod_builder_add_object(
            &b, SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
            SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Cursor),
            SPA_PARAM_META_size,
            SPA_POD_CHOICE_RANGE_Int(CURSOR_META_SIZE(64, 64), CURSOR_META_SIZE(1, 1),
                                     CURSOR_META_SIZE(CURSOR_MAX, CURSOR_MAX)));
    }
    pw_stream_update_params(app->pw_stream, params, n_params);
}

// Converts one cursor pixel to straight-alpha RGBA. Compositors hand out
// premultiplied cursors, which is detected per image by the caller.
static bool cursor_pixel_layout(uint32_t fmt, int *r, int *g, int *b, int *a) {
    switch (fmt) {
    case SPA_VIDEO_FORMAT_RGBA: *r = 0; *g = 1; *b = 2; *a = 3; return true;
    case SPA_VIDEO_FORMAT_RGBx: *r = 0; *g = 1; *b = 2; *a = -1; return true;
    case SPA_VIDEO_FORMAT_BGRA: *r = 2; *g = 1; *b = 0; *a = 3; return true;
    case SPA_VIDEO_FORMAT_BGRx: *r = 2; *g = 1; *b = 0; *a = -1; return true;
    case SPA_VIDEO_FORMAT_ARGB: *r = 1; *g = 2; *b = 3; *a = 0; return true;
    case SPA_VIDEO_FORMAT_xRGB: *r = 1; *g = 2; *b = 3; *a = -1; return true;
    case SPA_VIDEO_FORMAT_ABGR: *r = 3; *g = 2; *b = 1; *a = 0; return true;
    case SPA_VIDEO_FORMAT_xBGR: *r = 3; *g = 2; *b = 1; *a = -1; return true;
    default: return false;
    }
}

// Reads a new cursor image from the metadata; false when it carries none.
static bool read_cursor_bitmap(CaptureApp *app, const struct spa_meta *meta,
                               const struct spa_meta_cursor *mc, uint32_t *w_out,
                               uint32_t *h_out) {
    if (mc->bitmap_offset < sizeof(*mc) ||
        (size_t)mc->bitmap_offset + sizeof(struct spa_meta_bitmap) > meta->size)
        return false;
    const struct spa_meta_bitmap *bm =
        SPA_PTROFF(mc, mc->bitmap_offset, const struct spa_meta_bitmap);
    uint32_t w = bm->size.width, h = bm->size.height;
    *w_out = w;
    *h_out = h;
    if (w == 0 || h == 0) return true;  // an empty image hides the cursor
    int ri, gi, bi, ai;
    if (w > CURSOR_MAX || h > CURSOR_MAX || !cursor_pixel_layout(bm->format, &ri, &gi, &bi, &ai))
        return false;
    size_t stride = bm->stride > 0 ? (size_t)bm->stride : (size_t)w * 4;
    size_t start = (size_t)mc->bitmap_offset + bm->offset;
    if (bm->offset < sizeof(*bm) || stride < (size_t)w * 4 ||
        start + stride * (h - 1) + (size_t)w * 4 > meta->size)
        return false;
    const uint8_t *px = SPA_PTROFF(mc, start, const uint8_t);
    uint8_t *out = app->shape_tmp;
    bool premultiplied = true;
    for (uint32_t y = 0; y < h; y++) {
        const uint8_t *row = px + y * stride;
        for (uint32_t x = 0; x < w; x++) {
            const uint8_t *p = row + x * 4;
            uint8_t *o = out + ((size_t)y * w + x) * 4;
            o[0] = p[ri];
            o[1] = p[gi];
            o[2] = p[bi];
            o[3] = ai < 0 ? 255 : p[ai];
            if (o[0] > o[3] || o[1] > o[3] || o[2] > o[3]) premultiplied = false;
        }
    }
    if (premultiplied) {
        for (size_t i = 0; i < (size_t)w * h; i++) {
            uint8_t *o = out + i * 4;
            if (o[3] == 0 || o[3] == 255) continue;
            for (int c = 0; c < 3; c++) o[c] = (uint8_t)((o[c] * 255 + o[3] / 2) / o[3]);
        }
    }
    return true;
}

static void track_cursor(CaptureApp *app, struct spa_buffer *buffer) {
    struct spa_meta *meta = spa_buffer_find_meta(buffer, SPA_META_Cursor);
    if (!meta || meta->size < sizeof(struct spa_meta_cursor)) return;
    const struct spa_meta_cursor *mc = meta->data;
    pthread_mutex_lock(&app->track_lock);
    if (!app->track) {
        pthread_mutex_unlock(&app->track_lock);
        return;
    }
    uint32_t id = 0;
    // An invalid cursor is not over this stream (another display, or hidden).
    if (spa_meta_cursor_is_valid(mc)) {
        uint32_t w, h;
        if (read_cursor_bitmap(app, meta, mc, &w, &h)) {
            // An empty image hides the cursor until the next image.
            app->bitmap_hidden = w == 0 || h == 0;
            size_t len = (size_t)w * h * 4;
            bool same = app->bitmap_hidden ||
                        (app->shape && app->shape_w == w && app->shape_h == h &&
                         app->shape_hx == mc->hotspot.x && app->shape_hy == mc->hotspot.y &&
                         memcmp(app->shape, app->shape_tmp, len) == 0);
            uint8_t *copy = same ? NULL : realloc(app->shape, len);
            if (copy) {
                memcpy(copy, app->shape_tmp, len);
                app->shape = copy;
                app->shape_w = w;
                app->shape_h = h;
                app->shape_hx = mc->hotspot.x;
                app->shape_hy = mc->hotspot.y;
                app->shape_id++;
                fprintf(app->track, "S %u %u %u %d %d ", app->shape_id, w, h, app->shape_hx,
                        app->shape_hy);
                for (size_t i = 0; i < len; i++) fprintf(app->track, "%02x", copy[i]);
                fputc('\n', app->track);
            }
        }
        id = app->bitmap_hidden ? 0 : app->shape_id;
    }
    int32_t x = mc->position.x, y = mc->position.y;
    const struct spa_rectangle *size = &app->format.info.raw.size;
    const bool lies = app->turned & 1;
    const uint32_t w = lies ? size->height : size->width, h = lies ? size->width : size->height;
    if (app->cosmic) upright_pointer(&x, &y, (int32_t)w, (int32_t)h, app->turned);
    if (app->frame_w) {
        // The picture of a resized window is moved, and cropped if it grew.
        x += margin(w & ~1u, app->frame_w);
        y += margin(h & ~1u, app->frame_h);
        if (x < 0 || y < 0 || x >= (int32_t)app->frame_w || y >= (int32_t)app->frame_h) id = 0;
    }
    if (id != app->last_id || (id && (x != app->last_x || y != app->last_y))) {
        uint64_t now = monotonic_ns();
        fprintf(app->track, "P %llu %d %d %u\n", (unsigned long long)now, x, y, id);
        app->last_x = x;
        app->last_y = y;
        app->last_id = id;
        __atomic_add_fetch(&app->cursor_updates, 1, __ATOMIC_RELAXED);
        // Flushed about once a second so a crash keeps most of the track.
        if (now - app->track_flushed_ns > 1000000000ULL) {
            fflush(app->track);
            app->track_flushed_ns = now;
        }
    }
    pthread_mutex_unlock(&app->track_lock);
}

// When the picture in a buffer was on the screen. Compositors that stamp their
// buffers use CLOCK_MONOTONIC; without a sensible stamp it is now.
static uint64_t picture_time(struct spa_buffer *buffer) {
    uint64_t now = monotonic_ns();
    const struct spa_meta_header *head =
        spa_buffer_find_meta_data(buffer, SPA_META_Header, sizeof(*head));
    if (!head || head->pts <= 0) return now;
    int64_t age = (int64_t)now - head->pts;
    return age > -100000000LL && age < 100000000LL ? (uint64_t)head->pts : now;
}

static void store_picture(CaptureApp *app, const uint8_t *src, size_t stride, uint32_t w,
                          uint32_t h, uint64_t at_ns) {
    Picture *pic = &app->incoming;
    const uint32_t uw = app->turned & 1 ? h : w, uh = app->turned & 1 ? w : h;
    // A window can have any size; an odd last row or column is left out.
    w = uw & ~1u;
    h = uh & ~1u;
    size_t need = nv12_size(w, h);
    if (need == 0) return;
    if (pic->size != need) {
        free(pic->data);
        pic->data = malloc(need);
        pic->size = pic->data ? need : 0;
        if (!pic->data) return;
    }
    if (app->turned && app->upright_cols != w) {
        free(app->upright);
        app->upright = malloc((size_t)w * UPRIGHT_ROWS * 4);
        app->upright_cols = app->upright ? w : 0;
        if (!app->upright) return;
    }
    const uint32_t fmt = app->format.info.raw.format;
    if (!app->turned) to_nv12(fmt, src, stride, pic->data, w, h, 0, h);
    for (uint32_t top = 0; app->turned && top < h; top += UPRIGHT_ROWS) {
        const uint32_t rows = h - top < UPRIGHT_ROWS ? h - top : UPRIGHT_ROWS;
        upright_rows(src, stride, uw, uh, app->turned, top, rows, w, app->upright);
        to_nv12(fmt, (const uint8_t *)app->upright, (size_t)w * 4, pic->data, w, h, top, rows);
    }
    pic->w = w;
    pic->h = h;
    pic->at_ns = at_ns;

    pthread_mutex_lock(&app->frame_lock);
    Picture old = app->latest;
    app->latest = *pic;
    *pic = old;
    app->has_new_picture = true;
    app->pictures++;
    app->ever_streamed = true;
    pthread_cond_signal(&app->frame_ready);
    pthread_mutex_unlock(&app->frame_lock);
}

static void on_stream_process(void *userdata) {
    CaptureApp *app = (CaptureApp *)userdata;
    struct pw_buffer *b = pw_stream_dequeue_buffer(app->pw_stream);
    if (!b) return;
    if (g_stop_requested) {
        pw_stream_queue_buffer(app->pw_stream, b);
        return;
    }

    const struct spa_meta_videotransform *turned = spa_buffer_find_meta_data(
        b->buffer, SPA_META_VideoTransform, sizeof(*turned));
    app->turned = turned && turned->transform <= SPA_META_TRANSFORMATION_Flipped270 ? turned->transform : 0;
    if (app->track) track_cursor(app, b->buffer);

    struct spa_data *d = &b->buffer->datas[0];
    uint32_t w = app->format.info.raw.size.width;
    uint32_t h = app->format.info.raw.size.height;
    // Corrupted or cursor-only buffers carry no new image.
    bool has_image = d->chunk && d->chunk->size > 0 &&
                     !(d->chunk->flags & SPA_CHUNK_FLAG_CORRUPTED);

    if (w > 0 && h > 0 && has_image) {
        uint8_t *src = NULL;
        void *mapped = NULL;
        size_t map_len = 0;
        size_t avail = 0;
        if (d->data) {
            src = (uint8_t *)d->data + d->chunk->offset;
            avail = d->maxsize > d->chunk->offset ? d->maxsize - d->chunk->offset : 0;
        } else if (d->type == SPA_DATA_MemFd && d->fd >= 0) {
            map_len = d->maxsize > 0 ? d->maxsize : (size_t)w * h * 4;
            mapped = mmap(NULL, map_len, PROT_READ, MAP_SHARED, (int)d->fd, d->mapoffset);
            if (mapped != MAP_FAILED) {
                src = (uint8_t *)mapped + d->chunk->offset;
                avail = map_len > d->chunk->offset ? map_len - d->chunk->offset : 0;
            }
        }

        size_t row_bytes = (size_t)w * 4;
        size_t stride = d->chunk->stride > 0 ? (size_t)d->chunk->stride : row_bytes;
        // A producer that lies about sizes must not make us read past the buffer.
        if (src && (stride < row_bytes || avail < stride * (h - 1) + row_bytes)) src = NULL;

        if (src) store_picture(app, src, stride, w, h, picture_time(b->buffer));
        if (mapped && mapped != MAP_FAILED) munmap(mapped, map_len);
    }
    pw_stream_queue_buffer(app->pw_stream, b);
}

static void on_stream_state_changed(void *userdata, enum pw_stream_state old,
                                    enum pw_stream_state state, const char *error) {
    CaptureApp *app = (CaptureApp *)userdata;
    log_err("stream %s -> %s%s%s", pw_stream_state_as_string(old),
            pw_stream_state_as_string(state), error ? ": " : "", error ? error : "");
    pthread_mutex_lock(&app->frame_lock);
    bool streamed = app->ever_streamed;
    pthread_mutex_unlock(&app->frame_lock);

    uint64_t paused_since = 0;
    if (state == PW_STREAM_STATE_PAUSED && streamed) paused_since = monotonic_ns();
    __atomic_store_n(&app->paused_since_ns, paused_since, __ATOMIC_RELAXED);

    if (state == PW_STREAM_STATE_ERROR) {
        if (streamed) {
            char reason[200];
            snprintf(reason, sizeof(reason), "the screen-cast stream failed (%s)",
                     error ? error : "unknown");
            stream_lost(reason, monotonic_ns());
        } else {
            emit("ERROR PipeWire stream failed (%s)", error ? error : "unknown");
            handle_stop_signal(0);
        }
    } else if (state == PW_STREAM_STATE_UNCONNECTED) {
        // The compositor ended the share (window closed, share revoked).
        if (streamed) {
            stream_lost("the screen-cast stream was disconnected", monotonic_ns());
        } else {
            handle_stop_signal(0);
        }
    }
}

static void on_registry_global_remove(void *userdata, uint32_t id) {
    CaptureApp *app = (CaptureApp *)userdata;
    if (id == app->pw_node_id) stream_lost("the screen-cast source went away", monotonic_ns());
}

static const struct pw_registry_events registry_events = {
    PW_VERSION_REGISTRY_EVENTS,
    .global_remove = on_registry_global_remove,
};

static const struct pw_stream_events stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_stream_state_changed,
    .param_changed = on_stream_param_changed,
    .process = on_stream_process,
};

// ---------------------------------------------------------------------------

static int usage(const char *argv0) {
    fprintf(stderr,
            "Usage: %s --protocol\n"
            "       %s [--token FILE] [--fps N] [--sources monitor|window|both]\n"
            "          [--cursor embedded|hidden|metadata] [--cursor-track FILE]\n"
            "          [--reset] -- <ffmpeg output args>\n",
            argv0, argv0);
    return 1;
}

int main(int argc, char **argv) {
    CaptureApp app;
    memset(&app, 0, sizeof(app));
    app.target_fps = 60;
    app.sources = XDP_OUTPUT_MONITOR;
    app.cursor_mode = XDP_CURSOR_MODE_EMBEDDED;
    app.pw_fd = -1;
    const char *desktop = getenv("XDG_CURRENT_DESKTOP");
    app.cosmic = desktop && strcasestr(desktop, "cosmic");
    const char *track_path = NULL;

    int i = 1;
    for (; i < argc; i++) {
        const char *a = argv[i];
        const char *v = i + 1 < argc ? argv[i + 1] : NULL;
        if (strcmp(a, "--protocol") == 0) {
            printf("%d\n", HELPER_PROTOCOL);
            return 0;
        } else if (strcmp(a, "--") == 0) {
            i++;
            break;
        } else if (strcmp(a, "--reset") == 0) {
            app.reset_token = true;
        } else if (strcmp(a, "--token") == 0 && v) {
            app.token_path = v;
            i++;
        } else if (strcmp(a, "--fps") == 0 && v) {
            app.target_fps = atoi(v);
            i++;
        } else if (strcmp(a, "--sources") == 0 && v) {
            app.sources = strcmp(v, "window") == 0 ? XDP_OUTPUT_WINDOW
                          : strcmp(v, "both") == 0 ? (XDP_OUTPUT_MONITOR | XDP_OUTPUT_WINDOW)
                                                   : XDP_OUTPUT_MONITOR;
            i++;
        } else if (strcmp(a, "--cursor") == 0 && v) {
            app.cursor_mode = strcmp(v, "hidden") == 0     ? XDP_CURSOR_MODE_HIDDEN
                              : strcmp(v, "metadata") == 0 ? XDP_CURSOR_MODE_METADATA
                                                           : XDP_CURSOR_MODE_EMBEDDED;
            i++;
        } else if (strcmp(a, "--cursor-track") == 0 && v) {
            track_path = v;
            i++;
        } else {
            return usage(argv[0]);
        }
    }
    if (i >= argc) return usage(argv[0]);
    app.ffmpeg_tail = &argv[i];
    app.ffmpeg_tail_len = argc - i;
    if (app.target_fps <= 0 || app.target_fps > 240) app.target_fps = 60;
    pthread_mutex_init(&app.track_lock, NULL);
    if (app.cursor_mode == XDP_CURSOR_MODE_METADATA) {
        if (!track_path) return usage(argv[0]);
        app.shape_tmp = malloc((size_t)CURSOR_MAX * CURSOR_MAX * 4);
        int fd = open(track_path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
        app.track = fd >= 0 ? fdopen(fd, "w") : NULL;
        if (!app.track || !app.shape_tmp) {
            emit("ERROR cannot write the cursor track %s", track_path);
            return EXIT_ENCODER;
        }
        fputs("HGSR-CURSOR 1\n", app.track);
    }

    // A dead FFmpeg must surface as a write error, not kill the helper.
    signal(SIGPIPE, SIG_IGN);
    if (pipe2(g_stop_pipe, O_CLOEXEC | O_NONBLOCK) < 0) g_stop_pipe[0] = g_stop_pipe[1] = -1;
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = handle_stop_signal;
    sigaction(SIGINT, &sa, NULL);
    sigaction(SIGTERM, &sa, NULL);
    pthread_mutex_init(&app.frame_lock, NULL);
    pthread_condattr_t cond_attr;
    pthread_condattr_init(&cond_attr);
    pthread_condattr_setclock(&cond_attr, CLOCK_MONOTONIC);
    pthread_cond_init(&app.frame_ready, &cond_attr);

    app.glib_loop = g_main_loop_new(NULL, FALSE);
    app.portal = xdp_portal_new();
    if (g_stop_pipe[0] >= 0) g_unix_fd_add(g_stop_pipe[0], G_IO_IN, on_stop_during_portal, &app);
    struct stat st;
    if (fstat(STDIN_FILENO, &st) == 0 && S_ISFIFO(st.st_mode))
        g_unix_fd_add(STDIN_FILENO, G_IO_IN | G_IO_HUP | G_IO_ERR, on_stop_during_portal, &app);

    char *saved_tok = app.reset_token ? NULL : load_token(app.token_path);
    xdp_portal_create_screencast_session(app.portal, app.sources, 0, app.cursor_mode,
                                         XDP_PERSIST_MODE_PERSISTENT, saved_tok, NULL,
                                         on_session_created, &app);
    g_main_loop_run(app.glib_loop);
    g_free(saved_tok);

    if (g_stop_requested && !app.portal_ok) {
        if (app.session) xdp_session_close(app.session);
        return 0;
    }
    if (!app.portal_ok) {
        if (app.session) xdp_session_close(app.session);
        return EXIT_PORTAL;
    }

    pw_init(&argc, &argv);
    app.pw_loop = pw_main_loop_new(NULL);
    app.pw_ctx = pw_context_new(pw_main_loop_get_loop(app.pw_loop), NULL, 0);
    app.pw_core = pw_context_connect_fd(app.pw_ctx, app.pw_fd, NULL, 0);
    if (!app.pw_core) {
        emit("ERROR cannot connect to PipeWire");
        return EXIT_PIPEWIRE;
    }
    // Watching the node catches a portal that dies without ending the stream.
    app.pw_registry = pw_core_get_registry(app.pw_core, PW_VERSION_REGISTRY, 0);
    if (app.pw_registry) {
        pw_registry_add_listener(app.pw_registry, &app.registry_listener, &registry_events, &app);
    }
    // A portal that does not drive the stream itself (COSMIC) is asked for one
    // picture per cycle of the PipeWire graph, 47 a second by default. Two
    // cycles per frame leave none out.
    char latency[32];
    snprintf(latency, sizeof(latency), "%d/48000", 48000 / (app.target_fps * 2));
    app.pw_stream = pw_stream_new(app.pw_core, "hypergsr-screencast",
                                  pw_properties_new(PW_KEY_MEDIA_TYPE, "Video",
                                                    PW_KEY_MEDIA_CATEGORY, "Capture",
                                                    PW_KEY_MEDIA_ROLE, "Screen",
                                                    PW_KEY_NODE_LATENCY, latency, NULL));
    pw_stream_add_listener(app.pw_stream, &app.stream_listener, &stream_events, &app);

    uint8_t buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buf, sizeof(buf));
    const struct spa_pod *params[1];
    params[0] = spa_pod_builder_add_object(
        &b, SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        SPA_FORMAT_VIDEO_format,
        SPA_POD_CHOICE_ENUM_Id(7, SPA_VIDEO_FORMAT_BGRx, SPA_VIDEO_FORMAT_BGRx,
                               SPA_VIDEO_FORMAT_BGRA, SPA_VIDEO_FORMAT_RGBx,
                               SPA_VIDEO_FORMAT_RGBA, SPA_VIDEO_FORMAT_xRGB,
                               SPA_VIDEO_FORMAT_xBGR),
        SPA_FORMAT_VIDEO_size,
        SPA_POD_CHOICE_RANGE_Rectangle(&SPA_RECTANGLE(1920, 1080), &SPA_RECTANGLE(16, 16),
                                       &SPA_RECTANGLE(8192, 8192)),
        SPA_FORMAT_VIDEO_framerate,
        SPA_POD_CHOICE_RANGE_Fraction(&SPA_FRACTION(app.target_fps, 1), &SPA_FRACTION(0, 1),
                                      &SPA_FRACTION(240, 1)));

    if (pw_stream_connect(app.pw_stream, PW_DIRECTION_INPUT, app.pw_node_id,
                          (enum pw_stream_flags)(PW_STREAM_FLAG_AUTOCONNECT |
                                                 PW_STREAM_FLAG_MAP_BUFFERS),
                          params, 1) < 0) {
        emit("ERROR cannot connect to the screen-cast stream");
        return EXIT_PIPEWIRE;
    }

    // The writer thread finalizes the file and exits the process.
    pthread_t writer_tid;
    pthread_create(&writer_tid, NULL, encoder_writer_thread, &app);
    pw_main_loop_run(app.pw_loop);
    pthread_join(writer_tid, NULL);
    return 0;
}
