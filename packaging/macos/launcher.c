/*
 * Miter .app launcher.
 *
 * The real Rust executable lives next to this launcher as "miter-bin" (a
 * sibling filename is used instead of "miter" because the default macOS
 * filesystem is case-insensitive).  This launcher resolves the bundle path
 * from its own executable, exports relocatable GTK/GLib/Pango/fontconfig
 * locations under Contents/Resources, drops the Finder -psn_* argument, and
 * execs the real binary.  It is deliberately a compiled Mach-O rather than a
 * shell script so the bundle can be ad-hoc signed cleanly.
 */

#include <errno.h>
#include <limits.h>
#include <mach-o/dyld.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#ifndef MITER_PIXBUF_VERSION
#define MITER_PIXBUF_VERSION "2.10.0"
#endif

static void fail(const char *what) {
    fprintf(stderr, "Miter launcher: %s: %s\n", what, strerror(errno));
    _exit(127);
}

static void put_env(const char *name, const char *value) {
    if (setenv(name, value, 1) != 0) {
        fail("setenv");
    }
}

static void prepend_env(const char *name, const char *value) {
    const char *old = getenv(name);
    if (old != NULL && *old != '\0') {
        size_t length = strlen(value) + 1 + strlen(old) + 1;
        char *joined = malloc(length);
        if (joined == NULL) {
            fail("malloc");
        }
        snprintf(joined, length, "%s:%s", value, old);
        if (setenv(name, joined, 1) != 0) {
            fail("setenv");
        }
        free(joined);
    } else {
        put_env(name, value);
    }
}

static void env_if_readable(const char *name, const char *path) {
    if (access(path, R_OK) == 0) {
        put_env(name, path);
    }
}

static void env_if_directory(const char *name, const char *path) {
    if (access(path, X_OK) == 0) {
        put_env(name, path);
    }
}

int main(int argc, char **argv) {
    char raw[PATH_MAX];
    uint32_t raw_size = sizeof(raw);
    if (_NSGetExecutablePath(raw, &raw_size) != 0) {
        fail("_NSGetExecutablePath");
    }

    char executable[PATH_MAX];
    if (realpath(raw, executable) == NULL) {
        fail("realpath");
    }

    char *slash = strrchr(executable, '/');
    if (slash == NULL) {
        errno = EINVAL;
        fail("bundle path");
    }
    *slash = '\0';

    /* executable is now Contents/MacOS. */
    char macos[PATH_MAX];
    snprintf(macos, sizeof(macos), "%s", executable);

    char contents[PATH_MAX];
    snprintf(contents, sizeof(contents), "%s", macos);
    slash = strrchr(contents, '/');
    if (slash == NULL) {
        errno = EINVAL;
        fail("Contents path");
    }
    *slash = '\0';

    char resources[PATH_MAX];
    snprintf(resources, sizeof(resources), "%s/Resources", contents);

    char app_root[PATH_MAX];
    snprintf(app_root, sizeof(app_root), "%s", contents);
    slash = strrchr(app_root, '/');
    if (slash == NULL) {
        errno = EINVAL;
        fail("app root path");
    }
    *slash = '\0';

    char launcher_path[PATH_MAX];
    snprintf(launcher_path, sizeof(launcher_path), "%s/Miter", macos);

    char path[PATH_MAX];
    char share[PATH_MAX];
    char lib[PATH_MAX];
    char etc[PATH_MAX];
    snprintf(share, sizeof(share), "%s/share", resources);
    snprintf(lib, sizeof(lib), "%s/lib", resources);
    snprintf(etc, sizeof(etc), "%s/etc", resources);

    /* FreeDesktop lookup paths: bundle first, then normal system locations. */
    prepend_env("XDG_DATA_DIRS", share);
    prepend_env("XDG_CONFIG_DIRS", etc);
    put_env("GTK_DATA_PREFIX", resources);
    put_env("GTK_EXE_PREFIX", resources);
    put_env("GTK_PATH", resources);
    put_env("MITER_APP_BUNDLE", app_root);
    put_env("MITER_APP_RESOURCES", resources);
    put_env("MITER_APP_LAUNCHER", launcher_path);

    snprintf(path, sizeof(path), "%s/glib-2.0/schemas", share);
    put_env("GSETTINGS_SCHEMA_DIR", path);

    snprintf(path, sizeof(path), "%s/gdk-pixbuf-2.0/%s/loaders.cache", lib, MITER_PIXBUF_VERSION);
    env_if_readable("GDK_PIXBUF_MODULE_FILE", path);
    snprintf(path, sizeof(path), "%s/gdk-pixbuf-2.0/%s/loaders", lib, MITER_PIXBUF_VERSION);
    env_if_directory("GDK_PIXBUF_MODULEDIR", path);

    snprintf(path, sizeof(path), "%s/gtk-3.0/3.0.0/immodules.cache", lib);
    env_if_readable("GTK_IM_MODULE_FILE", path);

    snprintf(path, sizeof(path), "%s/pango/pangorc", etc);
    env_if_readable("PANGO_RC_FILE", path);

    snprintf(path, sizeof(path), "%s/fonts/fonts.conf", etc);
    env_if_readable("FONTCONFIG_FILE", path);
    snprintf(path, sizeof(path), "%s/fonts", etc);
    env_if_directory("FONTCONFIG_PATH", path);

    snprintf(path, sizeof(path), "%s/charset.alias", lib);
    if (access(path, R_OK) == 0) {
        put_env("CHARSETALIASDIR", lib);
    }

    char target[PATH_MAX];
    snprintf(target, sizeof(target), "%s/miter-bin", macos);

    /* Keep the bundle self-consistent even when launched from a Homebrew
       shell or an automation environment. */
    unsetenv("DYLD_LIBRARY_PATH");
    unsetenv("DYLD_FALLBACK_LIBRARY_PATH");
    unsetenv("DYLD_FRAMEWORK_PATH");
    unsetenv("DYLD_VERSIONED_LIBRARY_PATH");

    char **args = calloc((size_t)argc + 1, sizeof(char *));
    if (args == NULL) {
        fail("calloc");
    }
    int written = 0;
    for (int i = 0; i < argc; i++) {
        if (i > 0 && strncmp(argv[i], "-psn_", 5) == 0) {
            continue;
        }
        args[written++] = argv[i];
    }
    args[written] = NULL;

    execv(target, args);
    fail("execv(miter-bin)");
    return 127;
}
