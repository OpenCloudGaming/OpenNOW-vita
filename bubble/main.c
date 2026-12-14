// LiveArea bubble forwarder: reads the GeForce NOW app id this bubble was made for and relaunches
// OpenNOW Vita with it, then exits. One prebuilt eboot serves every bubble (see src/bubble.rs).
#include <psp2/appmgr.h>
#include <psp2/io/fcntl.h>
#include <psp2/kernel/processmgr.h>
#include <psp2/kernel/clib.h>

int main(void) {
    char id[64] = {0};
    SceUID fd = sceIoOpen("app0:appid.txt", SCE_O_RDONLY, 0);
    if (fd >= 0) {
        int n = sceIoRead(fd, id, sizeof(id) - 1);
        sceIoClose(fd);
        id[n > 0 ? n : 0] = 0;
    }
    char uri[160];
    sceClibSnprintf(uri, sizeof(uri), "psgm:play?titleid=OPENNOWV0&param=%s", id);
    sceAppMgrLaunchAppByUri(0xFFFFF, uri);
    sceKernelExitProcess(0);
    return 0;
}
