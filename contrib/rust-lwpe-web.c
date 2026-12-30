/* Optional standalone WebKitGTK + gtk-layer-shell helper for `type = "web"` wallpapers.
 * Never linked into the core rust-lwpe binary; spawned only while playing a web wallpaper.
 */
#include <gtk/gtk.h>
#include <gtk-layer-shell/gtk-layer-shell.h>
#include <webkit2/webkit2.h>
#include <glib-unix.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

#define MIN_WINDOW_SIZE 64
#define MAX_WINDOW_SIZE 8192
#define MAX_RECT_POS 32768

static int parse_int(const char **p, int min, int max, int *out) {
    const char *s = *p;
    int v = 0;
    if (*s < '0' || *s > '9') return 0;
    while (*s >= '0' && *s <= '9') {
        int d = *s - '0';
        if (v > (max - d) / 10) return 0;
        v = v * 10 + d;
        s++;
    }
    if (v < min) return 0;
    *p = s;
    *out = v;
    return 1;
}

static int parse_window_size(const char *s, int *out_w, int *out_h) {
    if (!s || !s[0]) return 0;
    int w = 0, h = 0;
    const char *p = s;
    if (!parse_int(&p, MIN_WINDOW_SIZE, MAX_WINDOW_SIZE, &w)) return 0;
    if (*p != 'x' && *p != 'X') return 0;
    p++;
    if (!parse_int(&p, MIN_WINDOW_SIZE, MAX_WINDOW_SIZE, &h)) return 0;
    if (*p != '\0') return 0;
    *out_w = w;
    *out_h = h;
    return 1;
}

/* `X,Y,WxH` inside the output, in logical pixels. A split cell may be smaller than MIN_WINDOW_SIZE. */
static int parse_rect(const char *p, GdkRectangle *r) {
    return parse_int(&p, 0, MAX_RECT_POS, &r->x) && *p++ == ','
        && parse_int(&p, 0, MAX_RECT_POS, &r->y) && *p++ == ','
        && parse_int(&p, 1, MAX_WINDOW_SIZE, &r->width) && *p++ == 'x'
        && parse_int(&p, 1, MAX_WINDOW_SIZE, &r->height) && *p == '\0';
}

static gboolean on_stdin(gint fd, GIOCondition cond, gpointer wv) {
    (void)cond;
    char c;
    if (read(fd, &c, 1) != 1) return G_SOURCE_REMOVE;
    webkit_web_view_set_is_muted(WEBKIT_WEB_VIEW(wv), c == '1');
    return G_SOURCE_CONTINUE;
}

static int select_output(GtkWindow *win, const char *name) {
    if (!name || !name[0]) return 1;
    GdkDisplay *dpy = gdk_display_get_default();
    GdkScreen *scr = gdk_screen_get_default();
    if (!dpy || !scr) return 0;
    int n = gdk_display_get_n_monitors(dpy);
    for (int i = 0; i < n; i++) {
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wdeprecated-declarations"
        gchar *plug = gdk_screen_get_monitor_plug_name(scr, i);
#pragma GCC diagnostic pop
        if (plug && strcmp(plug, name) == 0) {
            gtk_layer_set_monitor(win, gdk_display_get_monitor(dpy, i));
            g_free(plug);
            return 1;
        }
        g_free(plug);
    }
    return 0;
}

static const char *PRELUDE =
    "if (!window.wallpaperRegisterAudioListener) { window.wallpaperRegisterAudioListener = function() {}; }\n"
    "if (!window.wallpaperRegisterMediaStatusListener) { window.wallpaperRegisterMediaStatusListener = function() {}; }\n"
    "if (!window.wallpaperRegisterMediaPlaybackListener) { window.wallpaperRegisterMediaPlaybackListener = function() {}; }\n"
    "if (!window.wallpaperRegisterMediaThumbnailListener) { window.wallpaperRegisterMediaThumbnailListener = function() {}; }\n"
    "if (!window.wallpaperRegisterMediaPropertiesListener) { window.wallpaperRegisterMediaPropertiesListener = function() {}; }\n"
    "if (!window.wallpaperRegisterMediaTimelineListener) { window.wallpaperRegisterMediaTimelineListener = function() {}; }\n";

/* A `directory` user property (`--dir KEY PATH EXTS`): scanned with subfolders after load and
 * watched with GFileMonitor (inotify), so files reach the page's window.__lwpeDir like WE's events. */
typedef struct {
    WebKitWebView *wv;
    const char *key;
    const char *path;
    gchar **exts;
    GPtrArray *monitors;
} Dir;

static gboolean ext_ok(Dir *d, const char *name) {
    const char *dot = strrchr(name, '.');
    if (!dot) return FALSE;
    for (gchar **e = d->exts; *e; e++)
        if (g_ascii_strcasecmp(dot + 1, *e) == 0) return TRUE;
    return FALSE;
}

static void js_str(GString *s, const char *p) {
    g_string_append_c(s, '"');
    for (; *p; p++) {
        unsigned char c = (unsigned char)*p;
        if (c == '"' || c == '\\') g_string_append_c(s, '\\'), g_string_append_c(s, c);
        else if (c < 0x20) g_string_append_printf(s, "\\u%04x", c);
        else g_string_append_c(s, c);
    }
    g_string_append_c(s, '"');
}

static void dir_call(Dir *d, const char *op, GPtrArray *paths) {
    GString *s = g_string_new("window.__lwpeDir && window.__lwpeDir(");
    js_str(s, op);
    g_string_append_c(s, ',');
    js_str(s, d->key);
    g_string_append(s, ",[");
    for (guint i = 0; i < paths->len; i++) {
        if (i) g_string_append_c(s, ',');
        js_str(s, g_ptr_array_index(paths, i));
    }
    g_string_append(s, "]);");
    webkit_web_view_evaluate_javascript(d->wv, s->str, -1, NULL, NULL, NULL, NULL, NULL);
    g_string_free(s, TRUE);
}

static void on_dir_change(GFileMonitor *m, GFile *f, GFile *other, GFileMonitorEvent ev, gpointer data);

static void add_if_matching(Dir *d, GFile *f, GPtrArray *out) {
    gchar *name = g_file_get_basename(f);
    if (ext_ok(d, name)) g_ptr_array_add(out, g_file_get_path(f));
    g_free(name);
}

/* shortcut: runs on the UI thread, so a folder with very many files delays the page once at load; move to a GTask if that shows up. */
static void scan(Dir *d, GFile *dir, GPtrArray *out) {
    GFileMonitor *m = g_file_monitor_directory(dir, G_FILE_MONITOR_WATCH_MOVES, NULL, NULL);
    if (m) {
        g_signal_connect(m, "changed", G_CALLBACK(on_dir_change), d);
        g_ptr_array_add(d->monitors, m);
    }
    GFileEnumerator *en = g_file_enumerate_children(dir, "standard::name,standard::type", G_FILE_QUERY_INFO_NOFOLLOW_SYMLINKS, NULL, NULL);
    if (!en) return;
    GFileInfo *info;
    while ((info = g_file_enumerator_next_file(en, NULL, NULL))) {
        GFile *child = g_file_get_child(dir, g_file_info_get_name(info));
        /* symlinked folders are not followed, so a link loop cannot recurse forever */
        if (g_file_info_get_file_type(info) == G_FILE_TYPE_DIRECTORY) scan(d, child, out);
        else add_if_matching(d, child, out);
        g_object_unref(child);
        g_object_unref(info);
    }
    g_object_unref(en);
}

static void on_dir_change(GFileMonitor *m, GFile *f, GFile *other, GFileMonitorEvent ev, gpointer data) {
    (void)m;
    Dir *d = data;
    GPtrArray *a = g_ptr_array_new_with_free_func(g_free);
    if (ev == G_FILE_MONITOR_EVENT_DELETED || ev == G_FILE_MONITOR_EVENT_MOVED_OUT || ev == G_FILE_MONITOR_EVENT_RENAMED) {
        g_ptr_array_add(a, g_file_get_path(f));
        dir_call(d, "remove", a);
        g_ptr_array_set_size(a, 0);
        if (ev == G_FILE_MONITOR_EVENT_RENAMED && other) f = other, ev = G_FILE_MONITOR_EVENT_MOVED_IN;
    }
    if (ev == G_FILE_MONITOR_EVENT_CREATED || ev == G_FILE_MONITOR_EVENT_MOVED_IN) {
        if (g_file_query_file_type(f, G_FILE_QUERY_INFO_NOFOLLOW_SYMLINKS, NULL) == G_FILE_TYPE_DIRECTORY) scan(d, f, a);
        else if (ev == G_FILE_MONITOR_EVENT_MOVED_IN) add_if_matching(d, f, a);
    } else if (ev == G_FILE_MONITOR_EVENT_CHANGES_DONE_HINT) {
        add_if_matching(d, f, a); /* a new or rewritten file, once it is fully written */
    }
    if (a->len) dir_call(d, "add", a);
    g_ptr_array_free(a, TRUE);
}

static gchar *props_json = NULL;
static GPtrArray *dirs = NULL;

static void on_load_changed(WebKitWebView *wv, WebKitLoadEvent ev, gpointer user_data) {
    (void)user_data;
    if (ev != WEBKIT_LOAD_FINISHED) return;
    if (props_json && props_json[0]) {
        gchar *js = g_strdup_printf(
            "(function(raw){ try { if (window.wallpaperPropertyListener && window.wallpaperPropertyListener.applyUserProperties) {"
            " var out={}; for (var k in raw) { out[k] = { value: raw[k] }; }"
            " window.wallpaperPropertyListener.applyUserProperties(out); } } catch(e){} })(%s);",
            props_json);
        webkit_web_view_evaluate_javascript(wv, js, -1, NULL, NULL, NULL, NULL, NULL);
        g_free(js);
    }
    for (guint i = 0; dirs && i < dirs->len; i++) {
        Dir *d = g_ptr_array_index(dirs, i);
        if (d->monitors->len) continue; /* already scanned on an earlier load */
        GPtrArray *a = g_ptr_array_new_with_free_func(g_free);
        GFile *root = g_file_new_for_path(d->path);
        scan(d, root, a);
        g_object_unref(root);
        dir_call(d, "add", a);
        g_ptr_array_set_size(a, 0);
        dir_call(d, "ready", a);
        g_ptr_array_free(a, TRUE);
    }
}

int main(int argc, char **argv) {
    const char *output = NULL;
    const char *html_path = NULL;
    const char *props_path = NULL;
    const char *extra_js = NULL;
    int window_mode = 0;
    int win_w = 0, win_h = 0;
    int rect_mode = 0;
    GdkRectangle rect = {0, 0, 0, 0};
    GtkLayerShellLayer layer = GTK_LAYER_SHELL_LAYER_BACKGROUND;
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--output") == 0 && i + 1 < argc) {
            output = argv[++i];
        } else if (strcmp(argv[i], "--layer") == 0 && i + 1 < argc) {
            const char *lvl = argv[++i];
            /* "above" is the bottom layer too, as in wl.rs: over the desktop's own wallpaper, under windows */
            if (strcmp(lvl, "bottom") == 0 || strcmp(lvl, "above") == 0) {
                layer = GTK_LAYER_SHELL_LAYER_BOTTOM;
            } else if (strcmp(lvl, "background") == 0) {
                layer = GTK_LAYER_SHELL_LAYER_BACKGROUND;
            }
        } else if (strcmp(argv[i], "--window") == 0) {
            if (i + 1 >= argc) {
                fprintf(stderr, "rust-lwpe-web: --window requires WxH (%d..=%d)\n", MIN_WINDOW_SIZE, MAX_WINDOW_SIZE);
                return 2;
            }
            const char *val = argv[++i];
            if (!parse_window_size(val, &win_w, &win_h)) {
                fprintf(stderr, "rust-lwpe-web: invalid --window size '%s' (expected WxH, %d..=%d)\n", val, MIN_WINDOW_SIZE, MAX_WINDOW_SIZE);
                return 2;
            }
            window_mode = 1;
        } else if (strcmp(argv[i], "--rect") == 0) {
            if (i + 1 >= argc) {
                fprintf(stderr, "rust-lwpe-web: --rect requires X,Y,WxH (X,Y 0..=%d, W,H 1..=%d)\n", MAX_RECT_POS, MAX_WINDOW_SIZE);
                return 2;
            }
            const char *val = argv[++i];
            if (!parse_rect(val, &rect)) {
                fprintf(stderr, "rust-lwpe-web: invalid --rect '%s' (expected X,Y,WxH, X,Y 0..=%d, W,H 1..=%d)\n", val, MAX_RECT_POS, MAX_WINDOW_SIZE);
                return 2;
            }
            rect_mode = 1;
        } else if (strcmp(argv[i], "--script") == 0 && i + 1 < argc) {
            extra_js = argv[++i];
        } else if (strcmp(argv[i], "--props") == 0 && i + 1 < argc) {
            props_path = argv[++i];
        } else if (strcmp(argv[i], "--dir") == 0 && i + 3 < argc) {
            if (!dirs) dirs = g_ptr_array_new();
            Dir *d = g_new0(Dir, 1);
            d->key = argv[++i];
            g_ptr_array_add(dirs, d);
            d->path = argv[++i];
            d->exts = g_strsplit(argv[++i], ",", -1);
            d->monitors = g_ptr_array_new();
        } else {
            html_path = argv[i];
        }
    }
    if (window_mode && rect_mode) {
        fprintf(stderr, "rust-lwpe-web: --rect cannot be combined with --window\n");
        return 2;
    }
    if (!html_path) return 2;

    if (props_path) {
        g_file_get_contents(props_path, &props_json, NULL, NULL);
    }

    g_setenv("GDK_BACKEND", "wayland", TRUE);
    g_unsetenv("DISPLAY");
    gtk_init(&argc, &argv);

    GtkWidget *win = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    if (window_mode) {
        gtk_window_set_title(GTK_WINDOW(win), "rust-lwpe");
        gtk_window_set_decorated(GTK_WINDOW(win), TRUE);
        gtk_window_set_resizable(GTK_WINDOW(win), TRUE);
        gtk_window_set_default_size(GTK_WINDOW(win), win_w, win_h);
        g_signal_connect(win, "destroy", G_CALLBACK(gtk_main_quit), NULL);
    } else {
        gtk_layer_init_for_window(GTK_WINDOW(win));
        gtk_layer_set_layer(GTK_WINDOW(win), layer);
        gtk_layer_set_exclusive_zone(GTK_WINDOW(win), -1);
        gtk_layer_set_keyboard_mode(GTK_WINDOW(win), GTK_LAYER_SHELL_KEYBOARD_MODE_NONE);
        gtk_layer_set_namespace(GTK_WINDOW(win), "rust-lwpe-web");
        for (int e = 0; e < 4; e++) gtk_layer_set_anchor(GTK_WINDOW(win), e, !rect_mode || e == GTK_LAYER_SHELL_EDGE_LEFT || e == GTK_LAYER_SHELL_EDGE_TOP);
        if (rect_mode) {
            gtk_layer_set_margin(GTK_WINDOW(win), GTK_LAYER_SHELL_EDGE_LEFT, rect.x);
            gtk_layer_set_margin(GTK_WINDOW(win), GTK_LAYER_SHELL_EDGE_TOP, rect.y);
            gtk_window_set_resizable(GTK_WINDOW(win), FALSE);
            gtk_window_set_default_size(GTK_WINDOW(win), rect.width, rect.height);
            gtk_widget_set_size_request(win, rect.width, rect.height);
        }
        if (!select_output(GTK_WINDOW(win), output) && rect_mode) {
            fprintf(stderr, "rust-lwpe-web: output '%s' not found\n", output);
            return 1;
        }
    }

    WebKitUserContentManager *ucm = webkit_user_content_manager_new();
    WebKitUserScript *script = webkit_user_script_new(
        PRELUDE, WEBKIT_USER_CONTENT_INJECT_TOP_FRAME, WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START, NULL, NULL);
    webkit_user_content_manager_add_script(ucm, script);
    webkit_user_script_unref(script);
    if (extra_js) {
        script = webkit_user_script_new(
            extra_js, WEBKIT_USER_CONTENT_INJECT_ALL_FRAMES, WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START, NULL, NULL);
        webkit_user_content_manager_add_script(ucm, script);
        webkit_user_script_unref(script);
    }

    WebKitWebsitePolicies *policies = webkit_website_policies_new_with_policies("autoplay", WEBKIT_AUTOPLAY_ALLOW, NULL);
    WebKitWebView *wv = WEBKIT_WEB_VIEW(g_object_new(WEBKIT_TYPE_WEB_VIEW, "user-content-manager", ucm, "website-policies", policies, NULL));
    g_unix_fd_add(0, G_IO_IN | G_IO_HUP, on_stdin, wv);
    WebKitSettings *st = webkit_web_view_get_settings(wv);
    webkit_settings_set_allow_file_access_from_file_urls(st, TRUE);
    webkit_settings_set_allow_universal_access_from_file_urls(st, TRUE);
    webkit_settings_set_enable_webgl(st, TRUE);
    webkit_settings_set_enable_webaudio(st, TRUE);
    webkit_settings_set_media_playback_requires_user_gesture(st, FALSE);
    const GdkRGBA black = {0, 0, 0, 1};
    webkit_web_view_set_background_color(wv, &black);

    gtk_container_add(GTK_CONTAINER(win), GTK_WIDGET(wv));
    gtk_widget_show_all(win);

    gchar *uri = g_filename_to_uri(html_path, NULL, NULL);
    if (!uri) return 1;
    for (guint i = 0; dirs && i < dirs->len; i++) ((Dir *)g_ptr_array_index(dirs, i))->wv = wv;
    if (props_json || dirs) {
        g_signal_connect(wv, "load-changed", G_CALLBACK(on_load_changed), NULL);
    }
    webkit_web_view_load_uri(wv, uri);
    g_free(uri);

    gtk_main();
    return 0;
}
