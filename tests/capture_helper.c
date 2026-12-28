/* Tests the capture helper's handling of pictures from a turned monitor. CI builds
   and runs this file; by hand, from the project's folder:

   gcc -O2 tests/capture_helper.c -o /tmp/capture_helper_test \
     $(pkg-config --cflags --libs libportal libpipewire-0.3 gio-2.0) -lpthread &&
     /tmp/capture_helper_test
*/
#define main helper_main
#include "../src/pw_portal_capture.c"
#undef main

#define CHECK(ok)                                                                       \
    do {                                                                                \
        if (!(ok)) {                                                                    \
            fprintf(stderr, "line %d: %s, picture turned %u\n", __LINE__, #ok, turned); \
            return false;                                                               \
        }                                                                               \
    } while (0)

typedef struct {
    uint32_t w, h;
    uint32_t *px;
} Image;

static Image image(uint32_t w, uint32_t h) {
    return (Image){w, h, calloc((size_t)w * h, 4)};
}

static Image mirrored(Image a) {
    Image b = image(a.w, a.h);
    for (uint32_t y = 0; y < a.h; y++)
        for (uint32_t x = 0; x < a.w; x++) b.px[y * b.w + a.w - 1 - x] = a.px[y * a.w + x];
    return b;
}

// Counterclockwise: the right edge becomes the top.
static Image quarter_turned(Image a) {
    Image b = image(a.h, a.w);
    for (uint32_t y = 0; y < a.h; y++)
        for (uint32_t x = 0; x < a.w; x++) b.px[(a.w - 1 - x) * b.w + y] = a.px[y * a.w + x];
    return b;
}

static CaptureApp *new_app(void) {
    CaptureApp *app = calloc(1, sizeof(*app));
    pthread_mutex_init(&app->frame_lock, NULL);
    pthread_cond_init(&app->frame_ready, NULL);
    app->format.info.raw.format = SPA_VIDEO_FORMAT_BGRx;
    return app;
}

// A turned picture is stored like the upright one.
static bool stored_upright(uint32_t w, uint32_t h, uint32_t turned) {
    Image upright = image(w, h);
    for (uint32_t i = 0; i < w * h; i++) upright.px[i] = i * 2654435761u;
    Image sent = turned & 4 ? mirrored(upright) : upright;
    for (uint32_t i = 0; i < (turned & 3); i++) sent = quarter_turned(sent);

    CaptureApp *want = new_app(), *got = new_app();
    store_picture(want, (const uint8_t *)upright.px, (size_t)w * 4, w, h, 1);
    got->turned = turned;
    store_picture(got, (const uint8_t *)sent.px, (size_t)sent.w * 4, sent.w, sent.h, 1);
    CHECK(want->latest.w == (w & ~1u) && want->latest.h == (h & ~1u));
    CHECK(got->latest.w == want->latest.w && got->latest.h == want->latest.h);
    CHECK(memcmp(got->latest.data, want->latest.data, want->latest.size) == 0);
    return true;
}

// The pointer comes back from where COSMIC puts it, which is what
// Transform::transform_point_in of smithay says.
static bool pointer_upright(int32_t w, int32_t h, uint32_t turned) {
    for (int32_t x = 0; x <= w; x += 7) {
        for (int32_t y = 0; y <= h; y += 5) {
            const int32_t sent[8][2] = {{x, y},     {h - y, x}, {w - x, h - y}, {y, w - x},
                                        {w - x, y}, {y, x},     {x, h - y},     {h - y, w - x}};
            int32_t px = sent[turned][0], py = sent[turned][1];
            upright_pointer(&px, &py, w, h, turned);
            CHECK(px == x && py == y);
        }
    }
    return true;
}

int main(void) {
    bool ok = true;
    for (uint32_t turned = 0; turned < 8; turned++) {
        ok &= stored_upright(118, 86, turned) && stored_upright(119, 87, turned);
        ok &= stored_upright(64, 2, turned) && stored_upright(3, 131, turned);
        ok &= pointer_upright(1920, 1080, turned);
    }
    puts(ok ? "turned pictures: ok" : "turned pictures: FAILED");
    return ok ? 0 : 1;
}
