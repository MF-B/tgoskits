/* ROCK 4D only. Read the USB topology without opening the devices. */
#include <dirent.h>
#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
#include <stdlib.h>


struct address { unsigned bus, dev; };
struct topology { struct address cam, hub, esp; };


static void check(int ok, const char *where) {
    if (!ok) {
        fprintf(stderr, "DUAL_FAIL %s\n", where);
        exit(1);
    }
}

static int present(struct address a) {
    char path[80];
    struct stat st;
    snprintf(path, sizeof path, "/dev/bus/usb/%03u/%03u", a.bus, a.dev);
    if (!stat(path, &st)) return 1;
    check(errno == ENOENT, "stat usbfs");
    return 0;
}

static struct topology scan(void) {
    struct topology result = {0};
    DIR *dir = opendir("/sys/bus/usb/devices");
    check(dir != NULL, "USB sysfs");
    struct dirent *ent;
    while ((ent = readdir(dir))) {
        struct address a;
        char extra, path[96];
        if (sscanf(ent->d_name, "%u-%u%c", &a.bus, &a.dev, &extra) != 2) continue;
        snprintf(path, sizeof path, "/sys/bus/usb/devices/%u-%u/descriptors", a.bus, a.dev);
        FILE *f = fopen(path, "rb");
        if (!f && errno == ENOENT) continue;
        check(f != NULL, "descriptor open");
        unsigned char d[18];
        size_t size = fread(d, 1, sizeof d, f);
        fclose(f);
        check(size == sizeof d && d[0] == sizeof d && d[1] == 1, "descriptor read");
        unsigned vid = d[8] + 256 * d[9], pid = d[10] + 256 * d[11];
        struct address *slot = NULL;
        if (vid == 0x1e45 && pid == 0x8022) slot = &result.cam;
        if (vid == 0x1a40 && pid == 0x0101) slot = &result.hub;
        if (vid == 0x303a && pid == 0x1001) slot = &result.esp;
        if (slot) {
            check(!slot->dev, "duplicate or stale USB device");
            *slot = a;
        }
    }
    closedir(dir);
    return result;
}

static void report(const char *what,struct address a) {
    if (a.dev) {
        printf("FOUND %s /dev/bus/usb/%03u/%03u node=%d\n",what,a.bus,a.dev,present(a));
        check(present(a),"missing usbfs node");
    } else printf("ABSENT %s\n",what);
}
int main(int argc, char **argv) {
    const char *mode=argc==2?argv[1]:"probe";
    struct topology t=scan();
    report("camera 1e45:8022",t.cam);
    report("hub 1a40:0101",t.hub);
    report("esp 303a:1001",t.esp);
    if (t.cam.dev && t.hub.dev)
        printf("PATH_BUS %s (confirm wiring with xHCI log)\n",
               t.cam.bus==t.hub.bus?"same-as-hub":"separate-from-hub");
    if (!strcmp(mode,"probe")) return 0;
    if (!strcmp(mode,"status")) {
        check(t.hub.dev && t.esp.dev && t.hub.bus == t.esp.bus,"expected ESP on hub bus");
        return 0;
    }
    check(t.cam.dev,"no matching camera");
    if (!strcmp(mode,"smoke")) return 0;
    check(t.hub.dev,"no matching hub");
    if (!strcmp(mode,"hub")) {
        check(t.cam.bus==t.hub.bus && !t.esp.dev,"disconnect ESP then attach camera to hub");
        return 0;
    }
    check(t.cam.bus!=t.hub.bus,"expected camera on separate root bus");
    if (!strcmp(mode,"root")) return 0;
    check(!strcmp(mode,"dual") || !strcmp(mode,"still"),"unknown mode");
    check(t.esp.dev && t.hub.bus==t.esp.bus,"expected ESP on hub bus");
    return 0;
}
