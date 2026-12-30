use alloc::sync::Arc;
use core::{task::Poll, time::Duration};

use rdif_eth::{NetError, NetIrqSnapshot, NetOwnerStartupProgress, NetPollControl, NetRearmResult};
use sdmmc_protocol::sdio::CompletionIrqRearmHost;

use crate::rdif::{
    device::WifiProgressSignal,
    error::AicRdifError,
    owner::{AicOwner, OwnerProgress, OwnerWait},
};

#[derive(Clone, Copy)]
enum Phase {
    New { delay: Duration, timeout: Duration },
    Delay { until: u64, timeout: u64 },
    Enumerating { timeout: u64 },
    Ready,
    Stopped,
    ShutdownUnconfirmed,
}

impl Phase {
    fn shutdown(
        &mut self,
        stop: impl FnOnce() -> Result<(), NetError>,
    ) -> Result<Poll<()>, NetError> {
        match self {
            Self::Stopped => return Ok(Poll::Ready(())),
            Self::ShutdownUnconfirmed => return Err(NetError::DmaShutdownUnconfirmed),
            _ => {}
        }
        // Keep the owner intact for runtime quarantine unless SDIO confirms shutdown.
        *self = Self::ShutdownUnconfirmed;
        stop()?;
        *self = Self::Stopped;
        Ok(Poll::Ready(()))
    }
}

pub(super) struct AicPollControl<H: CompletionIrqRearmHost + Send + 'static> {
    owner: AicOwner<H>,
    wifi_progress_signal: Arc<WifiProgressSignal>,
    phase: Phase,
}

impl<H: CompletionIrqRearmHost + Send + 'static> AicPollControl<H> {
    pub(super) fn new(
        owner: AicOwner<H>,
        wifi_progress_signal: Arc<WifiProgressSignal>,
        startup_delay: Duration,
        startup_timeout: Duration,
    ) -> Self {
        Self {
            owner,
            wifi_progress_signal,
            phase: Phase::New {
                delay: startup_delay,
                timeout: startup_timeout,
            },
        }
    }

    fn owner(&mut self) -> Result<&mut AicOwner<H>, NetError> {
        match self.phase {
            Phase::Stopped => Err(NetError::Stopped),
            Phase::ShutdownUnconfirmed => Err(NetError::DmaShutdownUnconfirmed),
            _ => Ok(&mut self.owner),
        }
    }
}

const fn startup_wait(wait: OwnerWait, timeout_deadline: u64) -> NetOwnerStartupProgress {
    match wait {
        OwnerWait::Interrupt => NetOwnerStartupProgress::WaitForInterruptUntil {
            deadline_nanos: timeout_deadline,
        },
        OwnerWait::InterruptUntil(deadline_nanos) => {
            NetOwnerStartupProgress::WaitForInterruptUntil {
                deadline_nanos: if deadline_nanos < timeout_deadline {
                    deadline_nanos
                } else {
                    timeout_deadline
                },
            }
        }
        OwnerWait::RetryAt(deadline_nanos) => NetOwnerStartupProgress::RetryAt {
            deadline_nanos: if deadline_nanos < timeout_deadline {
                deadline_nanos
            } else {
                timeout_deadline
            },
        },
    }
}

impl<H: CompletionIrqRearmHost + Send + 'static> NetPollControl for AicPollControl<H> {
    fn poll_start(&mut self, now_nanos: u64) -> Result<NetOwnerStartupProgress, NetError> {
        let owner = &mut self.owner;
        let (timeout_deadline, delay_until) = match self.phase {
            Phase::New { delay, timeout } => {
                let deadline = |duration: Duration| {
                    now_nanos.saturating_add(u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX))
                };
                log::info!("[wifi] AIC owner startup timeout armed for {timeout:?}");
                if !delay.is_zero() {
                    log::info!("[wifi] AIC owner startup waiting {delay:?} for SDIO1 reset settle");
                }
                (deadline(timeout), Some(deadline(delay)))
            }
            Phase::Delay { until, timeout } => (timeout, Some(until)),
            Phase::Enumerating { timeout } => (timeout, None),
            Phase::Stopped => return Err(NetError::Stopped),
            Phase::ShutdownUnconfirmed => return Err(NetError::DmaShutdownUnconfirmed),
            Phase::Ready => return Ok(NetOwnerStartupProgress::Ready),
        };
        if now_nanos >= timeout_deadline {
            let (card_protocol_ready, irq_sequence, irq_pending, completion_pending) =
                owner.startup_diagnostic();
            let enumeration_started = delay_until.is_none();
            log::error!(
                "[wifi] AIC owner startup timed out (enumeration_started={}, \
                 card_protocol_ready={}, irq_sequence={}, irq_pending={}, \
                 completion_pending={completion_pending:?})",
                enumeration_started,
                card_protocol_ready,
                irq_sequence,
                irq_pending
            );
            return Err(NetError::from(AicRdifError::StartupTimeout {
                enumeration_started,
                card_protocol_ready,
                irq_sequence,
                irq_pending,
                completion_pending,
            }));
        }
        let progress = if let Some(until) = delay_until {
            if now_nanos < until {
                self.phase = Phase::Delay {
                    until,
                    timeout: timeout_deadline,
                };
                return Ok(startup_wait(OwnerWait::RetryAt(until), timeout_deadline));
            }
            self.phase = Phase::Enumerating {
                timeout: timeout_deadline,
            };
            log::info!("[wifi] AIC owner starting SDIO card enumeration");
            owner.start(now_nanos)
        } else {
            owner.advance(now_nanos)
        }
        .map_err(NetError::from)?;
        match progress {
            OwnerProgress::Ready => {
                self.phase = Phase::Ready;
                Ok(NetOwnerStartupProgress::Ready)
            }
            OwnerProgress::Wait(wait) => Ok(startup_wait(wait, timeout_deadline)),
        }
    }

    fn quiesce(&mut self) -> Result<(), NetError> {
        self.owner()?.quiesce().map_err(NetError::from)
    }

    fn poll_shutdown(&mut self, _now_nanos: u64) -> Result<Poll<()>, NetError> {
        self.phase
            .shutdown(|| self.owner.shutdown().map_err(NetError::from))
    }

    fn rearm_and_check(&mut self, now_nanos: u64) -> Result<NetRearmResult, NetError> {
        let (progress, pending) = self
            .owner()?
            .rearm_and_advance(now_nanos)
            .map_err(NetError::from)?;
        Ok(owner_rearm_result(
            progress,
            pending || self.wifi_progress_signal.has_pending(),
        ))
    }
}

const fn owner_rearm_result(progress: OwnerProgress, pending: bool) -> NetRearmResult {
    if pending {
        NetRearmResult::WorkPending(NetIrqSnapshot::all_queue_work())
    } else if let OwnerProgress::Wait(
        OwnerWait::RetryAt(deadline_nanos) | OwnerWait::InterruptUntil(deadline_nanos),
    ) = progress
    {
        NetRearmResult::RetryAt { deadline_nanos }
    } else {
        NetRearmResult::Idle
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_preserves_the_first_outcome_without_retrying_hardware() {
        let mut stopped = Phase::Ready;
        assert!(matches!(stopped.shutdown(|| Ok(())), Ok(Poll::Ready(()))));
        assert!(matches!(
            stopped.shutdown(|| panic!("already stopped")),
            Ok(Poll::Ready(()))
        ));

        let mut failed = Phase::Enumerating { timeout: 41 };
        assert!(matches!(
            failed.shutdown(|| Err(NetError::Stopped)),
            Err(NetError::Stopped)
        ));
        assert!(matches!(
            failed.shutdown(|| panic!("owner quarantined")),
            Err(NetError::DmaShutdownUnconfirmed)
        ));
    }

    #[test]
    fn interrupt_deadline_rearms_card_irq_and_schedules_owner_retry() {
        assert_eq!(
            owner_rearm_result(OwnerProgress::Wait(OwnerWait::InterruptUntil(41)), false),
            NetRearmResult::RetryAt { deadline_nanos: 41 }
        );
    }

    #[test]
    fn startup_retry_never_extends_the_end_to_end_timeout() {
        assert_eq!(
            startup_wait(OwnerWait::RetryAt(101), 41),
            NetOwnerStartupProgress::RetryAt { deadline_nanos: 41 }
        );
    }
}
