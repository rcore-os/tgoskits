// Check the live compositor and GTK loaders without reading desktop pixels.
#include <stdio.h>
#include <string.h>

// The Ubuntu runtime SDK has GTK 3 but omits its development headers.
typedef struct _GtkIconTheme GtkIconTheme;
typedef struct _GdkPixbuf GdkPixbuf;
typedef struct _GdkScreen GdkScreen;
typedef struct _GError GError;
extern int gtk_init_check(int *, char ***);
extern GdkScreen *gdk_screen_get_default(void);
extern int gdk_screen_is_composited(GdkScreen *);
extern GtkIconTheme *gtk_icon_theme_get_default(void);
extern GdkPixbuf *gtk_icon_theme_load_icon(GtkIconTheme *, const char *, int,
                                           unsigned int, GError **);
extern void g_object_unref(void *);

int main(void)
{
    if (!gtk_init_check(NULL, NULL))
        return 1;
    GdkScreen *screen = gdk_screen_get_default();
    if (!screen || !gdk_screen_is_composited(screen)) {
        fputs("Xfce compositor not running\n", stderr);
        return 1;
    }
    puts("Xfce compositor active");
    GtkIconTheme *theme = gtk_icon_theme_get_default();
    if (!theme)
        return 1;
    unsigned int count = 0;
    char name[256];
    while (fgets(name, sizeof(name), stdin)) {
        char *end = strchr(name, '\n');
        if (!end || end == name)
            return 1;
        *end = '\0';
        int desktop = !strcmp(name, "user-home") || !strcmp(name, "drive-harddisk");
        int size = desktop ? 48 : 32;
        GdkPixbuf *icon = gtk_icon_theme_load_icon(theme, name, size, 0, NULL);
        if (!icon) {
            fprintf(stderr, "Cannot load Xfce icon %s\n", name);
            return 1;
        }
        g_object_unref(icon);
        ++count;
    }
    if (ferror(stdin) || !count)
        return 1;
    printf("Xfce icons loaded: %u\n", count);
    return 0;
}
