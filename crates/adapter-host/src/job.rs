//! Job Object для процесса адаптера (только Windows).
//!
//! Процесс помещается в задание с лимитом памяти 1 ГиБ и флагом «убить при закрытии».
//! Файлы и сеть задание не изолирует.

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };

    /// Лимит памяти процесса адаптера: 1 ГиБ.
    const MEMORY_LIMIT: usize = 1024 * 1024 * 1024;

    /// RAII-обёртка над хэндлом Job Object: при удалении закрывает хэндл.
    pub struct JobGuard(HANDLE);

    impl Drop for JobGuard {
        fn drop(&mut self) {
            // SAFETY: хэндл получен от CreateJobObjectW и закрывается один раз.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    /// Создаёт задание и помещает в него процесс. Ошибки только логируются.
    pub fn attach(child: &Child) -> Option<JobGuard> {
        // SAFETY: все вызовы WinAPI получают корректные указатели и размеры;
        // хэндл задания закрывается через JobGuard::drop.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                log::warn!("Job Object для адаптера не создан");
                return None;
            }
            let guard = JobGuard(job);

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_PROCESS_MEMORY;
            info.ProcessMemoryLimit = MEMORY_LIMIT;
            let set = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast::<c_void>(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if set == 0 {
                log::warn!("Job Object для адаптера: не заданы лимиты");
                return None;
            }

            let assigned = AssignProcessToJobObject(job, child.as_raw_handle());
            if assigned == 0 {
                log::warn!("Job Object для адаптера: процесс не помещён в задание");
                return None;
            }
            Some(guard)
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::process::Child;

    pub struct JobGuard;

    pub fn attach(_child: &Child) -> Option<JobGuard> {
        None
    }
}

pub use imp::attach;
