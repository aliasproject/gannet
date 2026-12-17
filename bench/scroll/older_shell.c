/* Lets Hyprland run inside the headless sway, which has version 5 of xdg_wm_base and not the 6
 * Hyprland asks for. Version 6 only adds a window state. Loaded into the sandboxed Hyprland alone. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdarg.h>
#include <stdint.h>
#include <string.h>
struct wl_interface { const char *name; };
typedef void *(*marshal)(void *, uint32_t, const struct wl_interface *, uint32_t, uint32_t, ...);
void *wl_proxy_marshal_flags(void *proxy, uint32_t op, const struct wl_interface *iface, uint32_t version, uint32_t flags, ...) {
    static marshal real;
    if (!real) real = (marshal)dlsym(RTLD_NEXT, "wl_proxy_marshal_flags");
    /* Every argument is an integer or a pointer, so they can be passed on without knowing which. */
    long a[12];
    va_list l;
    va_start(l, flags);
    for (int i = 0; i < 12; i++) a[i] = va_arg(l, long);
    va_end(l);
    if (iface && version == 6 && !strcmp(iface->name, "xdg_wm_base")) version = 5, a[2] = 5;
    return real(proxy, op, iface, version, flags, a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11]);
}
