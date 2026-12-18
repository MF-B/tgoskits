#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>
static int failed;
#define VERIFY(c) do {errno=0; if (!(c)) {printf("FAIL %s errno=%d\n",#c,errno); failed++;} else printf("PASS %s\n",#c);} while (0)
static void transport(void) {
    int l=socket(AF_INET,SOCK_STREAM,0), c=socket(AF_INET,SOCK_STREAM,0);
    struct sockaddr_in a={.sin_family=AF_INET,.sin_addr.s_addr=htonl(INADDR_LOOPBACK)};
    socklen_t len=sizeof(a);
    if (bind(l,(struct sockaddr*)&a,len)||listen(l,1)||getsockname(l,(struct sockaddr*)&a,&len)) {perror("setup");exit(1);}
    struct linger z={1,0};
    VERIFY(setsockopt(l,SOL_SOCKET,SO_LINGER,&z,sizeof(z))==0);
    int val=-1;
    len=sizeof(val);
    VERIFY(getsockopt(l,SOL_SOCKET,SO_LINGER,&val,&len)==0 && val==1 && len==4);
    VERIFY(connect(c,(struct sockaddr*)&a,sizeof(a))==0);
    int s=accept4(l,NULL,NULL,SOCK_CLOEXEC);
    len=sizeof(z);z.l_onoff=0;
    VERIFY(getsockopt(s,SOL_SOCKET,SO_LINGER,&z,&len)==0 && z.l_onoff==1 && z.l_linger==0);
    close(s);
    struct pollfd p={.fd=c,.events=POLLIN};VERIFY(poll(&p,1,3000)==1);
    len=4;val=0;
    VERIFY(getsockopt(c,SOL_SOCKET,SO_ERROR,&val,&len)==0 && val==ECONNRESET);
    VERIFY(getsockopt(c,SOL_SOCKET,SO_ERROR,&val,&len)==0 && val==0);
    char b;
    VERIFY(recv(c,&b,1,MSG_DONTWAIT)==0);
    close(c);close(l);
}
int main(void) {
    transport();
    printf("EXTRA_ABI_FAILURES=%d\n",failed);
    return failed!=0;
}
