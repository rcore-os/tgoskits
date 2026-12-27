//! PCM task locks. Both drivers probe after scheduler initialization.
//! IRQ acknowledgements only publish events and never take these locks.

use rdif_audio::locking::{AudioLocks, TaskMutex};

pub(super) struct PlatformAudioLocks;

impl AudioLocks for PlatformAudioLocks {
    type Mutex<T: Send + 'static> = PlatformMutex<T>;
}

pub(super) struct PlatformMutex<T>(ax_sync::Mutex<T>);

impl<T: Send + 'static> TaskMutex<T> for PlatformMutex<T> {
    type Guard<'a> = ax_sync::MutexGuard<'a, T>;

    fn new(value: T) -> Self {
        Self(ax_sync::Mutex::new_initialized(value))
    }

    fn lock(&self) -> Self::Guard<'_> {
        self.0.lock()
    }

    fn try_lock(&self) -> Option<Self::Guard<'_>> {
        self.0.try_lock()
    }
}
