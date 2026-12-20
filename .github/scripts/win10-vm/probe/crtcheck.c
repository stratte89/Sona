/*
 * VC++ runtime check of the Windows 10 VM gate.
 *
 * Built with /MD, i.e. against the DLL C runtime, like a default MSVC Rust build: it
 * imports VCRUNTIME140.dll, so it starts only where the VC++ redistributable (or an
 * app-local copy) is installed. On a machine without it the loader refuses to start it
 * with STATUS_DLL_NOT_FOUND (0xC0000135).
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int main(void)
{
    char *text = malloc(32);
    if (text == NULL)
        return 2;
    memcpy(text, "VC++ runtime loaded", 20);
    printf("crtcheck: %s (built with _MSC_VER %d)\n", text, _MSC_VER);
    free(text);
    return 0;
}
