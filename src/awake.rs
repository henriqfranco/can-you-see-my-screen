//! Keeps the screen on while watching a friend: nobody touches the mouse, so the system would turn it off.
//! GPUI's `prevent_idle_sleep` is not enough, because it still lets the screen go dark.

#[cfg(target_os = "linux")]
pub use linux::Awake;
#[cfg(windows)]
pub use windows::Awake;

#[cfg(target_os = "linux")]
mod linux {
    use ashpd::desktop::inhibit::{InhibitFlags, InhibitOptions, InhibitProxy};
    use tokio::sync::oneshot;

    use crate::room::RT;

    /// The screen may turn off again once this is dropped.
    pub struct Awake(#[allow(dead_code)] oneshot::Sender<()>);

    impl Awake {
        pub fn new() -> Self {
            let (held, released) = oneshot::channel();
            RT.spawn(async move {
                let options = InhibitOptions::default().set_reason("Watching a friend's screen");
                let request = InhibitProxy::new().await?.inhibit(None, InhibitFlags::IDLE, options).await?;
                released.await.ok();
                request.close().await
            });
            Self(held)
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::marker::PhantomData;

    use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, SetThreadExecutionState};

    /// The screen may turn off again once this is dropped. Windows keeps one state per thread, so
    /// there can be only one of these at a time and it can't move to another thread.
    pub struct Awake(PhantomData<*const ()>);

    impl Awake {
        pub fn new() -> Self {
            // SAFETY: only sets flags on the current thread.
            unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED) };
            Self(PhantomData)
        }
    }

    impl Drop for Awake {
        fn drop(&mut self) {
            // SAFETY: only clears the flags set by `new`, on the same thread.
            unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        }
    }
}
