// Loaded into the scratch Bolo by cursor_e2e.py: right before a key press leaves this process,
// it is dropped unless the app in front is one of the check's own (BOLO_E2E_PIDS). Its key
// presses are marked, so that the check can tell them from the user's.
#include <ApplicationServices/ApplicationServices.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#pragma clang diagnostic ignored "-Wdeprecated-declarations"

static int front_is_ours(void) {
    ProcessSerialNumber psn;
    pid_t front = 0;
    if (GetFrontProcess(&psn) || GetProcessPID(&psn, &front)) return 0;
    const char *list = getenv("BOLO_E2E_PIDS");
    char *copy = strdup(list ? list : ""), *rest = copy, *pid;
    int ours = 0;
    while ((pid = strsep(&rest, ","))) ours |= *pid && atoi(pid) == front;
    free(copy);
    return ours;
}

static void post(CGEventTapLocation tap, CGEventRef event) {
    if (!front_is_ours()) {
        fprintf(stderr, "[only-here] key press dropped: another app is in front\n");
        return;
    }
    CGEventSetIntegerValueField(event, kCGEventSourceUserData, 0xB010);
    CGEventPost(tap, event);
}

__attribute__((used, section("__DATA,__interpose"))) static struct {
    const void *replacement, *original;
} interpose_post = {(const void *)post, (const void *)CGEventPost};
