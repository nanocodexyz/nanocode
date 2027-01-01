use super::*;
pub type blksize_t = c_int;
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct stat {
    pub st_dev: dev_t,
    pub st_ino: ino_t,
    pub st_mode: mode_t,
    pub st_nlink: nlink_t,
    pub st_uid: uid_t,
    pub st_gid: gid_t,
    pub st_rdev: dev_t,
    pub(super) __pad0: Padding<c_ulong>,
    pub st_size: off_t,
    pub st_blksize: blksize_t,
    pub(super) __pad1: Padding<c_int>,
    pub st_blocks: blkcnt_t,
    pub st_atime: time_t,
    pub st_atime_nsec: c_long,
    pub st_mtime: time_t,
    pub st_mtime_nsec: c_long,
    pub st_ctime: time_t,
    pub st_ctime_nsec: c_long,
    pub(super) __unused: Padding<[c_uint; 2]>,
}
pub const O_LARGEFILE: c_int = 0x20000;
