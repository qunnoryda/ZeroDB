//! Event-driven Windows audio endpoint notification watcher (`IMMNotificationClient`).
//! Falls back gracefully if COM registration is unavailable.

#[cfg(windows)]
mod imp {
    use std::sync::Arc;
    use windows::Win32::Foundation::{PROPERTYKEY, RPC_E_CHANGED_MODE};
    use windows::Win32::Media::Audio::{
        DEVICE_STATE, EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient,
        IMMNotificationClient_Impl, MMDeviceEnumerator, eConsole, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };
    use windows_core::{HRESULT, PCWSTR, implement};

    #[implement(IMMNotificationClient)]
    struct NotificationClient {
        on_change: Arc<dyn Fn() + Send + Sync>,
    }

    impl IMMNotificationClient_Impl for NotificationClient_Impl {
        fn OnDeviceStateChanged(
            &self,
            _pwstrdeviceid: &PCWSTR,
            _dwnewstate: DEVICE_STATE,
        ) -> windows_core::Result<()> {
            (self.on_change)();
            Ok(())
        }

        fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows_core::Result<()> {
            (self.on_change)();
            Ok(())
        }

        fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> windows_core::Result<()> {
            (self.on_change)();
            Ok(())
        }

        fn OnDefaultDeviceChanged(
            &self,
            flow: EDataFlow,
            role: ERole,
            _pwstrdefaultdeviceid: &PCWSTR,
        ) -> windows_core::Result<()> {
            if flow == eRender && role == eConsole {
                (self.on_change)();
            }
            Ok(())
        }

        fn OnPropertyValueChanged(
            &self,
            _pwstrdeviceid: &PCWSTR,
            _key: &PROPERTYKEY,
        ) -> windows_core::Result<()> {
            Ok(())
        }
    }

    pub struct DeviceWatcher {
        enumerator: IMMDeviceEnumerator,
        client: IMMNotificationClient,
        com_uninit_needed: bool,
    }

    // SAFETY: `IMMDeviceEnumerator` and `IMMNotificationClient` are agile/thread-safe
    // for registration and unregistration on Windows Core Audio.
    unsafe impl Send for DeviceWatcher {}

    impl DeviceWatcher {
        pub fn try_new(on_change: Arc<dyn Fn() + Send + Sync>) -> Option<Self> {
            unsafe {
                let hr: HRESULT = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                let com_uninit_needed = if hr.is_ok() {
                    true
                } else if hr == RPC_E_CHANGED_MODE {
                    false
                } else {
                    return None;
                };

                let enumerator: IMMDeviceEnumerator =
                    match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                        Ok(e) => e,
                        Err(_) => {
                            if com_uninit_needed {
                                CoUninitialize();
                            }
                            return None;
                        }
                    };

                let client: IMMNotificationClient = NotificationClient { on_change }.into();
                if enumerator
                    .RegisterEndpointNotificationCallback(&client)
                    .is_err()
                {
                    if com_uninit_needed {
                        CoUninitialize();
                    }
                    return None;
                }

                Some(Self {
                    enumerator,
                    client,
                    com_uninit_needed,
                })
            }
        }

        pub fn is_event_driven(&self) -> bool {
            true
        }
    }

    impl Drop for DeviceWatcher {
        fn drop(&mut self) {
            unsafe {
                let _ = self
                    .enumerator
                    .UnregisterEndpointNotificationCallback(&self.client);
                if self.com_uninit_needed {
                    CoUninitialize();
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::sync::Arc;

    pub struct DeviceWatcher;

    impl DeviceWatcher {
        pub fn try_new(_on_change: Arc<dyn Fn() + Send + Sync>) -> Option<Self> {
            None
        }

        pub fn is_event_driven(&self) -> bool {
            false
        }
    }
}

pub use imp::DeviceWatcher;
