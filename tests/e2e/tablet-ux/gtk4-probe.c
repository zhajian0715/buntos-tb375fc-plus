/*
 * SPDX-FileCopyrightText: 2026 buntOS contributors
 * SPDX-License-Identifier: GPL-3.0-or-later
 */
#include <gtk/gtk.h>
#include <stdio.h>
#include <stdlib.h>

static const char *COORDS_PATH = "/tmp/ux_coords.json";
static const char *STATE_PATH = "/tmp/ux_state.json";

static GtkWidget *g_win = NULL;
static GtkWidget *g_entry = NULL;
static GtkWidget *g_hover_btn = NULL;
static GtkWidget *g_menu_btn = NULL;
static GtkWidget *g_scale = NULL;
static GtkWidget *g_hscroll = NULL;
static GtkWidget *g_cbs[3] = {NULL, NULL, NULL};
static GtkWidget *g_blank = NULL;

static int g_hovers = 0;
static int g_unintended_clicks = 0;
static int g_cb_state[3] = {0, 0, 0};
static unsigned int g_cb1_toggles = 0;
static guint32 g_touch_up = 0;
static guint32 g_mouse_down = 0;
static unsigned int g_pointer_presses = 0;
static unsigned int g_pointer_releases = 0;
static guint g_pointer_button = 0;
static double g_scale_val = 10.0;
static double g_hscroll_val = 0.0;
static int g_popover_open = 0;

static void flush_state(void) {
    char tmp[128];
    snprintf(tmp, sizeof(tmp), "%s.tmp", STATE_PATH);
    FILE *fp = fopen(tmp, "w");
    if (!fp) return;
    int ww = g_win ? gtk_widget_get_width(g_win) : 0;
    int wh = g_win ? gtk_widget_get_height(g_win) : 0;
    GtkWidget *focus = g_win ? gtk_window_get_focus(GTK_WINDOW(g_win)) : NULL;
    gboolean entry_focus = g_entry && focus &&
        (focus == g_entry || gtk_widget_is_ancestor(focus, g_entry));
    int entry_len = g_entry ? gtk_entry_get_text_length(GTK_ENTRY(g_entry)) : 0;
    fprintf(fp,
        "{\"hovers\":%d,\"unintended_clicks\":%d,\"cbs\":[%s,%s,%s],"
        "\"cb1_toggles\":%u,\"touch_up\":%u,\"mouse_down\":%u,"
        "\"pointer_presses\":%u,\"pointer_releases\":%u,\"pointer_button\":%u,"
        "\"scale\":%.2f,\"hscroll\":%.2f,\"popover_open\":%s,"
        "\"entry_focus\":%s,\"entry_len\":%d,\"win_w\":%d,\"win_h\":%d}\n",
        g_hovers, g_unintended_clicks,
        g_cb_state[0] ? "true" : "false",
        g_cb_state[1] ? "true" : "false",
        g_cb_state[2] ? "true" : "false",
        g_cb1_toggles, g_touch_up, g_mouse_down,
        g_pointer_presses, g_pointer_releases, g_pointer_button,
        g_scale_val, g_hscroll_val,
        g_popover_open ? "true" : "false",
        entry_focus ? "true" : "false", entry_len,
        ww, wh);
    fclose(fp);
    rename(tmp, STATE_PATH);
}

static void write_bound(FILE *fp, const char *name, GtkWidget *w, int *first) {
    graphene_rect_t b;
    if (!w || !gtk_widget_compute_bounds(w, g_win, &b)) return;
    if (!*first) fprintf(fp, ",");
    *first = 0;
    fprintf(fp,
        "\"%s\":{\"x\":%.1f,\"y\":%.1f,\"w\":%.1f,\"h\":%.1f,\"cx\":%.1f,\"cy\":%.1f}",
        name, b.origin.x, b.origin.y, b.size.width, b.size.height,
        b.origin.x + b.size.width * 0.5f, b.origin.y + b.size.height * 0.5f);
}

static gboolean dump_coords(gpointer _data) {
    (void)_data;
    if (!g_win || gtk_widget_get_width(g_win) <= 0) return G_SOURCE_CONTINUE;
    char tmp[128];
    snprintf(tmp, sizeof(tmp), "%s.tmp", COORDS_PATH);
    FILE *fp = fopen(tmp, "w");
    if (!fp) return G_SOURCE_CONTINUE;
    fprintf(fp, "{\"win_w\":%d,\"win_h\":%d,",
        gtk_widget_get_width(g_win), gtk_widget_get_height(g_win));
    int first = 1;
    write_bound(fp, "entry", g_entry, &first);
    write_bound(fp, "hover_btn", g_hover_btn, &first);
    write_bound(fp, "menu_btn", g_menu_btn, &first);
    write_bound(fp, "scale", g_scale, &first);
    write_bound(fp, "hscroll", g_hscroll, &first);
    write_bound(fp, "cb1", g_cbs[0], &first);
    write_bound(fp, "cb2", g_cbs[1], &first);
    write_bound(fp, "cb3", g_cbs[2], &first);
    write_bound(fp, "blank", g_blank, &first);
    fprintf(fp, "}\n");
    fclose(fp);
    rename(tmp, COORDS_PATH);
    flush_state();
    return G_SOURCE_CONTINUE;
}

static void on_enter(GtkEventControllerMotion *ctrl, double x, double y, gpointer d) {
    (void)ctrl; (void)x; (void)y; (void)d;
    g_hovers++;
    flush_state();
}

static void on_hover_clicked(GtkButton *btn, gpointer d) {
    (void)btn; (void)d;
    g_unintended_clicks++;
    flush_state();
}

static gboolean on_input_event(GtkEventControllerLegacy *controller, GdkEvent *event, gpointer data) {
    (void)controller;
    (void)data;
    switch (gdk_event_get_event_type(event)) {
    case GDK_TOUCH_END:
        g_touch_up = gdk_event_get_time(event);
        break;
    case GDK_BUTTON_PRESS:
        if (!gdk_event_get_pointer_emulated(event) &&
            gdk_device_get_source(gdk_event_get_device(event)) == GDK_SOURCE_MOUSE) {
            g_mouse_down = gdk_event_get_time(event);
            g_pointer_presses++;
            g_pointer_button = gdk_button_event_get_button(event);
        }
        break;
    case GDK_BUTTON_RELEASE:
        if (!gdk_event_get_pointer_emulated(event) &&
            gdk_device_get_source(gdk_event_get_device(event)) == GDK_SOURCE_MOUSE) {
            g_pointer_releases++;
        }
        break;
    default:
        break;
    }
    return GDK_EVENT_PROPAGATE;
}

static void on_pop_show(GtkWidget *w, gpointer d) {
    (void)w; (void)d;
    g_popover_open = 1;
    flush_state();
}

static void on_pop_closed(GtkPopover *p, gpointer d) {
    (void)p; (void)d;
    g_popover_open = 0;
    flush_state();
}

static void on_scale_changed(GtkRange *r, gpointer d) {
    (void)d;
    g_scale_val = gtk_range_get_value(r);
    flush_state();
}

static void on_hscroll_changed(GtkAdjustment *a, gpointer d) {
    (void)d;
    g_hscroll_val = gtk_adjustment_get_value(a);
    flush_state();
}

static void on_cb_toggled(GtkCheckButton *cb, gpointer d) {
    int idx = GPOINTER_TO_INT(d);
    g_cb_state[idx] = gtk_check_button_get_active(cb) ? 1 : 0;
    if (idx == 0) g_cb1_toggles++;
    flush_state();
}

static void on_activate(GtkApplication *app, gpointer d) {
    (void)d;
    GtkCssProvider *css = gtk_css_provider_new();
    gtk_css_provider_load_from_string(css,
        "window { background-color: #f6f7f9; color: #1c1e21; }"
        "entry { font-size: 16px; min-height: 44px; background: #ffffff; border: 1px solid #b8bec8; border-radius: 8px; padding: 4px 10px; }"
        "button.hover-probe { font-size: 15px; background: #e8edf5; border: 1px solid #9aa8bd; border-radius: 8px; }"
        "button.hover-probe:hover { background: #cfe0ff; }"
        "checkbutton { font-size: 16px; }"
        ".hscroll-strip { background: linear-gradient(90deg, #dbeafe 0%, #dcfce7 50%, #fef3c7 100%); }"
    );
    gtk_style_context_add_provider_for_display(
        gdk_display_get_default(), GTK_STYLE_PROVIDER(css), GTK_STYLE_PROVIDER_PRIORITY_APPLICATION);

    g_win = gtk_application_window_new(app);
    gtk_window_set_title(GTK_WINDOW(g_win), "UX Probe");
    gtk_window_set_default_size(GTK_WINDOW(g_win), 1280, 800);

    GtkWidget *root = gtk_fixed_new();
    gtk_window_set_child(GTK_WINDOW(g_win), root);

    g_entry = gtk_entry_new();
    gtk_entry_set_placeholder_text(GTK_ENTRY(g_entry), "Text Input Field");
    gtk_widget_set_size_request(g_entry, 560, 44);
    gtk_fixed_put(GTK_FIXED(root), g_entry, 80, 72);

    g_hover_btn = gtk_button_new_with_label("Hover Probe (Do Not Click)");
    gtk_widget_add_css_class(g_hover_btn, "hover-probe");
    gtk_widget_set_size_request(g_hover_btn, 260, 50);
    GtkEventController *motion = gtk_event_controller_motion_new();
    g_signal_connect(motion, "enter", G_CALLBACK(on_enter), NULL);
    gtk_widget_add_controller(g_hover_btn, motion);
    g_signal_connect(g_hover_btn, "clicked", G_CALLBACK(on_hover_clicked), NULL);
    gtk_fixed_put(GTK_FIXED(root), g_hover_btn, 80, 146);

    GtkWidget *pop = gtk_popover_new();
    GtkWidget *pop_lbl = gtk_label_new("Popover Menu Content");
    gtk_widget_set_margin_top(pop_lbl, 16);
    gtk_widget_set_margin_bottom(pop_lbl, 16);
    gtk_widget_set_margin_start(pop_lbl, 20);
    gtk_widget_set_margin_end(pop_lbl, 20);
    gtk_popover_set_child(GTK_POPOVER(pop), pop_lbl);
    g_signal_connect(pop, "show", G_CALLBACK(on_pop_show), NULL);
    g_signal_connect(pop, "closed", G_CALLBACK(on_pop_closed), NULL);
    g_menu_btn = gtk_menu_button_new();
    gtk_menu_button_set_label(GTK_MENU_BUTTON(g_menu_btn), "Open Popover Menu");
    gtk_menu_button_set_popover(GTK_MENU_BUTTON(g_menu_btn), pop);
    gtk_widget_set_size_request(g_menu_btn, 220, 50);
    gtk_fixed_put(GTK_FIXED(root), g_menu_btn, 370, 146);

    g_scale = gtk_scale_new_with_range(GTK_ORIENTATION_HORIZONTAL, 0.0, 100.0, 1.0);
    gtk_range_set_value(GTK_RANGE(g_scale), 10.0);
    gtk_scale_set_draw_value(GTK_SCALE(g_scale), TRUE);
    gtk_widget_set_size_request(g_scale, 620, 44);
    g_signal_connect(g_scale, "value-changed", G_CALLBACK(on_scale_changed), NULL);
    gtk_fixed_put(GTK_FIXED(root), g_scale, 80, 232);

    g_hscroll = gtk_scrolled_window_new();
    gtk_scrolled_window_set_policy(GTK_SCROLLED_WINDOW(g_hscroll), GTK_POLICY_ALWAYS, GTK_POLICY_NEVER);
    gtk_widget_set_size_request(g_hscroll, 620, 68);
    GtkWidget *strip = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 40);
    gtk_widget_add_css_class(strip, "hscroll-strip");
    gtk_widget_set_size_request(strip, 1600, 48);
    for (int i = 0; i < 10; i++) {
        char buf[32];
        snprintf(buf, sizeof(buf), "Block %d", i);
        GtkWidget *lbl = gtk_label_new(buf);
        gtk_widget_set_size_request(lbl, 120, 40);
        gtk_box_append(GTK_BOX(strip), lbl);
    }
    gtk_scrolled_window_set_child(GTK_SCROLLED_WINDOW(g_hscroll), strip);
    GtkAdjustment *hadj = gtk_scrolled_window_get_hadjustment(GTK_SCROLLED_WINDOW(g_hscroll));
    g_signal_connect(hadj, "value-changed", G_CALLBACK(on_hscroll_changed), NULL);
    gtk_fixed_put(GTK_FIXED(root), g_hscroll, 80, 300);

    for (int i = 0; i < 3; i++) {
        char buf[32];
        snprintf(buf, sizeof(buf), "Checkbox %d", i + 1);
        g_cbs[i] = gtk_check_button_new_with_label(buf);
        if (i == 2) gtk_widget_set_focus_on_click(g_cbs[i], FALSE);
        gtk_widget_set_size_request(g_cbs[i], 240, 40);
        g_signal_connect(g_cbs[i], "toggled", G_CALLBACK(on_cb_toggled), GINT_TO_POINTER(i));
        gtk_fixed_put(GTK_FIXED(root), g_cbs[i], 80, 405 + i * 54);
    }

    g_blank = gtk_label_new("Touch Blank Area");
    gtk_widget_set_size_request(g_blank, 220, 60);
    gtk_fixed_put(GTK_FIXED(root), g_blank, 900, 200);

    GtkEventController *input = gtk_event_controller_legacy_new();
    gtk_event_controller_set_propagation_phase(input, GTK_PHASE_CAPTURE);
    g_signal_connect(input, "event", G_CALLBACK(on_input_event), NULL);
    gtk_widget_add_controller(g_win, input);
    gtk_window_fullscreen(GTK_WINDOW(g_win));
    gtk_window_present(GTK_WINDOW(g_win));
    g_timeout_add(250, dump_coords, NULL);
}

int main(int argc, char **argv) {
    GtkApplication *app = gtk_application_new("io.test.TabletUxProbe", G_APPLICATION_DEFAULT_FLAGS);
    g_signal_connect(app, "activate", G_CALLBACK(on_activate), NULL);
    int rc = g_application_run(G_APPLICATION(app), argc, argv);
    g_object_unref(app);
    return rc;
}
