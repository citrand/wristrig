//! Generic shared-memory RGBA8 surface reader for external Widget video/window streams.
//!
//! Layout of `Local\WristRigSurface_<name>` (little-endian):
//! - bytes 0..4   : magic (`0x57525346` = "WRSF")
//! - bytes 4..8   : reserved / flags (0)
//! - bytes 8..16  : u64 monotonic sequence counter (incremented after each frame write)
//! - bytes 16..20 : u32 frame width (pixels)
//! - bytes 20..24 : u32 frame height (pixels)
//! - bytes 24..   : premultiplied or straight RGBA8 pixels (`width * height * 4` bytes)

use std::collections::HashMap;
use std::ffi::CString;

pub const SURFACE_MAGIC: u32 = 0x5752_5346; // "WRSF"
pub const SURFACE_HEADER_BYTES: usize = 24;
const MAX_SURFACE_DIM: u32 = 1920;

/// Snapshot of a decoded RGBA8 frame read from shared memory.
pub struct SurfaceFrame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[cfg(target_os = "windows")]
struct MappedSurface {
    handle: windows::Win32::Foundation::HANDLE,
    ptr: *const u8,
    capacity: usize,
}

#[cfg(target_os = "windows")]
impl Drop for MappedSurface {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
        unsafe {
            if !self.ptr.is_null() {
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.ptr as *mut _,
                });
            }
            if !self.handle.is_invalid() {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

/// Manages read-only mappings to external widget shared-memory surfaces.
#[derive(Default)]
pub struct SurfaceReaderCache {
    #[cfg(target_os = "windows")]
    mappings: HashMap<String, MappedSurface>,
    last_seqs: HashMap<String, u64>,
}

impl SurfaceReaderCache {
    /// Return true if any tracked surface has a newer `seq` than the last rendered frame.
    pub fn has_updates(&mut self, names: &[String]) -> bool {
        for name in names {
            if let Some(seq) = self.peek_seq(name) {
                if self.last_seqs.get(name).copied() != Some(seq) {
                    return true;
                }
            }
        }
        false
    }

    pub fn peek_dimensions(&mut self, name: &str) -> Option<(u32, u32)> {
        #[cfg(target_os = "windows")]
        {
            self.ensure_mapped(name);
            let m = self.mappings.get(name)?;
            if m.capacity < SURFACE_HEADER_BYTES {
                return None;
            }
            unsafe {
                let hdr = std::slice::from_raw_parts(m.ptr, SURFACE_HEADER_BYTES);
                let magic = u32::from_le_bytes(hdr[0..4].try_into().ok()?);
                if magic != SURFACE_MAGIC {
                    return None;
                }
                let width = u32::from_le_bytes(hdr[16..20].try_into().ok()?);
                let height = u32::from_le_bytes(hdr[20..24].try_into().ok()?);
                if width == 0 || height == 0 || width > MAX_SURFACE_DIM || height > MAX_SURFACE_DIM {
                    return None;
                }
                Some((width, height))
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = name;
            None
        }
    }

    pub fn peek_seq(&mut self, name: &str) -> Option<u64> {
        #[cfg(target_os = "windows")]
        {
            self.ensure_mapped(name);
            let m = self.mappings.get(name)?;
            if m.capacity < SURFACE_HEADER_BYTES {
                return None;
            }
            unsafe {
                let hdr = std::slice::from_raw_parts(m.ptr, SURFACE_HEADER_BYTES);
                let magic = u32::from_le_bytes(hdr[0..4].try_into().ok()?);
                if magic != SURFACE_MAGIC {
                    return None;
                }
                Some(u64::from_le_bytes(hdr[8..16].try_into().ok()?))
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = name;
            None
        }
    }

    /// Zero-copy borrow of the latest RGBA8 frame from `Local\WristRigSurface_<name>`.
    pub fn with_frame<F, R>(&mut self, name: &str, f: F) -> Option<R>
    where
        F: FnOnce(u32, u32, &[u8]) -> R,
    {
        #[cfg(target_os = "windows")]
        {
            self.ensure_mapped(name);
            let m = self.mappings.get(name)?;
            if m.capacity < SURFACE_HEADER_BYTES {
                return None;
            }
            unsafe {
                let hdr = std::slice::from_raw_parts(m.ptr, SURFACE_HEADER_BYTES);
                let magic = u32::from_le_bytes(hdr[0..4].try_into().ok()?);
                if magic != SURFACE_MAGIC {
                    return None;
                }
                let seq = u64::from_le_bytes(hdr[8..16].try_into().ok()?);
                let width = u32::from_le_bytes(hdr[16..20].try_into().ok()?);
                let height = u32::from_le_bytes(hdr[20..24].try_into().ok()?);
                if width == 0 || height == 0 || width > MAX_SURFACE_DIM || height > MAX_SURFACE_DIM {
                    return None;
                }
                let byte_len = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
                if SURFACE_HEADER_BYTES + byte_len > m.capacity {
                    return None;
                }
                let pixels = std::slice::from_raw_parts(m.ptr.add(SURFACE_HEADER_BYTES), byte_len);
                let res = f(width, height, pixels);
                self.last_seqs.insert(name.to_string(), seq);
                Some(res)
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (name, f);
            None
        }
    }

    #[cfg(target_os = "windows")]
    fn ensure_mapped(&mut self, name: &str) {
        if self.mappings.contains_key(name) {
            return;
        }
        use windows::Win32::System::Memory::{
            FILE_MAP_READ, MEMORY_BASIC_INFORMATION, MapViewOfFile, OpenFileMappingA, VirtualQuery,
        };
        use windows::core::PCSTR;

        let full_name = format!("Local\\WristRigSurface_{name}");
        let Ok(c_name) = CString::new(full_name) else {
            return;
        };
        unsafe {
            let Ok(handle) = OpenFileMappingA(FILE_MAP_READ.0, false, PCSTR(c_name.as_ptr() as *const u8)) else {
                return;
            };
            let view = MapViewOfFile(handle, FILE_MAP_READ, 0, 0, 0);
            if view.Value.is_null() {
                let _ = windows::Win32::Foundation::CloseHandle(handle);
                return;
            }
            let mut mbi = MEMORY_BASIC_INFORMATION::default();
            let queried = VirtualQuery(
                Some(view.Value),
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            );
            let capacity = if queried > 0 { mbi.RegionSize } else { 0 };
            self.mappings.insert(
                name.to_string(),
                MappedSurface {
                    handle,
                    ptr: view.Value as *const u8,
                    capacity,
                },
            );
        }
    }
}
