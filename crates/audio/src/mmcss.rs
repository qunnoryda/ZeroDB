//! MMCSS "Pro Audio" registration for the decoder thread and the cpal output thread.
//! On non-Windows targets this is a no-op guard.

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Threading::{
        AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, GetCurrentThread,
        SetThreadInformation, THREAD_POWER_THROTTLING_CURRENT_VERSION,
        THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
        ThreadPowerThrottling,
    };

    /// Запрещает Windows замедлять поток ради экономии энергии, когда окно свёрнуто или в трее.
    fn disable_power_throttling() {
        let state = THREAD_POWER_THROTTLING_STATE {
            Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        // SAFETY: псевдодескриптор своего потока; размер соответствует переданной структуре.
        unsafe {
            SetThreadInformation(
                GetCurrentThread(),
                ThreadPowerThrottling,
                (&raw const state).cast(),
                size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
            );
        }
    }

    pub struct MmcssGuard {
        handle: HANDLE,
    }

    impl MmcssGuard {
        pub fn enter_pro_audio() -> Option<Self> {
            disable_power_throttling();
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

/// Повышает приоритет текущего потока при первом вызове; снимается при завершении потока.
/// Для потоков, которые создаём не мы (вывод cpal).
pub fn boost_current_thread_once() {
    thread_local! {
        static GUARD: Option<MmcssGuard> = MmcssGuard::enter_pro_audio();
    }
    let _ = GUARD.try_with(|_| ());
}
