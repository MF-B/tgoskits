#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/mount.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>
static int failed;
#define VERIFY(c) do {errno=0; if (!(c)) {printf("FAIL %s errno=%d\n",#c,errno); failed++;} else printf("PASS %s\n",#c);} while (0)
static int mode(const char *name) { struct stat st; return stat(name,&st)<0?-1:(int)(st.st_mode&07777); }
static void context(int set) {
    int ctx = syscall(SYS_fsopen,"tmpfs",FSOPEN_CLOEXEC);
    VERIFY(ctx>=0);
    if(ctx<0)return;
    if(set) VERIFY(syscall(SYS_fsconfig,ctx,FSCONFIG_SET_STRING,"mode","0751",0)==0);
    VERIFY(syscall(SYS_fsconfig,ctx,FSCONFIG_CMD_CREATE,NULL,NULL,0)==0);
    int fd=syscall(SYS_fsmount,ctx,FSMOUNT_CLOEXEC,0);
    VERIFY(fd>=0);
    if(fd>=0) {
        int rc=syscall(SYS_move_mount,fd,"",AT_FDCWD,"mnt",MOVE_MOUNT_F_EMPTY_PATH);
        close(fd);
        VERIFY(rc==0);
        if(!rc) {printf("fsmount set=%d mode=%o\n",set,mode("mnt"));VERIFY(mode("mnt")== (set?0751:01777));VERIFY(umount2("mnt",0)==0);}
    }
    close(ctx);
}
int main(void) {
    char d[]="/tmp/r4extra.XXXXXX";
    if (!mkdtemp(d)||chdir(d))return 2;
    VERIFY(mkdir("mnt",0700)==0);
    for(int i=0;i<2;i++) {
        int rc=mount("tmpfs","mnt","tmpfs",0,i?"mode=0751,size=1m":NULL);
        VERIFY(rc==0);
        if(!rc){printf("mount set=%d mode=%o\n",i,mode("mnt"));VERIFY(mode("mnt")== (i?0751:01777));VERIFY(umount2("mnt",0)==0);}
    }
    context(0);context(1);
    rmdir("mnt");chdir("/");rmdir(d);
    printf("EXTRA_ABI_FAILURES=%d\n",failed);
    return failed!=0;
}
