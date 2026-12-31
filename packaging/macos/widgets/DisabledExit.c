#include <pwd.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

static int bridge_exists(void) {
    struct passwd *pw = getpwuid(getuid());
    const char *home = (pw && pw->pw_dir) ? pw->pw_dir : getenv("HOME");
    if (!home) {
        return 0;
    }
    char path[1024];
    int n = snprintf(
        path,
        sizeof(path),
        "%s/Library/Application Support/HexaAgent/widgets/bridge.json",
        home
    );
    return n > 0 && (size_t)n < sizeof(path) && access(path, R_OK) == 0;
}

/*
 * macOS `chronod` / ExtensionKit ignores `pluginkit -e ignore` for WidgetKit extensions
 * and immediately freezes `_NSExtensionMain` in memory via RunningBoard after ~90 ms.
 * When HexaAgent widgets are disabled (`bridge.json` absent), exit cleanly with status 0
 * so the extension never stays resident in Activity Monitor.
 */
__attribute__((constructor))
static void hexa_widgets_exit_if_disabled(void) {
    if (!bridge_exists()) {
        _exit(0);
    }
}
