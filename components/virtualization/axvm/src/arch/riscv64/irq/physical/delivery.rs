//! Per-source ownership. The route lock protects only these transitions.
//! Injecting and Completing leave the token on the executing task's stack.

use core::mem;

use ax_irq::riscv64_hv::ExternalClaimToken as Token;

pub(super) enum Delivery {
    Idle,
    Pending(Token),
    Injecting { eoi: bool },
    Delivered(Token),
    Completing,
    Retry(Token),
}

impl Delivery {
    pub(super) fn publish(&mut self, token: Token) -> Result<(), Token> {
        if !matches!(self, Self::Idle) {
            return Err(token);
        }
        *self = Self::Pending(token);
        Ok(())
    }

    pub(super) fn begin_injection(&mut self) -> Option<Token> {
        if !matches!(self, Self::Pending(_)) {
            return None;
        }
        let Self::Pending(owner) = mem::replace(self, Self::Injecting { eoi: false }) else {
            unreachable!("checked pending while locked")
        };
        Some(owner)
    }

    pub(super) fn finish_injection(&mut self, owner: Token, injected: bool) -> Option<Token> {
        let Self::Injecting { eoi } = *self else {
            unreachable!("only the injecting task can leave Injecting")
        };
        if eoi || !injected {
            *self = Self::Completing;
            Some(owner)
        } else {
            *self = Self::Delivered(owner);
            None
        }
    }

    pub(super) fn eoi(&mut self) -> Option<Token> {
        match self {
            Self::Injecting { eoi } => {
                *eoi = true;
                None
            }
            Self::Delivered(_) => self.take_for_completion(),
            // A duplicate or stale EOI cannot release a later pending claim.
            _ => None,
        }
    }

    pub(super) fn executing(&self) -> bool {
        matches!(self, Self::Injecting { .. } | Self::Completing)
    }

    /// EOI can retire only a delivered source. A quiesced run can also
    /// cancel an undelivered request or retry a failed completion.
    pub(super) fn take_for_completion(&mut self) -> Option<Token> {
        match mem::replace(self, Self::Completing) {
            Self::Pending(owner) | Self::Delivered(owner) | Self::Retry(owner) => Some(owner),
            state => {
                *self = state;
                None
            }
        }
    }

    pub(super) fn finish_completion(&mut self, retry: Option<Token>) {
        debug_assert!(matches!(self, Self::Completing));
        *self = retry.map_or(Self::Idle, Self::Retry);
    }
}
