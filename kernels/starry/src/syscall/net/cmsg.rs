use alloc::{sync::Arc, vec, vec::Vec};

use ax_net_runtime::{
    InterfaceId,
    options::{Ipv6PacketInfo, UnixCredentials},
};
use linux_raw_sys::net::{SCM_RIGHTS, SOL_SOCKET, cmsghdr};

use crate::{
    StarryError, StarryResult,
    file::{FileLike, get_file_like, prepare_file_like},
    mm::{UserPtr, vm_write_slice},
    task::{PidNumber, UserTaskRef, current_pid_view},
};

// Linux in6_pktinfo is a network-order address and a native u32 ifindex.
pub(super) fn ipv6_packet_info(bytes: &[u8]) -> StarryResult<Ipv6PacketInfo> {
    let (addr, rest) = bytes
        .split_first_chunk::<16>()
        .ok_or(StarryError::InvalidInput)?;
    let index = u32::from_ne_bytes(*rest.first_chunk::<4>().ok_or(StarryError::InvalidInput)?);
    Ok(Ipv6PacketInfo {
        address: (*addr).into(),
        interface: (index != 0).then(|| InterfaceId::new(index)),
    })
}

pub fn cmsg_space(len: usize) -> Option<usize> {
    let align = size_of::<usize>();
    size_of::<cmsghdr>()
        .checked_add(len)?
        .checked_add(align - 1)
        .map(|length| length & !(align - 1))
}

#[derive(Clone)]
pub enum CMsg {
    Rights { fds: Vec<Arc<dyn FileLike>> },
}
impl CMsg {
    /// A valid empty rights message has no ancillary effect, like Linux
    /// scm_fp_copy(), and must not create a transport control-message mark.
    pub fn parse(hdr: &cmsghdr, data: &[u8]) -> StarryResult<Option<Self>> {
        if hdr.cmsg_len < size_of::<cmsghdr>() {
            return Err(StarryError::InvalidInput);
        }
        if data.len() != hdr.cmsg_len - size_of::<cmsghdr>() {
            return Err(StarryError::InvalidInput);
        }
        Ok(Some(match (hdr.cmsg_level as u32, hdr.cmsg_type as u32) {
            (SOL_SOCKET, SCM_RIGHTS) => {
                if !data.len().is_multiple_of(size_of::<i32>()) {
                    return Err(StarryError::InvalidInput);
                }
                if data.is_empty() {
                    return Ok(None);
                }
                // Linux caps a single SCM_RIGHTS at SCM_MAX_FD (253) fds;
                // more fails with EINVAL (net/core/scm.c scm_fp_copy).
                if data.len() / size_of::<i32>() > 253 {
                    return Err(StarryError::InvalidInput);
                }
                let mut fds = Vec::new();
                for fd in data.as_chunks::<{ size_of::<i32>() }>().0 {
                    let fd = i32::from_ne_bytes(*fd);
                    if fd < 0 {
                        return Err(StarryError::BadFileDescriptor);
                    }
                    let f = get_file_like(fd)?;
                    fds.push(f);
                }
                Self::Rights { fds }
            }
            _ => {
                return Err(StarryError::InvalidInput);
            }
        }))
    }
}

pub(super) fn parse_unix_credentials(
    current: &UserTaskRef,
    data: &[u8],
) -> StarryResult<UnixCredentials> {
    let ([pid, uid, gid], []) = data.as_chunks::<4>() else {
        return Err(StarryError::InvalidInput);
    };
    let pid = i32::from_ne_bytes(*pid);
    let uid = u32::from_ne_bytes(*uid);
    let gid = u32::from_ne_bytes(*gid);
    if uid == u32::MAX || gid == u32::MAX {
        return Err(StarryError::InvalidInput);
    }
    let thread = current.as_thread();
    let credentials = thread.cred();
    let (uid, gid) = {
        let user_ns = credentials.user_namespace().lock_irqsave();
        (
            user_ns
                .to_kernel_uid(uid)
                .ok_or(StarryError::InvalidInput)?,
            user_ns
                .to_kernel_gid(gid)
                .ok_or(StarryError::InvalidInput)?,
        )
    };
    let identity = thread.proc_data.identity();
    let view = current_pid_view();
    let own_pid = view
        .visible_number(&identity)
        .map(|number| number.get() as i32);
    if (Some(pid) != own_pid && !credentials.has_cap_sys_admin())
        || (![credentials.uid, credentials.euid, credentials.suid].contains(&uid)
            && !credentials.has_local_cap(linux_raw_sys::general::CAP_SETUID))
        || (![credentials.gid, credentials.egid, credentials.sgid].contains(&gid)
            && !credentials.has_local_cap(linux_raw_sys::general::CAP_SETGID))
    {
        return Err(StarryError::OperationNotPermitted);
    }
    let pid = u32::try_from(pid)
        .ok()
        .and_then(PidNumber::new)
        .ok_or(StarryError::NoSuchProcess)?;
    let identity = if Some(pid.get() as i32) == own_pid {
        identity
    } else {
        view.resolve_identity(pid)?
    };
    Ok(UnixCredentials::from_parts(pid.get(), uid, gid).with_identity(identity))
}

pub struct CMsgBuilder<'task, 'a> {
    current: &'task UserTaskRef,
    user_buffer: *mut u8,
    len: &'a mut usize,
    capacity: usize,
    written: usize,
}
impl<'task, 'a> CMsgBuilder<'task, 'a> {
    pub fn new(current: &'task UserTaskRef, msg: UserPtr<cmsghdr>, len: &'a mut usize) -> Self {
        Self {
            current,
            user_buffer: msg.as_ptr().cast(),
            capacity: *len,
            len,
            written: 0,
        }
    }

    pub fn finish(self) {
        *self.len = self.written;
    }

    fn user_address(&self, offset: usize) -> StarryResult<*mut u8> {
        self.user_buffer
            .addr()
            .checked_add(offset)
            .map(|address| self.user_buffer.with_addr(address))
            .ok_or(StarryError::BadAddress)
    }

    fn body_capacity(&self) -> Option<usize> {
        self.capacity
            .checked_sub(self.written)?
            .checked_sub(size_of::<cmsghdr>())
    }

    fn write_header(&self, level: u32, ty: u32, body_len: usize) -> StarryResult<()> {
        let length = size_of::<cmsghdr>()
            .checked_add(body_len)
            .ok_or(StarryError::InvalidInput)?;
        // Linux cmsghdr is a native usize followed by two native i32 fields.
        // Byte copies permit unaligned user control buffers without creating
        // a reference to user memory or exposing struct padding.
        let mut bytes = [0u8; size_of::<cmsghdr>()];
        let word = size_of::<usize>();
        bytes[..word].copy_from_slice(&length.to_ne_bytes());
        bytes[word..word + 4].copy_from_slice(&level.to_ne_bytes());
        bytes[word + 4..word + 8].copy_from_slice(&ty.to_ne_bytes());
        vm_write_slice(self.current, self.user_address(self.written)?, &bytes)?;
        Ok(())
    }

    fn advance(&mut self, body_len: usize) -> StarryResult<()> {
        let space = cmsg_space(body_len).ok_or(StarryError::InvalidInput)?;
        self.written += space.min(self.capacity - self.written);
        Ok(())
    }

    /// Copies each reserved fd number before installation, like Linux
    /// scm_recv_one_fd(). Dropping an unsuccessful reservation cannot remove
    /// a concurrently reused descriptor and never leaves an invisible fd.
    pub fn push_rights(
        &mut self,
        fds: Vec<Arc<dyn FileLike>>,
        cloexec: bool,
    ) -> StarryResult<usize> {
        let maximum = self.body_capacity().unwrap_or(0) / size_of::<i32>();
        let mut installed = 0;
        for file in fds.into_iter().take(maximum) {
            let Ok(prepared) = prepare_file_like(|| Ok(file), cloexec) else {
                break;
            };
            let offset = self
                .written
                .checked_add(size_of::<cmsghdr>())
                .and_then(|offset| offset.checked_add(installed * size_of::<i32>()));
            let Some(pointer) = offset.and_then(|offset| self.user_address(offset).ok()) else {
                break;
            };
            if vm_write_slice(self.current, pointer, &prepared.fd().to_ne_bytes()).is_err() {
                break;
            }
            prepared.install();
            installed += 1;
        }
        // Linux keeps successfully delivered descriptors even if the later
        // header copy fails; only a complete header advances msg_controllen.
        if installed != 0
            && self
                .write_header(SOL_SOCKET, SCM_RIGHTS, installed * size_of::<i32>())
                .is_ok()
        {
            self.advance(installed * size_of::<i32>())?;
        }
        Ok(installed)
    }

    /// Linux sock_extended_err followed by sockaddr_in or sockaddr_in6.
    /// Only the IP address is in network byte order. Local errors leave
    /// the entire offender address zero (AF_UNSPEC).
    pub(super) fn push_extended_error(
        &mut self,
        error: ax_net_runtime::options::IpExtendedError,
    ) -> StarryResult<bool> {
        use core::net::IpAddr;

        use linux_raw_sys::net::{
            AF_INET, AF_INET6, IP_RECVERR, IPPROTO_IP, IPPROTO_IPV6, IPV6_RECVERR,
        };
        let mut bytes = [0u8; 16 + 28];
        let errno = StarryError::from(error.error).linux_errno().into_raw();
        bytes[..4].copy_from_slice(&errno.to_ne_bytes());
        bytes[4..7].copy_from_slice(&[error.origin, error.kind, error.code]);
        bytes[8..12].copy_from_slice(&error.info.to_ne_bytes());
        let (level, ty, len) = match error.offender {
            IpAddr::V4(ip) => {
                if error.origin != 1 {
                    bytes[16..18].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
                    bytes[20..24].copy_from_slice(&ip.octets());
                }
                (IPPROTO_IP as u32, IP_RECVERR, 16 + 16)
            }
            IpAddr::V6(ip) => {
                if error.origin != 1 {
                    bytes[16..18].copy_from_slice(&(AF_INET6 as u16).to_ne_bytes());
                    bytes[24..40].copy_from_slice(&ip.octets());
                }
                (IPPROTO_IPV6 as u32, IPV6_RECVERR, 16 + 28)
            }
        };
        self.push_bytes(level, ty, &bytes[..len])
    }

    pub(super) fn push_ipv6_packet_info(&mut self, info: Ipv6PacketInfo) -> StarryResult<bool> {
        use linux_raw_sys::net::{IPPROTO_IPV6, IPV6_PKTINFO};
        let mut data = [0u8; 20];
        data[..16].copy_from_slice(&info.address.octets());
        data[16..].copy_from_slice(&info.interface.map_or(0, InterfaceId::get).to_ne_bytes());
        self.push_bytes(IPPROTO_IPV6 as u32, IPV6_PKTINFO, &data)
    }

    /// Linux put_cmsg copies a prefix when only part of the body fits.
    pub(super) fn push_bytes(&mut self, level: u32, ty: u32, bytes: &[u8]) -> StarryResult<bool> {
        let Some(capacity) = self.body_capacity() else {
            return Ok(false);
        };
        let copied = capacity.min(bytes.len());
        self.write_header(level, ty, copied)?;
        if copied != 0 {
            let offset = self.written + size_of::<cmsghdr>();
            vm_write_slice(self.current, self.user_address(offset)?, &bytes[..copied])?;
        }
        self.advance(copied)?;
        Ok(copied == bytes.len())
    }

    pub fn push_sized(
        &mut self,
        level: u32,
        ty: u32,
        body_len: usize,
        body: impl FnOnce(&mut [u8]) -> StarryResult<usize>,
    ) -> StarryResult<bool> {
        if self
            .body_capacity()
            .is_none_or(|capacity| capacity < body_len)
        {
            return Ok(false);
        }
        let mut bytes = vec![0; body_len];
        let written = body(&mut bytes)?;
        debug_assert_eq!(written, body_len);
        self.write_header(level, ty, body_len)?;
        let offset = self
            .written
            .checked_add(size_of::<cmsghdr>())
            .ok_or(StarryError::BadAddress)?;
        vm_write_slice(self.current, self.user_address(offset)?, &bytes)?;
        self.advance(body_len)?;
        Ok(true)
    }
}

#[cfg(all(test, not(axtest)))]
fn cmsg_alignment_and_space_rules_hold_for_test() -> bool {
    let align = size_of::<usize>();
    // cmsg_space: returns Some(len + hdr_size) aligned, or None on overflow.
    let hdr_size = size_of::<cmsghdr>();
    let space0 = cmsg_space(0).unwrap();
    assert!(space0 >= hdr_size && space0.is_multiple_of(align));

    // Overflow case: very large len should return None.
    let overflow = cmsg_space(usize::MAX);
    assert!(overflow.is_none());
    assert!(cmsg_space(usize::MAX - hdr_size).is_none());

    true
}

#[cfg(all(test, not(axtest)))]
mod tests {
    #[test]
    fn cmsg_alignment_and_space_rules_hold() {
        assert!(super::cmsg_alignment_and_space_rules_hold_for_test());
    }
}
