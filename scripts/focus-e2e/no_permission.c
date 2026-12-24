// Loaded into the daemon by focus_e2e.py: this process sees a Mac on which Accessibility
// was never granted. Key events it posts are dropped silently, as macOS drops them, and an
// event tap that could swallow keys is refused. The Mac's real permissions are not touched.
#include <ApplicationServices/ApplicationServices.h>

static Boolean untrusted(void) { return false; }
static bool may_not_post(void) { return false; }
static void drop(CGEventTapLocation tap, CGEventRef event) { (void)tap, (void)event; }
static CFMachPortRef refuse_tap(CGEventTapLocation tap, CGEventTapPlacement place,
                                CGEventTapOptions options, CGEventMask events,
                                CGEventTapCallBack callback, void *info) {
    (void)tap, (void)place, (void)options, (void)events, (void)callback, (void)info;
    return NULL;
}

#define INTERPOSE(mine, theirs)                                                               \
    __attribute__((used, section("__DATA,__interpose"))) static struct {                      \
        const void *replacement, *original;                                                   \
    } interpose_##theirs = {(const void *)mine, (const void *)theirs};

INTERPOSE(untrusted, AXIsProcessTrusted)
INTERPOSE(may_not_post, CGPreflightPostEventAccess)
INTERPOSE(drop, CGEventPost)
INTERPOSE(refuse_tap, CGEventTapCreate)
