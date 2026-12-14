//! The few libgbm calls needed to allocate GPU buffers.
use std::ffi::c_void;
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;

pub const ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
pub const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const USE_RENDERING: u32 = 1 << 2;

extern "C" {
    fn gbm_create_device(fd: i32) -> *mut c_void;
    fn gbm_bo_create_with_modifiers2(dev: *mut c_void, w: u32, h: u32, format: u32, mods: *const u64, count: u32, flags: u32) -> *mut c_void;
    fn gbm_bo_destroy(bo: *mut c_void);
    fn gbm_bo_get_modifier(bo: *mut c_void) -> u64;
    fn gbm_bo_get_plane_count(bo: *mut c_void) -> i32;
    fn gbm_bo_get_fd_for_plane(bo: *mut c_void, plane: i32) -> i32;
    fn gbm_bo_get_stride_for_plane(bo: *mut c_void, plane: i32) -> u32;
    fn gbm_bo_get_offset(bo: *mut c_void, plane: i32) -> u32;
}

pub struct Plane {
    pub fd: OwnedFd,
    pub stride: u32,
    pub offset: u32,
}

/// Lives as long as the daemon, so it is never destroyed.
pub struct Device {
    pub id: u64,
    raw: *mut c_void,
    _file: File,
}

impl Device {
    /// Opens the DRM node with the given device number.
    pub fn open(id: u64) -> Option<Self> {
        let path = std::fs::read_dir("/dev/dri")
            .ok()?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.metadata().is_ok_and(|m| m.rdev() == id))?;
        let file = File::options().read(true).write(true).open(path).ok()?;
        let raw = unsafe { gbm_create_device(file.as_raw_fd()) };
        (!raw.is_null()).then_some(Device { id, raw, _file: file })
    }

    /// Allocates a buffer and returns its planes and modifier.
    pub fn alloc(&self, (w, h): (u32, u32), format: u32, mods: &[u64]) -> Option<(Vec<Plane>, u64)> {
        unsafe {
            let bo = gbm_bo_create_with_modifiers2(self.raw, w, h, format, mods.as_ptr(), mods.len() as u32, USE_RENDERING);
            if bo.is_null() {
                return None;
            }
            let planes: Option<Vec<Plane>> = (0..gbm_bo_get_plane_count(bo))
                .map(|i| {
                    let fd = gbm_bo_get_fd_for_plane(bo, i);
                    (fd >= 0).then(|| Plane {
                        fd: OwnedFd::from_raw_fd(fd),
                        stride: gbm_bo_get_stride_for_plane(bo, i),
                        offset: gbm_bo_get_offset(bo, i),
                    })
                })
                .collect();
            let modifier = gbm_bo_get_modifier(bo);
            gbm_bo_destroy(bo); // the fds keep the memory alive
            planes.filter(|p| !p.is_empty()).map(|p| (p, modifier))
        }
    }
}
