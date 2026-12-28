#include <CoreFoundation/CoreFoundation.h>
#include <crt_externs.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/param.h>
#include <sys/stat.h>
#include <unistd.h>

static int32_t copy_cpath(
    const uint8_t *path,
    size_t path_len,
    char out_buf[PATH_MAX]
) {
    if (path == NULL || path_len == 0u) {
        return EINVAL;
    }
    if (path_len >= (size_t)PATH_MAX) {
        return ENAMETOOLONG;
    }
    if (memchr(path, '\0', path_len) != NULL) {
        return EINVAL;
    }
    memcpy(out_buf, path, path_len);
    out_buf[path_len] = '\0';
    return 0;
}

uint32_t deslop_darwin_geteuid(void) {
    return (uint32_t)geteuid();
}

int32_t deslop_darwin_chmod_writable(const uint8_t *path, size_t path_len) {
    char cpath[PATH_MAX];
    int32_t copy_err = copy_cpath(path, path_len, cpath);
    if (copy_err != 0) {
        return copy_err;
    }

    struct stat st;
    if (lstat(cpath, &st) != 0) {
        return errno;
    }
    if (S_ISLNK(st.st_mode)) {
        return ELOOP;
    }

    const uint32_t clear_mask = (uint32_t)(UF_IMMUTABLE | UF_APPEND);
    if ((st.st_flags & clear_mask) != 0u) {
        uint32_t cleared = st.st_flags & ~clear_mask;
        (void)lchflags(cpath, cleared);
    }

    mode_t mode = st.st_mode & (mode_t)07777;
    mode_t needed = S_ISDIR(st.st_mode) ? (mode_t)0700 : (mode_t)0200;
    if ((mode & needed) == needed) {
        return 0;
    }

    mode_t next_mode = mode | needed;
    if (fchmodat(AT_FDCWD, cpath, next_mode, AT_SYMLINK_NOFOLLOW) != 0) {
        return errno;
    }
    return 0;
}

int32_t deslop_darwin_make_private_dir_all(const uint8_t *path, size_t path_len) {
    char cpath[PATH_MAX];
    int32_t copy_err = copy_cpath(path, path_len, cpath);
    if (copy_err != 0) {
        return copy_err;
    }

    size_t len = strlen(cpath);
    while (len > 1u && cpath[len - 1u] == '/') {
        cpath[len - 1u] = '\0';
        len -= 1u;
    }
    if (len == 1u && cpath[0] == '/') {
        return 0;
    }

    for (size_t i = 1u; i <= len; i++) {
        if (cpath[i] != '/' && cpath[i] != '\0') {
            continue;
        }
        char saved = cpath[i];
        cpath[i] = '\0';

        struct stat st;
        if (lstat(cpath, &st) == 0) {
            if (S_ISLNK(st.st_mode)) {
                // Allow Darwin system root symlinks on intermediate prefixes (`/var` -> `/private/var`,
                // `/tmp` -> `/private/tmp`), reject symlink on the final target directory.
                if (saved == '\0') {
                    return ELOOP;
                }
            } else if (!S_ISDIR(st.st_mode)) {
                return ENOTDIR;
            }
        } else if (errno == ENOENT) {
            if (mkdir(cpath, (mode_t)0700) != 0) {
                int32_t mk_err = errno;
                if (mk_err != EEXIST) {
                    return mk_err;
                }
            } else {
                (void)fchmodat(AT_FDCWD, cpath, (mode_t)0700, AT_SYMLINK_NOFOLLOW);
            }
        } else {
            return errno;
        }

        cpath[i] = saved;
    }
    return 0;
}

int32_t deslop_darwin_statfs(
    const uint8_t *path,
    size_t path_len,
    uint64_t *out_total,
    uint64_t *out_available,
    uint8_t *out_mnt_buf,
    size_t out_mnt_cap,
    uint64_t *out_mnt_len
) {
    if (out_total != NULL) {
        *out_total = 0u;
    }
    if (out_available != NULL) {
        *out_available = 0u;
    }
    if (out_mnt_len != NULL) {
        *out_mnt_len = 0u;
    }
    if (out_total == NULL || out_available == NULL || out_mnt_len == NULL) {
        return EINVAL;
    }

    char cpath[PATH_MAX];
    int32_t copy_err = copy_cpath(path, path_len, cpath);
    if (copy_err != 0) {
        return copy_err;
    }

    struct statfs sfs;
    if (statfs(cpath, &sfs) != 0) {
        return errno;
    }

    uint64_t bsize = (uint64_t)sfs.f_bsize;
    uint64_t blocks = (uint64_t)sfs.f_blocks;
    uint64_t bavail = (uint64_t)sfs.f_bavail;
    __uint128_t total128 = (__uint128_t)blocks * (__uint128_t)bsize;
    __uint128_t avail128 = (__uint128_t)bavail * (__uint128_t)bsize;
    *out_total = total128 > (__uint128_t)UINT64_MAX ? UINT64_MAX : (uint64_t)total128;
    *out_available = avail128 > (__uint128_t)UINT64_MAX ? UINT64_MAX : (uint64_t)avail128;

    size_t mnt_len = strnlen(sfs.f_mntfromname, sizeof(sfs.f_mntfromname));
    size_t copy_len = mnt_len < out_mnt_cap ? mnt_len : out_mnt_cap;
    if (copy_len > 0u && out_mnt_buf != NULL) {
        memcpy(out_mnt_buf, sfs.f_mntfromname, copy_len);
    }
    *out_mnt_len = (uint64_t)copy_len;
    return 0;
}

int32_t deslop_darwin_apfs_important_available(
    const uint8_t *path,
    size_t path_len,
    uint64_t *out_bytes
) {
    if (out_bytes != NULL) {
        *out_bytes = 0u;
    }
    if (out_bytes == NULL || path == NULL || path_len == 0u || path_len >= (size_t)PATH_MAX) {
        return 0;
    }
    if (memchr(path, '\0', path_len) != NULL) {
        return 0;
    }

    CFURLRef url = CFURLCreateFromFileSystemRepresentation(
        kCFAllocatorDefault,
        path,
        (CFIndex)path_len,
        true
    );
    if (url == NULL) {
        return 0;
    }

    CFTypeRef value = NULL;
    CFErrorRef err = NULL;
    Boolean ok = CFURLCopyResourcePropertyForKey(
        url,
        kCFURLVolumeAvailableCapacityForImportantUsageKey,
        &value,
        &err
    );
    CFRelease(url);
    if (err != NULL) {
        CFRelease(err);
    }
    if (!ok || value == NULL) {
        if (value != NULL) {
            CFRelease(value);
        }
        return 0;
    }

    int64_t capacity = 0;
    Boolean converted = false;
    if (CFGetTypeID(value) == CFNumberGetTypeID()) {
        converted = CFNumberGetValue((CFNumberRef)value, kCFNumberSInt64Type, &capacity);
    }
    CFRelease(value);

    if (!converted || capacity < 0) {
        return 0;
    }
    *out_bytes = (uint64_t)capacity;
    return 1;
}

static pthread_once_t g_env_once = PTHREAD_ONCE_INIT;
static uint8_t *g_env_blob = NULL;
static size_t g_env_blob_len = 0u;

static void init_env_snapshot(void) {
    char ***envp_ptr = _NSGetEnviron();
    if (envp_ptr == NULL || *envp_ptr == NULL) {
        return;
    }
    char **envp = *envp_ptr;
    size_t total = 0u;
    for (size_t i = 0u; envp[i] != NULL; i++) {
        size_t entry_len = strlen(envp[i]);
        if (entry_len > SIZE_MAX - 1u - total) {
            return;
        }
        total += entry_len + 1u;
    }
    if (total == 0u) {
        return;
    }
    uint8_t *blob = (uint8_t *)malloc(total);
    if (blob == NULL) {
        return;
    }
    size_t off = 0u;
    for (size_t i = 0u; envp[i] != NULL; i++) {
        size_t entry_len = strlen(envp[i]);
        memcpy(blob + off, envp[i], entry_len);
        off += entry_len;
        blob[off] = 0u;
        off += 1u;
    }
    g_env_blob = blob;
    g_env_blob_len = total;
}

int32_t deslop_darwin_env_snapshot_copy(
    uint8_t *out_buf,
    size_t out_cap,
    uint64_t *out_len
) {
    if (out_len == NULL) {
        return EINVAL;
    }
    (void)pthread_once(&g_env_once, init_env_snapshot);
    *out_len = (uint64_t)g_env_blob_len;
    if (g_env_blob_len == 0u) {
        return 0;
    }
    if (out_cap < g_env_blob_len) {
        return ERANGE;
    }
    if (out_buf == NULL) {
        return EINVAL;
    }
    memcpy(out_buf, g_env_blob, g_env_blob_len);
    return 0;
}
