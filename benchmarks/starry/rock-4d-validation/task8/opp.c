#define _POSIX_C_SOURCE 200809L
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdint.h>
#include <string.h>
#include <sys/ioctl.h>
#include <time.h>
#include <unistd.h>
struct action { uint32_t flag; uint32_t value; };
#define ACTION _IOWR('d',0x40,struct action)
static int command(int fd,unsigned flag,unsigned value) {
    struct action a={flag,value};
    if (ioctl(fd,ACTION,&a)<0) return -errno;
    return (int)a.value;
}
int main(int argc,char **argv) {
    int fd=open("/dev/dri/card1",O_RDWR);
    if(fd<0){perror("card1");return 1;}
    const char *op=argc==2?argv[1]:"get";
    int f=command(fd,2,0),v=command(fd,4,0),ret=0,rc=0;
    if(!strcmp(op,"invalid"))ret=command(fd,3,750000000);
    else if(!strcmp(op,"start"))ret=command(fd,3,800000000);
    else if(strcmp(op,"get"))return 2;
    int ff=command(fd,2,0),vv=command(fd,4,0);
    struct timespec ts={0};
    clock_gettime(CLOCK_MONOTONIC,&ts);
    printf("OPP t=%ld.%09ld op=%s before=%d,%d ret=%d after=%d,%d\n",ts.tv_sec,ts.tv_nsec,op,f,v,ret,ff,vv);
    if(!strcmp(op,"invalid"))rc=(ret!=-EINVAL || f!=ff || v!=vv);
    else rc=(ret<0);
    if(!((ff==700000000 && vv==775000)||(ff==800000000 && vv==800000)))rc=1;
    close(fd);
    return rc;
}
