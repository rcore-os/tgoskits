//! One bounded SA Query procedure per association, driven by the RX task.

use super::{BootError, Duration, Zeroizing};

// Match wpa_supplicant's retry and maximum timeouts in 1024 us units.
const RETRY: Duration = Duration::from_micros(201 * 1024);
const LIMIT: Duration = Duration::from_micros(1000 * 1024);
const ATTEMPTS: usize = 5;

#[derive(Default)]
pub(super) struct Query {
    allowed: Duration,
    pending: Option<Pending>,
}

struct Pending {
    retry: Duration,
    end: Duration,
    ids: [[u8; 2]; ATTEMPTS],
    sent: usize,
}

impl Query {
    pub(super) fn begin(&mut self, now: Duration) {
        if self.pending.is_some() || now < self.allowed {
            return;
        }
        self.allowed = now.saturating_add(Duration::from_secs(10));
        self.pending = Some(Pending {
            retry: now,
            end: now.saturating_add(LIMIT),
            ids: [[0; 2]; ATTEMPTS],
            sent: 0,
        });
    }

    pub(super) fn deadline(&self) -> Option<Duration> {
        self.pending.as_ref().map(|p| p.retry.min(p.end))
    }

    pub(super) fn response(&mut self, now: Duration, id: [u8; 2]) {
        if let Some(p) = &self.pending
            && now < p.end
            && p.ids[..p.sent].contains(&id)
        {
            self.pending = None;
        }
    }

    // A failed submission aborts the entire association. Never reuse its ID
    // or catch up on delayed timers with a burst of requests.
    pub(super) fn poll(
        &mut self,
        now: Duration,
        fill: impl FnOnce(&mut [u8; 32]) -> bool,
    ) -> Result<Option<[u8; 2]>, BootError> {
        let Some(p) = &mut self.pending else {
            return Ok(None);
        };
        if now >= p.end {
            return Err(BootError::Sae);
        }
        if now < p.retry {
            return Ok(None);
        }
        let mut random = Zeroizing::new([0; 32]);
        if !fill(&mut random) {
            return Err(BootError::Sae);
        }
        let id = random
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .find(|id| !p.ids[..p.sent].contains(id))
            .ok_or(BootError::Sae)?;
        *p.ids.get_mut(p.sent).ok_or(BootError::Sae)? = id;
        p.sent += 1;
        p.retry = now.saturating_add(RETRY);
        Ok(Some(id))
    }
}
