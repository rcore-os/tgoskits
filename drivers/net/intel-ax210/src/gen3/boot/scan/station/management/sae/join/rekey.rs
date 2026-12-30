//! Group handshake on the association's authenticated unicast data path.

use wpa_core::{Action, Disposition, Submission};

use super::{BootError, Keys, Port};

impl Keys {
    // RX owns the port throughout this synchronous exchange. Any error
    // aborts the association, including a partial install or failed reply.
    pub(super) fn rekey(
        &mut self,
        ethernet: &[u8],
        clock: impl Fn() -> Result<u64, BootError>,
        send: impl FnOnce(&mut Port, &[u8]) -> Result<(), BootError>,
    ) -> Result<(), BootError> {
        let Some(pdu) = ethernet.get(14..) else {
            return Ok(());
        };
        // Pairwise exchanges have a separate path. Only the supplicant
        // authenticates group messages and decides which keys have changed.
        if !matches!(pdu.get(6), Some(flags) if flags & 8 == 0) {
            return Ok(());
        }
        match self
            .state
            .receive(self.id, pdu, clock()?)
            .map_err(|_| BootError::Sae)?
        {
            Disposition::Discarded => return Ok(()),
            Disposition::Accepted => {}
            _ => return Err(BootError::Sae),
        }
        let port = self.port.as_mut().ok_or(BootError::Sae)?;
        let mut gtk = false;
        let mut igtk = false;
        // At most one GTK, one IGTK and a mandatory group reply. A retry
        // can require only the reply, preserving both replay counters.
        for _ in 0..3 {
            let (id, action) = self.state.pending().ok_or(BootError::Sae)?;
            let installed = match action {
                Action::Install(key) if !gtk && !igtk => {
                    gtk = port.install_group(key).is_some();
                    gtk
                }
                Action::InstallIgtk(key) if !igtk => {
                    self.group = Some(key.into());
                    igtk = true;
                    true
                }
                Action::Transmit(packet) if packet.len() == 99 && packet[5..7] == [3, 0] => {
                    let mut reply = [0; 14 + 99];
                    reply[..6].copy_from_slice(&ethernet[6..12]);
                    reply[6..12].copy_from_slice(&ethernet[..6]);
                    reply[12..14].copy_from_slice(&[0x88, 0x8e]);
                    reply[14..].copy_from_slice(packet);
                    let sent = send(port, &reply);
                    let result = if sent.is_ok() {
                        Submission::Submitted
                    } else {
                        Submission::Failed
                    };
                    let confirmed = self.state.confirm(id, result, clock()?);
                    sent?;
                    confirmed.map_err(|_| BootError::Sae)?;
                    if !self.state.ready() {
                        return Err(BootError::Sae);
                    }
                    if gtk || igtk {
                        self.report.rekeys = self.report.rekeys.saturating_add(1);
                    }
                    return Ok(());
                }
                _ => false,
            };
            if !installed {
                let _ = self.state.confirm(id, Submission::Failed, clock()?);
                return Err(BootError::Sae);
            }
            self.state
                .confirm(id, Submission::Submitted, clock()?)
                .map_err(|_| BootError::Sae)?;
        }
        Err(BootError::Sae)
    }
}
