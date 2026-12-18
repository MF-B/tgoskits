/* Test policy boundaries on an idle, qualified ROCK 4D after enabling the governor.
 * Only request the presently selected voltage and frequency, never a new value. */
#define main opp_program
#include "opp.c"
#undef main
int main(void) {
    int fd = open("/dev/dri/card1", O_RDWR);
    if (fd < 0) { perror("open"); return 1; }
    int hz = command(fd,2,0), uv = command(fd,4,0);
    if (hz != 700000000 || uv != 775000) return 2;
    int volt = command(fd,5,uv);
    printf("guard volt ret=%d readback=%d,%d\n",volt,command(fd,2,0),command(fd,4,0));
    if (setuid(65534) != 0 || geteuid() != 65534) { perror("setuid"); return 3; }
    int freq = command(fd,3,hz);
    int f2=command(fd,2,0),v2=command(fd,4,0);
    printf("guard uid=%d freq ret=%d readback=%d,%d\n",(int)geteuid(),freq,f2,v2);
    close(fd);
    return !(volt==-EOPNOTSUPP && freq==-EPERM && f2==hz && v2==uv);
}
