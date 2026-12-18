/* Stationary GET_STATUS on an ESP32-C3 CDC data interface. No motor initialization,
 * line-state changes, vendor requests, JTAG traffic or arbitrary writes. */
#include "esp_cdc.h"

static int query_once(int fd, struct endpoints e) {
    long long start=now_ms();

    int wrote=transfer(fd,e.tx,query,sizeof query,start+600);
    if (wrote!=sizeof query) {
        if (wrote<0) perror("bulk out"); else fprintf(stderr,"short write %d\n",wrote);
        return 5;
    }
    puts("GET_STATUS TX aa 55 21 00 21");
    size_t used=0;
    while (used+64<=sizeof response && now_ms()<start+1200) {
        int got=transfer(fd,e.rx,response+used,64,start+1200);
        if (got<0) { perror("bulk in"); break; }
        used+=got;
        const byte *p=status(response,used);
        if (!p) continue;
        int a=(int16_t)(p[5]*256+p[6]), b=(int16_t)(p[7]*256+p[8]);
        printf("STATUS RX");
        for(int i=0;i<12;i++) printf(" %02x",p[i]);
        printf(" xor=OK state=%u rpm0=%d rpm1=%d distActive=%u result=%u start_ms=%lld elapsed_ms=%lld\n",
               p[4],a,b,p[9],p[10],start,now_ms()-start);
        return a || b || p[9] || p[10] || p[4] ? 7 : 0;
    }
    fprintf(stderr,"No valid STATUS, received %zu bytes\n",used);
    return 6;
}

static int sample_status(int fd, int count) {
    struct endpoints e;
    int ret=claim_data(fd,&e);
    if (ret) return ret;
    for (int i=0;i<count;i++) {
        if (i) usleep(250000);
        int rc=query_once(fd,e);
        if (rc) return rc;
    }
    return 0;
}

static int selftest(void) {
    byte frame[]={0xaa,0x55,0x91,7,0,0,0,0,0,0,0,0x96};
    if (status(frame,11) || !status(frame,12)) return 1;
    frame[11]^=1;
    if (status(frame,12)) return 2;
    byte d[]={18,1,0,2,0,0,0,64,0x3a,0x30,1,0x10,0,0,0,0,0,1,
              9,2,64,0,3,1,0,0x80,50,
              9,4,0,0,0,2,2,1,0,
              9,4,1,0,2,10,0,0,0,7,5,1,2,64,0,0,7,5,0x81,2,64,0,0,
              9,4,2,0,2,0xff,0,0,0,7,5,2,2,64,0,0,7,5,0x82,2,64,0,0};
    struct endpoints e;
    if (!endpoints(d,sizeof d,&e)||e.rx!=0x81||e.tx!=1||e.data!=1) return 3;
    for(size_t n=0;n<sizeof d;n++) if(endpoints(d,n,&e)) return 4;
    d[41]=0xff;
    if (endpoints(d,sizeof d,&e)) return 5;
    d[41]=10; d[8]=0;
    if (endpoints(d,sizeof d,&e)) return 6;
    puts("PASS CDC selection, vendor exclusion, truncation, identity, status XOR");
    return 0;
}

int main(int argc, char **argv) {
    setbuf(stdout,NULL);
    if (argc==2 && !strcmp(argv[1],"--selftest")) return selftest();
    if (argc!=2 || (strcmp(argv[1],"--get-status") && strcmp(argv[1],"--sample")) ) {
        fputs("Specify --selftest, --sample or --get-status\n",stderr); return 1;
    }
    char path[PATH_MAX];
    if (lookup(path,sizeof path)!=1) {
        fputs("Need one ESP 303a:1001, nothing sent\n",stderr); return 2;
    }
    int fd=open(path,O_RDWR|O_CLOEXEC);
    if (fd<0) { perror("open"); return 3; }
    int rc=sample_status(fd, !strcmp(argv[1],"--sample") ? 6 : 1);
    if (close(fd) && !rc) { perror("close"); return 8; }
    if (!rc) puts("PASS ESP32 stationary GET_STATUS");
    return rc;
}
