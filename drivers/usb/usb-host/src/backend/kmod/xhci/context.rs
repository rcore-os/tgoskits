use alloc::vec::Vec;

use bytemuck::{Pod, Zeroable};
use dma_api::{CoherentArray, CoherentBox, ContiguousArray, DmaDirection};
use xhci::context::{
    DeviceHandler, EndpointHandler, InputControlHandler, InputHandler, SlotHandler,
};

use super::SlotId;
use crate::{err::*, osal::Kernel};

const NUM_ENDPOINT_CONTEXTS: usize = 31;

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Pod, Zeroable)]
pub(crate) struct RawContextEntry<const WORDS: usize>([u32; WORDS]);

impl<const WORDS: usize> AsRef<[u32]> for RawContextEntry<WORDS> {
    fn as_ref(&self) -> &[u32] {
        &self.0
    }
}

impl<const WORDS: usize> AsMut<[u32]> for RawContextEntry<WORDS> {
    fn as_mut(&mut self) -> &mut [u32] {
        &mut self.0
    }
}

impl<const WORDS: usize> InputControlHandler for RawContextEntry<WORDS> {}
impl<const WORDS: usize> SlotHandler for RawContextEntry<WORDS> {}
impl<const WORDS: usize> EndpointHandler for RawContextEntry<WORDS> {}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Pod, Zeroable)]
pub(crate) struct RawDeviceContext32 {
    slot: RawContextEntry<8>,
    endpoints: [RawContextEntry<8>; NUM_ENDPOINT_CONTEXTS],
}

impl DeviceHandler for RawDeviceContext32 {
    fn slot(&self) -> &dyn SlotHandler {
        &self.slot
    }

    fn slot_mut(&mut self) -> &mut dyn SlotHandler {
        &mut self.slot
    }

    fn endpoint(&self, dci: usize) -> &dyn EndpointHandler {
        assert_dci(dci);
        &self.endpoints[dci - 1]
    }

    fn endpoint_mut(&mut self, dci: usize) -> &mut dyn EndpointHandler {
        assert_dci(dci);
        &mut self.endpoints[dci - 1]
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Pod, Zeroable)]
pub(crate) struct RawDeviceContext64 {
    slot: RawContextEntry<16>,
    endpoints: [RawContextEntry<16>; NUM_ENDPOINT_CONTEXTS],
}

impl DeviceHandler for RawDeviceContext64 {
    fn slot(&self) -> &dyn SlotHandler {
        &self.slot
    }

    fn slot_mut(&mut self) -> &mut dyn SlotHandler {
        &mut self.slot
    }

    fn endpoint(&self, dci: usize) -> &dyn EndpointHandler {
        assert_dci(dci);
        &self.endpoints[dci - 1]
    }

    fn endpoint_mut(&mut self, dci: usize) -> &mut dyn EndpointHandler {
        assert_dci(dci);
        &mut self.endpoints[dci - 1]
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Pod, Zeroable)]
pub(crate) struct RawInputContext32 {
    control: RawContextEntry<8>,
    device: RawDeviceContext32,
}

impl InputHandler for RawInputContext32 {
    fn control(&self) -> &dyn InputControlHandler {
        &self.control
    }

    fn control_mut(&mut self) -> &mut dyn InputControlHandler {
        &mut self.control
    }

    fn device(&self) -> &dyn DeviceHandler {
        &self.device
    }

    fn device_mut(&mut self) -> &mut dyn DeviceHandler {
        &mut self.device
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Pod, Zeroable)]
pub(crate) struct RawInputContext64 {
    control: RawContextEntry<16>,
    device: RawDeviceContext64,
}

impl InputHandler for RawInputContext64 {
    fn control(&self) -> &dyn InputControlHandler {
        &self.control
    }

    fn control_mut(&mut self) -> &mut dyn InputControlHandler {
        &mut self.control
    }

    fn device(&self) -> &dyn DeviceHandler {
        &self.device
    }

    fn device_mut(&mut self) -> &mut dyn DeviceHandler {
        &mut self.device
    }
}

const _: () = {
    assert_pod::<RawContextEntry<8>>();
    assert_pod::<RawContextEntry<16>>();
    assert_pod::<RawDeviceContext32>();
    assert_pod::<RawDeviceContext64>();
    assert_pod::<RawInputContext32>();
    assert_pod::<RawInputContext64>();

    assert!(core::mem::size_of::<RawDeviceContext32>() == 1024);
    assert!(core::mem::align_of::<RawDeviceContext32>() == 4);
    assert!(core::mem::offset_of!(RawDeviceContext32, slot) == 0);
    assert!(core::mem::offset_of!(RawDeviceContext32, endpoints) == 32);

    assert!(core::mem::size_of::<RawDeviceContext64>() == 2048);
    assert!(core::mem::align_of::<RawDeviceContext64>() == 4);
    assert!(core::mem::offset_of!(RawDeviceContext64, slot) == 0);
    assert!(core::mem::offset_of!(RawDeviceContext64, endpoints) == 64);

    assert!(core::mem::size_of::<RawInputContext32>() == 1056);
    assert!(core::mem::align_of::<RawInputContext32>() == 4);
    assert!(core::mem::offset_of!(RawInputContext32, control) == 0);
    assert!(core::mem::offset_of!(RawInputContext32, device) == 32);

    assert!(core::mem::size_of::<RawInputContext64>() == 2112);
    assert!(core::mem::align_of::<RawInputContext64>() == 4);
    assert!(core::mem::offset_of!(RawInputContext64, control) == 0);
    assert!(core::mem::offset_of!(RawInputContext64, device) == 64);
};

const fn assert_pod<T: Pod + Zeroable>() {}

fn assert_dci(dci: usize) {
    assert_ne!(
        dci, 0,
        "Call `DeviceHandler::slot` to get a handler of Slot Context."
    );
    assert!(dci <= NUM_ENDPOINT_CONTEXTS, "DCI must be less than 32.");
}

pub struct DeviceContextList {
    dcbaa: CoherentArray<u64>,
    max_slots: usize,
}

pub(crate) struct Context32 {
    out: CoherentBox<RawDeviceContext32>,
    input: CoherentBox<RawInputContext32>,
}

pub(crate) struct Context64 {
    out: CoherentBox<RawDeviceContext64>,
    input: CoherentBox<RawInputContext64>,
}
pub(crate) enum ContextData {
    Context32(Context32),
    Context64(Context64),
}

impl ContextData {
    pub fn new(is_64: bool, dma: &Kernel) -> core::result::Result<Self, HostError> {
        if is_64 {
            Ok(ContextData::Context64(Context64 {
                out: dma.coherent_box_zero_with_align(64)?,
                input: dma.coherent_box_zero_with_align(64)?,
            }))
        } else {
            Ok(ContextData::Context32(Context32 {
                out: dma.coherent_box_zero_with_align(64)?,
                input: dma.coherent_box_zero_with_align(64)?,
            }))
        }
    }

    pub fn with_empty_input<F>(&mut self, f: F)
    where
        F: FnOnce(&mut dyn InputHandler),
    {
        match self {
            ContextData::Context32(ctx) => {
                let mut input = RawInputContext32::zeroed();
                f(&mut input);
                ctx.input.write_cpu(input);
            }
            ContextData::Context64(ctx) => {
                let mut input = RawInputContext64::zeroed();
                f(&mut input);
                ctx.input.write_cpu(input);
            }
        }
    }

    pub fn with_input<F>(&mut self, f: F)
    where
        F: FnOnce(&mut dyn InputHandler),
    {
        match self {
            ContextData::Context32(ctx) => {
                let mut input = ctx.input.read_cpu();
                f(&mut input);
                ctx.input.write_cpu(input);
            }
            ContextData::Context64(ctx) => {
                let mut input = ctx.input.read_cpu();
                f(&mut input);
                ctx.input.write_cpu(input);
            }
        }
    }

    pub fn dcbaa(&self) -> u64 {
        match self {
            ContextData::Context32(ctx) => ctx.out.dma_addr(),
            ContextData::Context64(ctx) => ctx.out.dma_addr(),
        }
        .as_u64()
    }

    pub fn input_bus_addr(&self) -> u64 {
        match self {
            ContextData::Context32(ctx) => ctx.input.dma_addr(),
            ContextData::Context64(ctx) => ctx.input.dma_addr(),
        }
        .as_u64()
    }

    pub fn perper_change(&mut self) {
        self.with_input(|input| {
            let control_context = input.control_mut();
            for i in 0..32 {
                control_context.clear_add_context_flag(i);
                if i > 1 {
                    control_context.clear_drop_context_flag(i);
                }
            }
            control_context.set_add_context_flag(0);
        });
    }
}

impl DeviceContextList {
    pub fn new(max_slots: usize, dma: &Kernel) -> Result<Self> {
        let dcbaa = dma
            .coherent_array_zero_with_align(256, dma.page_size())
            .map_err(|_| USBError::NoMemory)?;
        Ok(Self { dcbaa, max_slots })
    }

    pub fn new_ctx(&mut self, slot_id: SlotId, is_64: bool, dma: &Kernel) -> Result<ContextData> {
        if slot_id.as_usize() > self.max_slots {
            Err(USBError::SlotLimitReached)?;
        }
        let ctx = ContextData::new(is_64, dma)?;
        self.dcbaa.set_cpu(slot_id.as_usize(), ctx.dcbaa());
        Ok(ctx)
    }

    pub(crate) fn bus_addr(&self) -> u64 {
        self.dcbaa.dma_addr().as_u64()
    }

    pub(crate) fn set_scratchpad_array(&mut self, bus_addr: u64) {
        self.dcbaa.set_cpu(0, bus_addr);
    }
}

pub struct ScratchpadBufferArray {
    entries: CoherentArray<u64>,
    _pages: Vec<ContiguousArray<u8>>,
}

impl ScratchpadBufferArray {
    pub fn new(entries: usize, dma: &Kernel) -> Result<Self> {
        let mut entries_vec = dma
            .coherent_array_zero_with_align(entries, 64)
            .map_err(|_| USBError::NoMemory)?;

        let mut pages: Vec<ContiguousArray<u8>> = Vec::with_capacity(entries_vec.len());
        for _ in 0..entries_vec.len() {
            let page = dma
                .contiguous_array_zero_with_align(
                    dma.page_size(),
                    dma.page_size(),
                    DmaDirection::Bidirectional,
                )
                .map_err(|_| USBError::NoMemory)?;
            page.prepare_for_device(0..page.bytes_len());
            pages.push(page);
        }

        // 将每个页面的地址写入到 entries 数组中
        for (i, page) in pages.iter().enumerate() {
            entries_vec.set_cpu(i, page.dma_addr().as_u64());
        }

        Ok(Self {
            entries: entries_vec,
            _pages: pages,
        })
    }

    pub fn bus_addr(&self) -> u64 {
        self.entries.dma_addr().as_u64()
    }
}

#[cfg(test)]
mod tests {
    use xhci::context::{EndpointType, Input32Byte, Input64Byte, InputHandler};

    use super::{RawDeviceContext32, RawDeviceContext64, RawInputContext32, RawInputContext64};

    #[test]
    fn xhci_raw_contexts_match_spec_layout_and_roundtrip_arbitrary_bytes() {
        let dirty_dev32 = [0xffu8; 1024];
        let dev32 = bytemuck::pod_read_unaligned::<RawDeviceContext32>(&dirty_dev32);
        assert_eq!(bytemuck::bytes_of(&dev32), &dirty_dev32);

        let dirty_dev64 = [0x5au8; 2048];
        let dev64 = bytemuck::pod_read_unaligned::<RawDeviceContext64>(&dirty_dev64);
        assert_eq!(bytemuck::bytes_of(&dev64), &dirty_dev64);

        let dirty_in32 = [0xa5u8; 1056];
        let in32 = bytemuck::pod_read_unaligned::<RawInputContext32>(&dirty_in32);
        assert_eq!(bytemuck::bytes_of(&in32), &dirty_in32);

        let dirty_in64 = [0x3cu8; 2112];
        let in64 = bytemuck::pod_read_unaligned::<RawInputContext64>(&dirty_in64);
        assert_eq!(bytemuck::bytes_of(&in64), &dirty_in64);
    }

    #[test]
    fn xhci_raw_input_contexts_match_external_handler_encoding() {
        let mut local32: RawInputContext32 = bytemuck::Zeroable::zeroed();
        let mut ext32 = Input32Byte::new_32byte();
        populate_sample_input(&mut local32);
        populate_sample_input(&mut ext32);
        assert_input_parity(&local32, &ext32);

        let mut local64: RawInputContext64 = bytemuck::Zeroable::zeroed();
        let mut ext64 = Input64Byte::new_64byte();
        populate_sample_input(&mut local64);
        populate_sample_input(&mut ext64);
        assert_input_parity(&local64, &ext64);
    }

    fn populate_sample_input(input: &mut dyn InputHandler) {
        let ctrl = input.control_mut();
        ctrl.set_add_context_flag(0);
        ctrl.set_add_context_flag(1);
        ctrl.set_drop_context_flag(3);
        ctrl.set_configuration_value(2);
        ctrl.set_interface_number(1);
        ctrl.set_alternate_setting(4);

        let slot = input.device_mut().slot_mut();
        slot.set_route_string(0x12345);
        slot.set_speed(3);
        slot.set_multi_tt();
        slot.set_hub();
        slot.set_context_entries(5);
        slot.set_root_hub_port_number(2);
        slot.set_number_of_ports(4);
        slot.set_parent_hub_slot_id(1);
        slot.set_parent_port_number(3);
        slot.set_tt_think_time(2);

        let ep = input.device_mut().endpoint_mut(3);
        ep.set_interval(6);
        ep.set_endpoint_type(EndpointType::BulkIn);
        ep.set_max_packet_size(512);
        ep.set_error_count(3);
        ep.set_average_trb_length(1024);
        ep.set_tr_dequeue_pointer(0x0012_3400);
        ep.set_dequeue_cycle_state();
    }

    fn assert_input_parity(local: &dyn InputHandler, external: &dyn InputHandler) {
        assert_eq!(local.control().as_ref(), external.control().as_ref());
        assert_eq!(
            local.device().slot().as_ref(),
            external.device().slot().as_ref()
        );
        for dci in 1..=31 {
            assert_eq!(
                local.device().endpoint(dci).as_ref(),
                external.device().endpoint(dci).as_ref()
            );
        }
    }
}
