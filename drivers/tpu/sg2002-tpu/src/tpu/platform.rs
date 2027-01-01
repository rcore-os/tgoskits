//! TPU 平台操作
//!
//! 对应原 tpu_platform.c 中的核心功能

use super::{
    error::TpuError,
    tdma::{TPUPMU_BUFBASE, TPUPMU_BUFSIZE, TPUPMU_CTRL, TdmaRegs},
    tiu::TiuRegs,
    types::{CmdIdNode, CpuSyncDesc, DmaHeader, TpuPmuEvent},
};

/// TIU 中断回调。
///
/// 参数分别为当前任务序列号和触发中断时观察到的 BD 命令 ID。
pub type TiuIrqCallback = fn(seq_no: u32, bd_cmd_id: u32);

/// 阻塞等待 TDMA 中断的函数（由 OS glue 注入）。
///
/// driver core 自身没有调度能力，等待 TDMA 完成时需要一个能让出 CPU 的
/// 阻塞原语；OS glue 应注入一个实现：在给定超时（微秒）内等待硬件中断到达，
/// 期间睡眠让出 CPU（如基于 `WaitQueue`）。返回 `true` 表示中断已到达，
/// `false` 表示超时。未注入时 core 退化为忙等自旋。
///
/// 设计动机见 plan：SG2002 默认单核（`max-cpu-num = 1`），worker 线程
/// 必须在等待硬件期间真正睡眠让出 CPU，否则相机前处理与 TPU 推理无法重叠。
pub type WaitIrqFn = fn(timeout_us: u64) -> bool;

/// TPU 寄存器备份信息 (用于挂起/恢复)
#[derive(Debug, Clone, Copy, Default)]
pub struct TpuRegBackup {
    /// Snapshot of `TDMA_INT_MASK`, including pending interrupt status bits.
    pub tdma_int_mask: u32,
    /// Snapshot of `TDMA_SYNC_STATUS`, whose upper half holds the TDMA command ID.
    pub tdma_sync_status: u32,
    /// Snapshot of TIU descriptor-0 control and base-address word.
    pub tiu_ctrl_base_address: u32,

    /// Snapshot of `TDMA_ARRAYBASE0_L`, the low address word for array base 0.
    pub tdma_arraybase0_l: u32,
    /// Snapshot of `TDMA_ARRAYBASE1_L`, the low address word for array base 1.
    pub tdma_arraybase1_l: u32,
    /// Snapshot of `TDMA_ARRAYBASE2_L`, the low address word for array base 2.
    pub tdma_arraybase2_l: u32,
    /// Snapshot of `TDMA_ARRAYBASE3_L`, the low address word for array base 3.
    pub tdma_arraybase3_l: u32,
    /// Snapshot of `TDMA_ARRAYBASE4_L`, the low address word for array base 4.
    pub tdma_arraybase4_l: u32,
    /// Snapshot of `TDMA_ARRAYBASE5_L`, the low address word for array base 5.
    pub tdma_arraybase5_l: u32,
    /// Snapshot of `TDMA_ARRAYBASE6_L`, the low address word for array base 6.
    pub tdma_arraybase6_l: u32,
    /// Snapshot of `TDMA_ARRAYBASE7_L`, the low address word for array base 7.
    pub tdma_arraybase7_l: u32,
    /// Snapshot of `TDMA_ARRAYBASE0_H`, the high address word for array base 0.
    pub tdma_arraybase0_h: u32,
    /// Snapshot of `TDMA_ARRAYBASE1_H`, the high address word for array base 1.
    pub tdma_arraybase1_h: u32,

    /// Snapshot of `TDMA_DES_BASE`, the TDMA descriptor-buffer base address.
    pub tdma_des_base: u32,
    /// Snapshot of `TDMA_DEBUG_MODE`, the TDMA debug-mode control register.
    pub tdma_dbg_mode: u32,
    /// Snapshot of `TDMA_DCM_DISABLE`, the TDMA DCM-disable control register.
    pub tdma_dcm_disable: u32,
    /// Snapshot of `TDMA_CTRL`, including enable and descriptor-count fields.
    pub tdma_ctrl: u32,
}

/// TPU 运行时状态
#[derive(Debug, Clone, Copy, Default)]
pub struct TpuRuntimeState {
    /// 中断已收到标志
    pub irq_received: bool,
    /// 备份的寄存器值
    pub reg_backup: TpuRegBackup,
    /// 当前任务序列号
    pub current_seq_no: u32,
    /// TIU 中断回调
    pub tiu_irq_callback: Option<TiuIrqCallback>,
}

/// 启用 TPU PMU
pub fn pmu_enable(tdma: &TdmaRegs, pmubuf_addr_p: u64, pmubuf_size: u32, event: TpuPmuEvent) {
    // 右移 4 位
    let buf_addr = pmubuf_addr_p >> 4;
    let buf_size = (pmubuf_size as u64) >> 4;

    // 设置 buffer 起始地址和大小
    tdma.write(TPUPMU_BUFBASE, buf_addr as u32);
    tdma.write(TPUPMU_BUFSIZE, buf_size as u32);

    // 设置控制寄存器
    let mut reg_value: u32 = 0;
    reg_value |= 0x1; // enable
    reg_value |= 0x8; // enable_tpu
    reg_value |= 0x10; // enable_tdma
    reg_value |= (event as u32) << 5; // event type
    reg_value |= 0x3 << 8; // burst length = 16
    reg_value |= 0x1 << 10; // ring buffer mode
    reg_value &= !0xFFFF0000; // enable dcm

    tdma.write(TPUPMU_CTRL, reg_value);
}

/// 禁用 TPU PMU
pub fn pmu_disable(tdma: &TdmaRegs) {
    let reg_value = tdma.read(TPUPMU_CTRL);
    tdma.write(TPUPMU_CTRL, reg_value & !0x1);
}

/// 重新同步命令 ID
pub fn resync_cmd_id(tdma: &TdmaRegs, tiu: &TiuRegs) {
    tiu.reset_id();
    tdma.reset_sync_id();
}

/// 处理 TDMA 中断
///
/// 返回是否有错误发生
pub fn handle_tdma_irq(tdma: &TdmaRegs, tiu: &TiuRegs, state: &mut TpuRuntimeState) -> bool {
    let reg_value = tdma.read(super::tdma::TDMA_INT_MASK);
    let int_status = (reg_value >> 16) & !super::tdma::TDMA_MASK_INIT;

    let has_error =
        int_status != super::tdma::TDMA_INT_EOD && int_status != super::tdma::TDMA_INT_EOPMU;

    // 清除中断
    tdma.clear_interrupt();

    // 保存状态
    state.reg_backup.tdma_int_mask = tdma.read(super::tdma::TDMA_INT_MASK);
    state.reg_backup.tdma_sync_status = tdma.read(super::tdma::TDMA_SYNC_STATUS);
    state.reg_backup.tiu_ctrl_base_address = tiu.read_bd_ctrl(0);

    state.irq_received = true;

    has_error
}

/// 轮询等待命令完成
pub fn poll_cmdbuf_done(
    tiu: &TiuRegs,
    id_node: &CmdIdNode,
    state: &mut TpuRuntimeState,
    timeout_checker: impl Fn() -> bool,
) -> Result<(), TpuError> {
    // 检查 TDMA
    if id_node.tdma_cmd_id > 0 {
        let tdma_id = state.reg_backup.tdma_sync_status >> 16;
        if tdma_id < id_node.tdma_cmd_id {
            // return Err(TpuError::TdmaError(tdma_id));
        }
    }

    // 轮询 TIU
    if id_node.bd_cmd_id > 0 {
        loop {
            let reg_val = tiu.read_bd_ctrl(0);
            let current_id = (reg_val >> 6) & 0xFFFF;
            let int_flag = (reg_val & (1 << 1)) != 0;

            if current_id >= id_node.bd_cmd_id && int_flag {
                if let Some(callback) = state.tiu_irq_callback {
                    callback(state.current_seq_no, current_id);
                }
                // 清除中断
                tiu.write_bd_ctrl(0, reg_val | (1 << 1));
                break;
            }

            // 检查超时
            if timeout_checker() {
                return Err(TpuError::Timeout);
            }

            // CPU 放松 (让出执行权给其他任务)
            core::hint::spin_loop();
        }
    }

    Ok(())
}

/// 执行 DMA buffer
///
/// 这是核心执行函数，对应原 platform_run_dmabuf
///
/// # Safety
/// `dmabuf_vaddr` 必须指向一段大小至少为 `DmaHeader` 加上其声明的所有
/// CPU/TDMA/PMU 描述符的有效内存，且地址在调用期间保持有效。
/// Validates a TPU DMA buffer header and address range before programming hardware.
///
/// Rejects high array-base bits because `TdmaRegs::set_array_bases` writes zero
/// to `TDMA_ARRAYBASE0_H` / `TDMA_ARRAYBASE1_H` and has no high registers for
/// slots 2..=7, and rejects PMU ranges that overflow, leave the buffer, or
/// exceed the 36-bit shifted `TPUPMU_BUFBASE` register.
pub fn validate_dmabuf_submission(
    header: &DmaHeader,
    dmabuf_paddr: u64,
    dmabuf_len: Option<usize>,
) -> Result<(), TpuError> {
    if !header.is_valid() {
        return Err(TpuError::InvalidDmabuf);
    }
    if (dmabuf_paddr & (super::TPU_DMA_ALIGN as u64 - 1)) != 0 {
        return Err(TpuError::DmabufNotAligned);
    }
    if dmabuf_paddr > super::TPU_DMA_MAX_ADDR {
        return Err(TpuError::InvalidDmabuf);
    }
    let high_bases = [
        header.arraybase_0_h,
        header.arraybase_1_h,
        header.arraybase_2_h,
        header.arraybase_3_h,
        header.arraybase_4_h,
        header.arraybase_5_h,
        header.arraybase_6_h,
        header.arraybase_7_h,
    ];
    if high_bases.iter().any(|&high| high != 0) {
        return Err(TpuError::InvalidDmabuf);
    }
    if let Some(len) = dmabuf_len {
        let header_size = core::mem::size_of::<DmaHeader>();
        if len < header_size {
            return Err(TpuError::InvalidDmabuf);
        }
        let last_addr = dmabuf_paddr
            .checked_add((len - 1) as u64)
            .ok_or(TpuError::InvalidDmabuf)?;
        if last_addr > super::TPU_DMA_MAX_ADDR {
            return Err(TpuError::InvalidDmabuf);
        }
        if header.dmabuf_size != 0 && (header.dmabuf_size as usize) > len {
            return Err(TpuError::InvalidDmabuf);
        }
        let desc_bytes = (header.cpu_desc_count as usize)
            .checked_mul(core::mem::size_of::<CpuSyncDesc>())
            .and_then(|bytes| bytes.checked_add(header_size))
            .ok_or(TpuError::InvalidDmabuf)?;
        if desc_bytes > len {
            return Err(TpuError::InvalidDmabuf);
        }
    }
    if header.has_valid_pmu() {
        let pmu_end = header
            .pmubuf_offset
            .checked_add(header.pmubuf_size)
            .ok_or(TpuError::InvalidDmabuf)?;
        if header.dmabuf_size != 0 && pmu_end > header.dmabuf_size {
            return Err(TpuError::InvalidDmabuf);
        }
        if let Some(len) = dmabuf_len
            && (pmu_end as usize) > len
        {
            return Err(TpuError::InvalidDmabuf);
        }
        let pmubuf_addr = dmabuf_paddr
            .checked_add(header.pmubuf_offset as u64)
            .ok_or(TpuError::PmuBufferNotAligned)?;
        if (pmubuf_addr >> 4) > u32::MAX as u64 {
            return Err(TpuError::InvalidDmabuf);
        }
    }
    Ok(())
}

pub unsafe fn run_dmabuf(
    tdma: &TdmaRegs,
    tiu: &TiuRegs,
    dmabuf_vaddr: *const u8,
    dmabuf_paddr: u64,
    state: &mut TpuRuntimeState,
    wait_irq: impl Fn() -> Result<(), TpuError>,
    timeout_checker: impl Fn() -> bool,
) -> Result<(), TpuError> {
    // SAFETY: Caller guarantees `dmabuf_vaddr` covers the descriptor buffer.
    unsafe {
        run_dmabuf_with_len(
            tdma,
            tiu,
            dmabuf_vaddr,
            dmabuf_paddr,
            None,
            state,
            wait_irq,
            timeout_checker,
        )
    }
}

/// Runs a validated TPU DMA buffer whose total mapped length may be checked.
///
/// # Safety
///
/// `dmabuf_vaddr` and `dmabuf_paddr` must refer to the same live DMA buffer
/// containing valid header and descriptor entries for the duration of execution.
pub unsafe fn run_dmabuf_with_len(
    tdma: &TdmaRegs,
    tiu: &TiuRegs,
    dmabuf_vaddr: *const u8,
    dmabuf_paddr: u64,
    dmabuf_len: Option<usize>,
    state: &mut TpuRuntimeState,
    wait_irq: impl Fn() -> Result<(), TpuError>,
    timeout_checker: impl Fn() -> bool,
) -> Result<(), TpuError> {
    if let Some(len) = dmabuf_len
        && len < core::mem::size_of::<DmaHeader>()
    {
        return Err(TpuError::InvalidDmabuf);
    }
    // 解析 header
    let header = unsafe { &*(dmabuf_vaddr as *const DmaHeader) };
    validate_dmabuf_submission(header, dmabuf_paddr, dmabuf_len)?;

    // 重置状态
    state.irq_received = false;

    // 设置 array base
    tdma.set_array_bases(header);

    // 检查是否启用 PMU
    let pmu_enabled = header.has_valid_pmu();
    let pmubuf_addr = dmabuf_paddr + header.pmubuf_offset as u64;

    if pmu_enabled {
        pmu_enable(
            tdma,
            pmubuf_addr,
            header.pmubuf_size,
            TpuPmuEvent::TdmaBandwidth,
        );
    }

    // 获取 CPU 描述符指针
    let desc_base =
        unsafe { dmabuf_vaddr.add(core::mem::size_of::<DmaHeader>()) as *const CpuSyncDesc };

    // 遍历所有 CPU 描述符
    for i in 0..header.cpu_desc_count {
        let desc = unsafe { &*desc_base.add(i as usize) };

        let bd_num = (desc.num_bd & 0xFFFF) as u32;
        let tdma_num = (desc.num_gdma & 0xFFFF) as u32;
        let bd_offset = desc.offset_bd;
        let tdma_offset = desc.offset_gdma;

        // 重置命令 ID
        resync_cmd_id(tdma, tiu);
        state.irq_received = false;

        let id_node = CmdIdNode {
            bd_cmd_id: bd_num,
            tdma_cmd_id: tdma_num,
        };

        // 启动 TIU
        if bd_num > 0 {
            tiu.fire_descriptor(bd_offset as u64, bd_num);
        }

        // 启动 TDMA
        if tdma_num > 0 {
            tdma.fire_descriptor(tdma_offset as u64, tdma_num);
        }

        // 等待 TDMA 完成
        if tdma_num > 0 {
            wait_irq()?;
        }

        // 检查完成状态
        poll_cmdbuf_done(tiu, &id_node, state, &timeout_checker)?;
    }

    // 禁用 PMU
    if pmu_enabled {
        state.irq_received = false;
        pmu_disable(tdma);
        wait_irq()?;
    }

    Ok(())
}

/// 备份 TPU 寄存器 (挂起时使用)
pub fn backup_registers(tdma: &TdmaRegs, tiu: &TiuRegs, backup: &mut TpuRegBackup) {
    use super::tdma::*;

    backup.tdma_int_mask = tdma.read(TDMA_INT_MASK);
    backup.tdma_sync_status = tdma.read(TDMA_SYNC_STATUS);
    backup.tiu_ctrl_base_address = tiu.read_bd_ctrl(0);

    backup.tdma_arraybase0_l = tdma.read(TDMA_ARRAYBASE0_L);
    backup.tdma_arraybase1_l = tdma.read(TDMA_ARRAYBASE1_L);
    backup.tdma_arraybase2_l = tdma.read(TDMA_ARRAYBASE2_L);
    backup.tdma_arraybase3_l = tdma.read(TDMA_ARRAYBASE3_L);
    backup.tdma_arraybase4_l = tdma.read(TDMA_ARRAYBASE4_L);
    backup.tdma_arraybase5_l = tdma.read(TDMA_ARRAYBASE5_L);
    backup.tdma_arraybase6_l = tdma.read(TDMA_ARRAYBASE6_L);
    backup.tdma_arraybase7_l = tdma.read(TDMA_ARRAYBASE7_L);
    backup.tdma_arraybase0_h = tdma.read(TDMA_ARRAYBASE0_H);
    backup.tdma_arraybase1_h = tdma.read(TDMA_ARRAYBASE1_H);

    backup.tdma_des_base = tdma.read(TDMA_DES_BASE);
    backup.tdma_dbg_mode = tdma.read(TDMA_DEBUG_MODE);
    backup.tdma_dcm_disable = tdma.read(TDMA_DCM_DISABLE);
    backup.tdma_ctrl = tdma.read(TDMA_CTRL);
}

/// 恢复 TPU 寄存器 (恢复时使用)
pub fn restore_registers(tdma: &TdmaRegs, tiu: &TiuRegs, backup: &TpuRegBackup) {
    use super::tdma::*;

    tdma.write(TDMA_INT_MASK, backup.tdma_int_mask);
    tdma.write(TDMA_SYNC_STATUS, backup.tdma_sync_status);
    tiu.write_bd_ctrl(0, backup.tiu_ctrl_base_address);

    tdma.write(TDMA_ARRAYBASE0_L, backup.tdma_arraybase0_l);
    tdma.write(TDMA_ARRAYBASE1_L, backup.tdma_arraybase1_l);
    tdma.write(TDMA_ARRAYBASE2_L, backup.tdma_arraybase2_l);
    tdma.write(TDMA_ARRAYBASE3_L, backup.tdma_arraybase3_l);
    tdma.write(TDMA_ARRAYBASE4_L, backup.tdma_arraybase4_l);
    tdma.write(TDMA_ARRAYBASE5_L, backup.tdma_arraybase5_l);
    tdma.write(TDMA_ARRAYBASE6_L, backup.tdma_arraybase6_l);
    tdma.write(TDMA_ARRAYBASE7_L, backup.tdma_arraybase7_l);
    tdma.write(TDMA_ARRAYBASE0_H, backup.tdma_arraybase0_h);
    tdma.write(TDMA_ARRAYBASE1_H, backup.tdma_arraybase1_h);

    tdma.write(TDMA_DES_BASE, backup.tdma_des_base);
    tdma.write(TDMA_DEBUG_MODE, backup.tdma_dbg_mode);
    tdma.write(TDMA_DCM_DISABLE, backup.tdma_dcm_disable);
}

#[cfg(test)]
mod tests {
    use core::mem::size_of;

    use super::{TpuError, validate_dmabuf_submission};
    use crate::tpu::{
        TPU_DMABUF_HEADER_M,
        types::{CpuSyncDesc, DmaHeader},
    };

    fn valid_header() -> DmaHeader {
        DmaHeader {
            dmabuf_magic_m: TPU_DMABUF_HEADER_M,
            dmabuf_magic_s: 0,
            dmabuf_size: 4096,
            cpu_desc_count: 1,
            bd_desc_count: 0,
            tdma_desc_count: 0,
            tpu_clk_rate: 0,
            pmubuf_size: 0x100,
            pmubuf_offset: 0x200,
            arraybase_0_l: 0x8000_0000,
            arraybase_0_h: 0,
            arraybase_1_l: 0,
            arraybase_1_h: 0,
            arraybase_2_l: 0,
            arraybase_2_h: 0,
            arraybase_3_l: 0,
            arraybase_3_h: 0,
            arraybase_4_l: 0,
            arraybase_4_h: 0,
            arraybase_5_l: 0,
            arraybase_5_h: 0,
            arraybase_6_l: 0,
            arraybase_6_h: 0,
            arraybase_7_l: 0,
            arraybase_7_h: 0,
            reserved: [0; 8],
        }
    }

    #[test]
    fn rejects_unaligned_and_above_32bit_dmabuf_addresses() {
        let header = valid_header();
        assert_eq!(
            validate_dmabuf_submission(&header, 0x8000_0000, Some(4096)),
            Ok(())
        );
        assert_eq!(
            validate_dmabuf_submission(&header, 0x8000_0100, Some(4096)),
            Err(TpuError::DmabufNotAligned)
        );
        assert_eq!(
            validate_dmabuf_submission(&header, 1u64 << 32, Some(4096)),
            Err(TpuError::InvalidDmabuf)
        );
        assert_eq!(
            validate_dmabuf_submission(&header, 0xffff_f000, Some(8192)),
            Err(TpuError::InvalidDmabuf)
        );
    }

    #[test]
    fn rejects_nonzero_arraybase_high_words() {
        let mut header = valid_header();
        header.arraybase_0_h = 1;
        assert_eq!(
            validate_dmabuf_submission(&header, 0x8000_0000, Some(4096)),
            Err(TpuError::InvalidDmabuf)
        );
        header.arraybase_0_h = 0;
        header.arraybase_7_h = 1;
        assert_eq!(
            validate_dmabuf_submission(&header, 0x8000_0000, Some(4096)),
            Err(TpuError::InvalidDmabuf)
        );
    }

    #[test]
    fn rejects_pmu_and_desc_bounds_violations() {
        let mut header = valid_header();
        header.pmubuf_offset = u32::MAX & !0xF;
        header.pmubuf_size = 0x20;
        assert_eq!(
            validate_dmabuf_submission(&header, 0x8000_0000, Some(4096)),
            Err(TpuError::InvalidDmabuf)
        );

        let mut header = valid_header();
        header.pmubuf_offset = 0xF00;
        header.pmubuf_size = 0x200;
        assert_eq!(
            validate_dmabuf_submission(&header, 0x8000_0000, Some(4096)),
            Err(TpuError::InvalidDmabuf)
        );

        let mut header = valid_header();
        header.cpu_desc_count = 100;
        assert_eq!(
            validate_dmabuf_submission(
                &header,
                0x8000_0000,
                Some(size_of::<DmaHeader>() + size_of::<CpuSyncDesc>())
            ),
            Err(TpuError::InvalidDmabuf)
        );
    }
}
