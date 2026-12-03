// Test helper: hold a server grab (so the X server stops serving every other
// client, the way a wedged connection looks from inside the app), optionally
// kill one client's connection while holding it.
//   xgrab hold SECONDS
//   xgrab grabkill DELAY_SECONDS WINDOW_ID
#include <X11/Xlib.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
int main(int argc, char **argv) {
    Display *d = XOpenDisplay(NULL);
    if (!d) { fprintf(stderr, "no display\n"); return 1; }
    if (argc >= 3 && !strcmp(argv[1], "hold")) {
        XGrabServer(d); XSync(d, False);
        fprintf(stderr, "grabbed for %s s\n", argv[2]);
        sleep(atoi(argv[2]));
        XUngrabServer(d); XSync(d, False);
        fprintf(stderr, "released\n");
    } else if (argc >= 4 && !strcmp(argv[1], "grabkill")) {
        XGrabServer(d); XSync(d, False);
        fprintf(stderr, "grabbed; killing client of 0x%lx in %s s\n", strtoul(argv[3], NULL, 0), argv[2]);
        sleep(atoi(argv[2]));
        XKillClient(d, strtoul(argv[3], NULL, 0)); XSync(d, False);
        fprintf(stderr, "killed client connection\n");
        sleep(1);
        XUngrabServer(d); XSync(d, False);
    } else { fprintf(stderr, "usage\n"); return 2; }
    XCloseDisplay(d);
    return 0;
}
