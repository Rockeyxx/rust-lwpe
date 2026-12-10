/* Optional standalone WebKitGTK + gtk-layer-shell helper for `type = "web"` wallpapers.
 * Never linked into the core rust-lwpe binary; spawned only while playing a web wallpaper.
 */
#include <gtk/gtk.h>
#include <gtk-layer-shell/gtk-layer-shell.h>
#include <webkit2/webkit2.h>
#include <glib-unix.h>
#include <string.h>
#include <unistd.h>

static gboolean on_stdin(gint fd, GIOCondition cond, gpointer wv) {
    char c;
    if (read(fd, &c, 1) != 1) return G_SOURCE_REMOVE;
    webkit_web_view_set_is_muted(WEBKIT_WEB_VIEW(wv), c == '1');
    return G_SOURCE_CONTINUE;
}

static void select_output(GtkWindow *win, const char *name) {
    if (!name || !name[0]) return;
    GdkDisplay *dpy = gdk_display_get_default();
    GdkScreen *scr = gdk_screen_get_default();
    if (!dpy || !scr) return;
    int n = gdk_display_get_n_monitors(dpy);
    for (int i = 0; i < n; i++) {
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wdeprecated-declarations"
        gchar *plug = gdk_screen_get_monitor_plug_name(scr, i);
#pragma GCC diagnostic pop
        if (plug && strcmp(plug, name) == 0) {
            gtk_layer_set_monitor(win, gdk_display_get_monitor(dpy, i));
            g_free(plug);
            return;
        }
        g_free(plug);
    }
}

static const char *PRELUDE =
    "if (!window.wallpaperRegisterAudioListener) { window.wallpaperRegisterAudioListener = function() {}; }\n"
    "if (!window.wallpaperRegisterMediaStatusListener) { window.wallpaperRegisterMediaStatusListener = function() {}; }\n"
    "if (!window.wallpaperRegisterMediaPlaybackListener) { window.wallpaperRegisterMediaPlaybackListener = function() {}; }\n"
    "if (!window.wallpaperRegisterMediaThumbnailListener) { window.wallpaperRegisterMediaThumbnailListener = function() {}; }\n"
    "if (!window.wallpaperRegisterMediaPropertiesListener) { window.wallpaperRegisterMediaPropertiesListener = function() {}; }\n"
    "if (!window.wallpaperRegisterMediaTimelineListener) { window.wallpaperRegisterMediaTimelineListener = function() {}; }\n";

static void on_load_changed(WebKitWebView *wv, WebKitLoadEvent ev, gpointer user_data) {
    if (ev != WEBKIT_LOAD_FINISHED) return;
    const char *props_json = (const char *)user_data;
    if (!props_json || !props_json[0]) return;
    gchar *js = g_strdup_printf(
        "(function(raw){ try { if (window.wallpaperPropertyListener && window.wallpaperPropertyListener.applyUserProperties) {"
        " var out={}; for (var k in raw) { out[k] = { value: raw[k] }; }"
        " window.wallpaperPropertyListener.applyUserProperties(out); } } catch(e){} })(%s);",
        props_json);
    webkit_web_view_evaluate_javascript(wv, js, -1, NULL, NULL, NULL, NULL, NULL);
    g_free(js);
}

int main(int argc, char **argv) {
    const char *output = NULL;
    const char *html_path = NULL;
    const char *props_path = NULL;
    const char *extra_js = NULL;
    GtkLayerShellLayer layer = GTK_LAYER_SHELL_LAYER_BACKGROUND;
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--output") == 0 && i + 1 < argc) {
            output = argv[++i];
        } else if (strcmp(argv[i], "--layer") == 0 && i + 1 < argc) {
            const char *lvl = argv[++i];
            if (strcmp(lvl, "bottom") == 0) {
                layer = GTK_LAYER_SHELL_LAYER_BOTTOM;
            } else if (strcmp(lvl, "background") == 0) {
                layer = GTK_LAYER_SHELL_LAYER_BACKGROUND;
            }
        } else if (strcmp(argv[i], "--script") == 0 && i + 1 < argc) {
            extra_js = argv[++i];
        } else if (strcmp(argv[i], "--props") == 0 && i + 1 < argc) {
            props_path = argv[++i];
        } else {
            html_path = argv[i];
        }
    }
    if (!html_path) return 2;

    gchar *props_json = NULL;
    if (props_path) {
        g_file_get_contents(props_path, &props_json, NULL, NULL);
    }

    g_setenv("GDK_BACKEND", "wayland", TRUE);
    g_unsetenv("DISPLAY");
    gtk_init(&argc, &argv);

    GtkWidget *win = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_layer_init_for_window(GTK_WINDOW(win));
    gtk_layer_set_layer(GTK_WINDOW(win), layer);
    gtk_layer_set_exclusive_zone(GTK_WINDOW(win), -1);
    gtk_layer_set_keyboard_mode(GTK_WINDOW(win), GTK_LAYER_SHELL_KEYBOARD_MODE_NONE);
    gtk_layer_set_namespace(GTK_WINDOW(win), "rust-lwpe-web");
    for (int e = 0; e < 4; e++) gtk_layer_set_anchor(GTK_WINDOW(win), e, TRUE);
    select_output(GTK_WINDOW(win), output);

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
    if (props_json) {
        g_signal_connect(wv, "load-changed", G_CALLBACK(on_load_changed), props_json);
    }
    webkit_web_view_load_uri(wv, uri);
    g_free(uri);

    gtk_main();
    return 0;
}
