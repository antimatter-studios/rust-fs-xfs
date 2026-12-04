/*
 * no_flush.c: an LD_PRELOAD library whose flush calls do nothing.
 *
 * For the fs.xfs runs that tests/cli_import_kernel.rs SIGKILLs, and the runs
 * that time them. A SIGKILL keeps the page cache, and the guest reads the
 * image through it, so a flush there tests nothing and only writes the
 * runner's disk. The CLI still makes every call, at the same points.
 *
 * Built by that test with the C compiler cargo already links with, and its
 * path passed in LD_PRELOAD: no package, no download. Declared here without
 * headers, so no header's prototype can disagree with these.
 */
int fsync(int fd) { (void)fd; return 0; }
int fdatasync(int fd) { (void)fd; return 0; }
int syncfs(int fd) { (void)fd; return 0; }
void sync(void) {}
int msync(void *addr, unsigned long len, int flags) { (void)addr; (void)len; (void)flags; return 0; }
int sync_file_range(int fd, long long offset, long long nbytes, unsigned int flags)
{
    (void)fd; (void)offset; (void)nbytes; (void)flags;
    return 0;
}
