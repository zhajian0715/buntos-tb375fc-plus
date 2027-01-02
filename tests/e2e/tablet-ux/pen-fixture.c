/* SPDX-FileCopyrightText: 2026 buntOS contributors
 * SPDX-License-Identifier: GPL-3.0-or-later
 */
#define _POSIX_C_SOURCE 200809L
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/uinput.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

enum { ABS_MAX_POS = 32767, HOVER_DISTANCE = 16, TIP_PRESSURE = 1600 };

static int device;

static void fail(const char *what)
{
    perror(what);
    exit(EXIT_FAILURE);
}

static void control(unsigned long request, int value)
{
    if (ioctl(device, request, value) < 0)
        fail("uinput control");
}

static void absolute_axis(unsigned short code, int initial, int maximum, int resolution)
{
    struct uinput_abs_setup axis = {
        .code = code,
        .absinfo = {.value = initial, .maximum = maximum, .resolution = resolution},
    };
    control(UI_SET_ABSBIT, code);
    if (ioctl(device, UI_ABS_SETUP, &axis) < 0)
        fail("uinput axis");
}

static void emit(unsigned short type, unsigned short code, int value)
{
    struct input_event event = {.type = type, .code = code, .value = value};
    if (write(device, &event, sizeof(event)) != (ssize_t)sizeof(event))
        fail("uinput event");
}

static void frame(void)
{
    emit(EV_SYN, SYN_REPORT, 0);
}

static void pause_ms(long ms)
{
    struct timespec duration = {.tv_sec = ms / 1000, .tv_nsec = (ms % 1000) * 1000000};
    while (nanosleep(&duration, &duration) < 0) {
        if (errno != EINTR)
            fail("nanosleep");
    }
}

static void print_event_node(void)
{
    char sysname[64];
    if (ioctl(device, UI_GET_SYSNAME(sizeof(sysname)), sysname) < 0)
        fail("uinput sysname");

    char directory[128];
    snprintf(directory, sizeof(directory), "/sys/class/input/%s", sysname);
    for (int attempt = 0; attempt < 100; attempt++) {
        DIR *entries = opendir(directory);
        if (entries) {
            struct dirent *entry;
            while ((entry = readdir(entries))) {
                const char *name = entry->d_name;
                if (strncmp(name, "event", 5) == 0 && name[5] != '\0') {
                    printf("DEVICE /dev/input/%s\n", name);
                    closedir(entries);
                    return;
                }
            }
            closedir(entries);
        }
        pause_ms(20);
    }
    fprintf(stderr, "No evdev node for %s\n", sysname);
    exit(EXIT_FAILURE);
}

static void create_pen(void)
{
    device = open("/dev/uinput", O_WRONLY | O_CLOEXEC);
    if (device < 0)
        fail("/dev/uinput");

    control(UI_SET_PROPBIT, INPUT_PROP_DIRECT);
    control(UI_SET_EVBIT, EV_KEY);
    control(UI_SET_KEYBIT, BTN_TOOL_PEN);
    control(UI_SET_KEYBIT, BTN_TOUCH);
    control(UI_SET_KEYBIT, BTN_STYLUS);
    control(UI_SET_KEYBIT, BTN_STYLUS2);
    control(UI_SET_EVBIT, EV_ABS);
    absolute_axis(ABS_X, 0, ABS_MAX_POS, 100);
    absolute_axis(ABS_Y, 0, ABS_MAX_POS, 100);
    absolute_axis(ABS_PRESSURE, 0, 4095, 0);
    absolute_axis(ABS_DISTANCE, HOVER_DISTANCE, 255, 0);

    struct uinput_setup setup = {
        .name = "buntOS VM pen fixture",
        .id = {.bustype = BUS_USB, .vendor = 0x1d6b, .product = 0xff00, .version = 1},
    };
    if (ioctl(device, UI_DEV_SETUP, &setup) < 0)
        fail("uinput device setup");
    control(UI_DEV_CREATE, 0);
    print_event_node();
}

static bool position_command(const char *command, int *x, int *y)
{
    char extra;
    int parsed;
    if (strncmp(command, "in ", 3) == 0)
        parsed = sscanf(command + 3, "%d %d %c", x, y, &extra);
    else if (strncmp(command, "move ", 5) == 0)
        parsed = sscanf(command + 5, "%d %d %c", x, y, &extra);
    else
        return false;

    if (parsed != 2 || *x < 0 || *x > ABS_MAX_POS || *y < 0 || *y > ABS_MAX_POS) {
        fprintf(stderr, "Expected X and Y in 0..%d: %s\n", ABS_MAX_POS, command);
        exit(EXIT_FAILURE);
    }
    return true;
}

static void send_position(int x, int y)
{
    emit(EV_ABS, ABS_X, x);
    emit(EV_ABS, ABS_Y, y);
}

static void send_tip(bool down)
{
    emit(EV_KEY, BTN_TOUCH, down);
    emit(EV_ABS, ABS_PRESSURE, down ? TIP_PRESSURE : 0);
    emit(EV_ABS, ABS_DISTANCE, down ? 0 : HOVER_DISTANCE);
}

static void set_side_button(const char *command, bool *held, unsigned short code)
{
    *held = strstr(command, "-down") != NULL;
    emit(EV_KEY, code, *held);
}

int main(void)
{
    setvbuf(stdout, NULL, _IOLBF, 0);
    create_pen();

    bool in_range = false;
    bool tip_down = false;
    bool side1_down = false;
    bool side2_down = false;
    char command[128];
    while (fgets(command, sizeof(command), stdin)) {
        command[strcspn(command, "\r\n")] = '\0';
        if (strcmp(command, "remove") == 0)
            break;

        int x, y;
        if (position_command(command, &x, &y)) {
            if (command[0] == 'i' && !in_range) {
                emit(EV_KEY, BTN_TOOL_PEN, 1);
                in_range = true;
            } else if (!in_range || command[0] == 'i') {
                goto invalid;
            }
            send_position(x, y);
        } else if (!in_range) {
            goto invalid;
        } else if (strcmp(command, "down") == 0 && !tip_down) {
            send_tip(true);
            tip_down = true;
        } else if (strcmp(command, "up") == 0 && tip_down) {
            send_tip(false);
            tip_down = false;
        } else if (strcmp(command, "side1-down") == 0 || strcmp(command, "side1-up") == 0) {
            set_side_button(command, &side1_down, BTN_STYLUS);
        } else if (strcmp(command, "side2-down") == 0 || strcmp(command, "side2-up") == 0) {
            set_side_button(command, &side2_down, BTN_STYLUS2);
        } else if (strcmp(command, "out") == 0 && !tip_down && !side1_down && !side2_down) {
            emit(EV_KEY, BTN_TOOL_PEN, 0);
            in_range = false;
        } else {
            goto invalid;
        }
        frame();
        printf("OK %s\n", command);
        continue;
invalid:
        fprintf(stderr, "Unexpected pen command: %s\n", command);
        return EXIT_FAILURE;
    }
    if (ferror(stdin))
        fail("pen commands");

    control(UI_DEV_DESTROY, 0);
    close(device);
    puts("REMOVED");
    return EXIT_SUCCESS;
}
