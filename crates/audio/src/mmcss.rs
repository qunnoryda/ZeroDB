//! MMCSS "Pro Audio" registration for the decoder thread.
//! On non-Windows targets this is a no-op guard.

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Threading::{
        AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
    };

    pub struct MmcssGuard {
        handle: HANDLE,
    }

    impl MmcssGuard {
        pub fn enter_pro_audio() -> Option<Self> {
            let task_name: Vec<u16> = "Pro Audio\0".encode_utf16().collect();
            let mut task_index: u32 = 0;
            let handle =
                unsafe { AvSetMmThreadCharacteristicsW(task_name.as_ptr(), &mut task_index) };
            if handle.is_null() {
                None
            } else {
                Some(Self { handle })
            }
        }
    }

    impl Drop for MmcssGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(self.handle);
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub struct MmcssGuard;

    impl MmcssGuard {
        pub fn enter_pro_audio() -> Option<Self> {
            None
        }
    }
}

pub use imp::MmcssGuard;
