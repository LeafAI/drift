// os_log is a macro that needs a constant format string in this binary, so it cannot be called from Rust.
#include <os/log.h>

void drift_os_log(unsigned char type, const char *message) {
    static os_log_t log;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        log = os_log_create("com.leafai.drift", "daemon");
    });
    os_log_with_type(log, (os_log_type_t)type, "%{public}s", message);
}
