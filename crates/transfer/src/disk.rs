//! Свободное место на диске кеша. В тестах подменяется фейком.

use std::io;
use std::path::Path;

/// Сколько байт доступно пользователю на томе, где лежит `dir`.
pub trait DiskSpace: Send + Sync {
    fn available_bytes(&self, dir: &Path) -> io::Result<u64>;
}

/// Реальный запрос к ОС. На Windows — `GetDiskFreeSpaceExW`; на других системах проверка отключена.
pub struct SystemDiskSpace;

#[cfg(windows)]
impl DiskSpace for SystemDiskSpace {
    fn available_bytes(&self, dir: &Path) -> io::Result<u64> {
        use std::os::windows::ffi::OsStrExt;

        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let mut free: u64 = 0;
        // SAFETY: строка завершена нулём и живёт до конца вызова; остальные указатели необязательные.
        let ok = unsafe {
            GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
        };
        if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(free) }
    }
}

#[cfg(not(windows))]
impl DiskSpace for SystemDiskSpace {
    fn available_bytes(&self, _dir: &Path) -> io::Result<u64> {
        Ok(u64::MAX)
    }
}
