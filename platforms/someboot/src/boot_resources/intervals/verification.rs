//! Kani harnesses for the bounded boot-resource arena.
//!
//! Behind `#[cfg(kani)]`, so only `cargo kani` compiles these proofs. The
//! harnesses compare the production array and interval operations with an
//! independent mathematical model over widened integers and a separately
//! tracked live set. They do not touch real physical addresses, firmware
//! services or borrowed bytes.

use super::{BootResourceArena, Slot};
use crate::boot_resources::{
    AllocationSnapshot, MAX_ALLOCATIONS, MAX_RESOURCES, PAGE_SIZE, PhysicalRange, ResourceError,
    ResourceId, ResourceSnapshot,
};

const MAX_INITIAL_RESOURCES: usize = 2;
const MAX_INITIAL_LIVE: usize = 2;
const MAX_SEQUENCE_STEPS: usize = 3;
const MAX_PAGES: u64 = 8;
const MAX_EXPLORED_LIVE: usize = MAX_INITIAL_LIVE + MAX_SEQUENCE_STEPS;

const fn occupied_slots() -> [Slot; MAX_ALLOCATIONS] {
    let mut slots = [Slot {
        allocation: AllocationSnapshot {
            resource_id: 0,
            range: PhysicalRange { start: 0, len: 0 },
        },
        generation: 0,
    }; MAX_ALLOCATIONS];
    let mut i = 0usize;
    while i < MAX_ALLOCATIONS {
        slots[i] = Slot {
            allocation: AllocationSnapshot {
                resource_id: 2,
                range: PhysicalRange {
                    start: 0x10_0000 + (i as u64) * PAGE_SIZE,
                    len: PAGE_SIZE,
                },
            },
            generation: 1,
        };
        i += 1;
    }
    slots
}

const fn eight_resources() -> [ResourceSnapshot; MAX_RESOURCES] {
    let mut resources = [ResourceSnapshot {
        id: 0,
        range: PhysicalRange { start: 0, len: 0 },
        initialized: 0,
    }; MAX_RESOURCES];
    let mut i = 0usize;
    while i < MAX_RESOURCES {
        resources[i] = ResourceSnapshot {
            id: (i as u64) + 1,
            range: PhysicalRange {
                start: ((i as u64) + 1) * 2 * PAGE_SIZE,
                len: PAGE_SIZE,
            },
            initialized: 0,
        };
        i += 1;
    }
    resources
}

const OCCUPIED_SLOTS: [Slot; MAX_ALLOCATIONS] = occupied_slots();
const EIGHT_RESOURCES: [ResourceSnapshot; MAX_RESOURCES] = eight_resources();
const EMPTY_ALLOCATION: AllocationSnapshot = AllocationSnapshot {
    resource_id: 0,
    range: PhysicalRange { start: 0, len: 0 },
};
const EMPTY_RESOURCE: ResourceSnapshot = ResourceSnapshot {
    id: 0,
    range: PhysicalRange { start: 0, len: 0 },
    initialized: 0,
};
const EMPTY_SLOT: Slot = Slot {
    allocation: EMPTY_ALLOCATION,
    generation: 0,
};
const EMPTY_SLOTS: [Slot; MAX_ALLOCATIONS] = [EMPTY_SLOT; MAX_ALLOCATIONS];
const EMPTY_RESOURCES: [ResourceSnapshot; MAX_RESOURCES] = [EMPTY_RESOURCE; MAX_RESOURCES];

macro_rules! resources_literal {
    ($first:expr, $second:expr) => {
        [
            $first,
            $second,
            EMPTY_RESOURCE,
            EMPTY_RESOURCE,
            EMPTY_RESOURCE,
            EMPTY_RESOURCE,
            EMPTY_RESOURCE,
            EMPTY_RESOURCE,
        ]
    };
}

macro_rules! slots_literal {
    ($first:expr, $second:expr) => {
        [
            $first, $second, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT, EMPTY_SLOT,
            EMPTY_SLOT, EMPTY_SLOT,
        ]
    };
}

const fn resources_with(id: u64, start: u64, len: u64) -> [ResourceSnapshot; MAX_RESOURCES] {
    let mut resources = EMPTY_RESOURCES;
    resources[0] = ResourceSnapshot {
        id,
        range: PhysicalRange { start, len },
        initialized: 0,
    };
    resources
}

const FULL_RESOURCES: [ResourceSnapshot; MAX_RESOURCES] = resources_with(1, 0x20_0000, PAGE_SIZE);
const NEAR_RESOURCES: [ResourceSnapshot; MAX_RESOURCES] =
    resources_with(1, PAGE_SIZE, MAX_PAGES * PAGE_SIZE);

macro_rules! empty_arena {
    () => {
        BootResourceArena {
            resources: EMPTY_RESOURCES,
            slots: EMPTY_SLOTS,
            generation: 0,
        }
    };
}

fn range_end_model(range: PhysicalRange) -> u128 {
    range.start as u128 + range.len as u128
}

fn range_valid_model(range: PhysicalRange) -> bool {
    range.start != 0 && range.len != 0 && range_end_model(range) <= u64::MAX as u128
}

fn range_overlaps_model(a: PhysicalRange, b: PhysicalRange) -> bool {
    range_valid_model(a)
        && range_valid_model(b)
        && (a.start as u128) < range_end_model(b)
        && (b.start as u128) < range_end_model(a)
}

fn page_aligned(value: u64) -> bool {
    (value & (PAGE_SIZE - 1)) == 0
}

fn same_range(a: PhysicalRange, b: PhysicalRange) -> bool {
    a.start == b.start && a.len == b.len
}

fn same_allocation(a: AllocationSnapshot, b: AllocationSnapshot) -> bool {
    a.resource_id == b.resource_id && same_range(a.range, b.range)
}

fn same_resource(a: ResourceSnapshot, b: ResourceSnapshot) -> bool {
    a.id == b.id && same_range(a.range, b.range) && a.initialized == b.initialized
}

fn resource_valid_model(resource: ResourceSnapshot) -> bool {
    resource.id != 0
        && range_valid_model(resource.range)
        && page_aligned(resource.range.start)
        && page_aligned(resource.range.len)
        && resource.initialized <= resource.range.len
}

fn live_valid_model(allocation: AllocationSnapshot) -> bool {
    allocation.resource_id != 0
        && range_valid_model(allocation.range)
        && page_aligned(allocation.range.start)
        && page_aligned(allocation.range.len)
}

#[derive(Clone, Copy)]
struct ModelLive {
    slot: usize,
    allocation: AllocationSnapshot,
    generation: u64,
    inherited: bool,
}

impl ModelLive {
    const EMPTY: Self = Self {
        slot: 0,
        allocation: AllocationSnapshot {
            resource_id: 0,
            range: PhysicalRange { start: 0, len: 0 },
        },
        generation: 0,
        inherited: false,
    };
}

struct ModelState {
    resources: [ResourceSnapshot; MAX_RESOURCES],
    generation: u64,
    live: [ModelLive; MAX_EXPLORED_LIVE],
    live_count: usize,
}

#[derive(Clone, Copy)]
struct RestoreModel {
    resources: [ResourceSnapshot; MAX_RESOURCES],
    live: [ModelLive; MAX_EXPLORED_LIVE],
    live_count: usize,
    generation: u64,
}

fn model_restore(
    old_generation: u64,
    resources: &[ResourceSnapshot],
    live: &[AllocationSnapshot],
) -> Result<RestoreModel, ResourceError> {
    if resources.len() > MAX_RESOURCES || live.len() > MAX_ALLOCATIONS {
        return Err(ResourceError::Capacity);
    }
    let mut expected = RestoreModel {
        resources: [ResourceSnapshot::default(); MAX_RESOURCES],
        live: [ModelLive::EMPTY; MAX_EXPLORED_LIVE],
        live_count: 0,
        generation: old_generation,
    };
    for i in 0..MAX_INITIAL_RESOURCES {
        if i >= resources.len() {
            break;
        }
        let resource = resources[i];
        if !resource_valid_model(resource) {
            return Err(ResourceError::InvalidSnapshot);
        }
        for j in 0..MAX_INITIAL_RESOURCES {
            if j >= i {
                break;
            }
            let previous = resources[j];
            if previous.id == resource.id || range_overlaps_model(previous.range, resource.range) {
                return Err(ResourceError::Overlap);
            }
        }
        expected.resources[i] = resource;
    }
    for i in 0..MAX_INITIAL_LIVE {
        if i >= live.len() {
            break;
        }
        let allocation = live[i];
        if !live_valid_model(allocation) {
            return Err(ResourceError::InvalidSnapshot);
        }
        for resource_index in 0..MAX_INITIAL_RESOURCES {
            if resource_index >= resources.len() {
                break;
            }
            let resource = resources[resource_index];
            if resource.id == allocation.resource_id
                && range_overlaps_model(resource.range, allocation.range)
                && (allocation.range.start as u128)
                    < (resource.range.start as u128 + resource.initialized as u128)
            {
                return Err(ResourceError::InvalidSnapshot);
            }
        }
        for j in 0..MAX_INITIAL_LIVE {
            if j >= i {
                break;
            }
            if range_overlaps_model(expected.live[j].allocation.range, allocation.range) {
                return Err(ResourceError::Overlap);
            }
        }
        let generation = old_generation as u128 + i as u128 + 1;
        if generation > u64::MAX as u128 {
            return Err(ResourceError::Capacity);
        }
        expected.live[i] = ModelLive {
            slot: i,
            allocation,
            generation: generation as u64,
            inherited: true,
        };
    }
    let final_generation = old_generation as u128 + live.len() as u128;
    if final_generation > u64::MAX as u128 {
        return Err(ResourceError::Capacity);
    }
    expected.live_count = live.len();
    expected.generation = final_generation as u64;
    Ok(expected)
}

fn model_live_overlaps(model: &ModelState, range: PhysicalRange) -> bool {
    for i in 0..MAX_EXPLORED_LIVE {
        if i >= model.live_count {
            break;
        }
        if range_overlaps_model(model.live[i].allocation.range, range) {
            return true;
        }
    }
    false
}

fn first_free_slot_model(model: &ModelState) -> usize {
    for candidate in 0..=MAX_EXPLORED_LIVE {
        let mut used = false;
        for i in 0..MAX_EXPLORED_LIVE {
            if i >= model.live_count {
                break;
            }
            if model.live[i].slot == candidate {
                used = true;
            }
        }
        if !used {
            return candidate;
        }
    }
    MAX_EXPLORED_LIVE + 1
}

fn model_allocate(
    model: &mut ModelState,
    id: u64,
    bytes: u64,
    alignment: u64,
) -> Result<(PhysicalRange, usize, u64), ResourceError> {
    if id == 0 || bytes == 0 || !alignment.is_power_of_two() {
        return Err(ResourceError::InvalidRequest);
    }
    let page_mask = PAGE_SIZE as u128 - 1;
    let rounded_u128 = (bytes as u128 + page_mask) & !page_mask;
    if rounded_u128 > u64::MAX as u128 {
        return Err(ResourceError::Capacity);
    }
    let rounded = rounded_u128 as u64;
    let mut resource_index = None;
    for i in 0..MAX_RESOURCES {
        if model.resources[i].id == id {
            resource_index = Some(i);
            break;
        }
    }
    let resource = match resource_index {
        Some(index) => model.resources[index],
        None => return Err(ResourceError::Unavailable),
    };
    // Domain invariant: every reachable arena comes from the bounded restore
    // inputs (valid layouts, at most eight pages per resource).
    kani::assume(resource_valid_model(resource));
    kani::assume(resource.range.len <= MAX_PAGES * PAGE_SIZE);
    let step = alignment.max(PAGE_SIZE) as u128;
    let align_mask = step - 1;
    let low = resource.range.start as u128 + resource.initialized as u128;
    let high = range_end_model(resource.range);
    let mut candidate = (low + align_mask) & !align_mask;
    let mut found = None;
    for _ in 0..=MAX_PAGES {
        if candidate + rounded_u128 > high {
            break;
        }
        let range = PhysicalRange {
            start: candidate as u64,
            len: rounded,
        };
        if !model_live_overlaps(model, range) {
            found = Some(range);
            break;
        }
        candidate += step;
    }
    let range = match found {
        Some(range) => range,
        None => return Err(ResourceError::Capacity),
    };
    if model.live_count >= MAX_ALLOCATIONS || model.generation == u64::MAX {
        return Err(ResourceError::Capacity);
    }
    let slot = first_free_slot_model(model);
    let generation = model.generation + 1;
    let index = model.live_count;
    assert!(index < MAX_EXPLORED_LIVE);
    model.live[index] = ModelLive {
        slot,
        allocation: AllocationSnapshot {
            resource_id: id,
            range,
        },
        generation,
        inherited: false,
    };
    model.live_count += 1;
    model.generation = generation;
    Ok((range, slot, generation))
}

fn model_release(
    model: &mut ModelState,
    index: usize,
    generation: u64,
) -> Result<(), ResourceError> {
    if index >= MAX_ALLOCATIONS {
        return Err(ResourceError::InvalidSnapshot);
    }
    let mut found = None;
    for i in 0..MAX_EXPLORED_LIVE {
        if i >= model.live_count {
            break;
        }
        if model.live[i].slot == index {
            found = Some(i);
            break;
        }
    }
    let position = match found {
        Some(position) => position,
        None => return Err(ResourceError::InvalidSnapshot),
    };
    if model.live[position].generation != generation {
        return Err(ResourceError::InvalidSnapshot);
    }
    for i in 0..MAX_EXPLORED_LIVE - 1 {
        if i >= position && i + 1 < model.live_count {
            model.live[i] = model.live[i + 1];
        }
    }
    model.live_count -= 1;
    model.live[model.live_count] = ModelLive::EMPTY;
    Ok(())
}

struct RetireModel {
    returned: Option<PhysicalRange>,
    removed_slot: Option<usize>,
}

fn model_retire(model: &mut ModelState, range: PhysicalRange) -> RetireModel {
    let mut found = None;
    for i in 0..MAX_EXPLORED_LIVE {
        if i >= model.live_count {
            break;
        }
        if same_range(model.live[i].allocation.range, range) {
            found = Some(i);
            break;
        }
    }
    let position = match found {
        Some(position) => position,
        None => {
            return RetireModel {
                returned: None,
                removed_slot: None,
            };
        }
    };
    let allocation = model.live[position].allocation;
    let removed_slot = Some(model.live[position].slot);
    for i in 0..MAX_EXPLORED_LIVE - 1 {
        if i >= position && i + 1 < model.live_count {
            model.live[i] = model.live[i + 1];
        }
    }
    model.live_count -= 1;
    model.live[model.live_count] = ModelLive::EMPTY;
    let mut returned = None;
    for resource in model.resources.iter() {
        if resource.id == allocation.resource_id {
            returned = Some(resource.range);
            break;
        }
    }
    RetireModel {
        returned,
        removed_slot,
    }
}

#[derive(Clone, Copy)]
struct ArenaState {
    resources: [ResourceSnapshot; MAX_RESOURCES],
    slots: [Slot; MAX_ALLOCATIONS],
    generation: u64,
}

impl ArenaState {
    fn capture(arena: &BootResourceArena) -> Self {
        Self {
            resources: arena.resources,
            slots: arena.slots,
            generation: arena.generation,
        }
    }
}

fn assert_same_state(before: &ArenaState, arena: &BootResourceArena) {
    let mut same = before.generation == arena.generation;
    let mut index = 0;
    while index < MAX_RESOURCES {
        same &= same_resource(before.resources[index], arena.resources[index]);
        index += 1;
    }
    index = 0;
    while index < MAX_ALLOCATIONS {
        same &= same_allocation(
            before.slots[index].allocation,
            arena.slots[index].allocation,
        ) & (before.slots[index].generation == arena.slots[index].generation);
        index += 1;
    }
    assert!(same);
}

fn assert_allocated_only(
    before: &ArenaState,
    arena: &BootResourceArena,
    slot_index: usize,
    allocation: AllocationSnapshot,
    generation: u64,
) {
    let mut same = (before.generation < u64::MAX)
        & (arena.generation as u128 == before.generation as u128 + 1);
    let mut index = 0;
    while index < MAX_RESOURCES {
        same &= same_resource(before.resources[index], arena.resources[index]);
        index += 1;
    }
    index = 0;
    while index < MAX_ALLOCATIONS {
        let target = index == slot_index;
        let unchanged = same_allocation(
            before.slots[index].allocation,
            arena.slots[index].allocation,
        ) & (before.slots[index].generation == arena.slots[index].generation);
        let changed = same_allocation(allocation, arena.slots[index].allocation)
            & (generation == arena.slots[index].generation);
        same &= (!target & unchanged) | (target & changed);
        index += 1;
    }
    assert!(same);
}

fn assert_released_only(before: &ArenaState, arena: &BootResourceArena, slot_index: usize) {
    let mut same = before.generation == arena.generation;
    let mut index = 0;
    while index < MAX_RESOURCES {
        same &= same_resource(before.resources[index], arena.resources[index]);
        index += 1;
    }
    let cleared_allocation = AllocationSnapshot {
        resource_id: 0,
        range: PhysicalRange { start: 0, len: 0 },
    };
    index = 0;
    while index < MAX_ALLOCATIONS {
        let target = index == slot_index;
        let unchanged = same_allocation(
            before.slots[index].allocation,
            arena.slots[index].allocation,
        ) & (before.slots[index].generation == arena.slots[index].generation);
        let cleared = same_allocation(arena.slots[index].allocation, cleared_allocation)
            & (arena.slots[index].generation == before.slots[index].generation);
        same &= (!target & unchanged) | (target & cleared);
        index += 1;
    }
    assert!(same);
}

fn assert_restored_state(
    arena: &BootResourceArena,
    old_generation: u64,
    resources: &[ResourceSnapshot],
    live: &[AllocationSnapshot],
) {
    let final_generation = old_generation as u128 + live.len() as u128;
    let mut same =
        (final_generation <= u64::MAX as u128) & (arena.generation as u128 == final_generation);
    let empty_resource = ResourceSnapshot {
        id: 0,
        range: PhysicalRange { start: 0, len: 0 },
        initialized: 0,
    };
    let empty_allocation = AllocationSnapshot {
        resource_id: 0,
        range: PhysicalRange { start: 0, len: 0 },
    };
    let mut index = 0;
    while index < MAX_RESOURCES {
        let expected = if index < resources.len() {
            resources[index]
        } else {
            empty_resource
        };
        same &= same_resource(arena.resources[index], expected);
        index += 1;
    }
    let mut lane = 0;
    while lane < MAX_INITIAL_LIVE {
        if lane < live.len() {
            let expected_generation = old_generation as u128 + lane as u128 + 1;
            same &= (expected_generation <= u64::MAX as u128)
                & same_allocation(arena.slots[lane].allocation, live[lane])
                & (arena.slots[lane].generation as u128 == expected_generation);
        } else {
            same &= same_allocation(arena.slots[lane].allocation, empty_allocation)
                & (arena.slots[lane].generation == 0);
        }
        lane += 1;
    }
    while lane < MAX_ALLOCATIONS {
        same &= same_allocation(arena.slots[lane].allocation, empty_allocation)
            & (arena.slots[lane].generation == 0);
        lane += 1;
    }
    assert!(same);
}

fn apply_restore_model(model: &mut ModelState, restored: RestoreModel) {
    model.resources = restored.resources;
    model.live = restored.live;
    model.live_count = restored.live_count;
    model.generation = restored.generation;
}

struct RestoreInput {
    resources: [ResourceSnapshot; MAX_INITIAL_RESOURCES],
    resource_count: usize,
    live: [AllocationSnapshot; MAX_INITIAL_LIVE],
    live_count: usize,
}

impl RestoreInput {
    fn resources(&self) -> &[ResourceSnapshot] {
        &self.resources[..self.resource_count]
    }

    fn live(&self) -> &[AllocationSnapshot] {
        &self.live[..self.live_count]
    }
}

fn any_bounded_resource() -> ResourceSnapshot {
    let id: u64 = kani::any();
    let start: u64 = kani::any();
    let pages: u64 = kani::any();
    let initialized: u64 = kani::any();
    kani::assume(start != 0);
    kani::assume(page_aligned(start));
    kani::assume(pages >= 1 && pages <= MAX_PAGES);
    let len = pages * PAGE_SIZE;
    kani::assume(start <= u64::MAX - len);
    kani::assume(initialized <= len);
    ResourceSnapshot {
        id,
        range: PhysicalRange { start, len },
        initialized,
    }
}

fn any_bounded_live() -> AllocationSnapshot {
    let resource_id: u64 = kani::any();
    let start: u64 = kani::any();
    let pages: u64 = kani::any();
    kani::assume(start != 0);
    kani::assume(page_aligned(start));
    kani::assume(pages >= 1 && pages <= MAX_PAGES);
    let len = pages * PAGE_SIZE;
    kani::assume(start <= u64::MAX - len);
    AllocationSnapshot {
        resource_id,
        range: PhysicalRange { start, len },
    }
}

fn any_valid_restore_input() -> RestoreInput {
    let r0 = any_bounded_resource();
    let r1 = any_bounded_resource();
    let l0 = any_bounded_live();
    let l1 = any_bounded_live();
    let resource_count: u8 = kani::any();
    let live_count: u8 = kani::any();
    kani::assume(resource_count <= MAX_INITIAL_RESOURCES as u8);
    kani::assume(live_count <= MAX_INITIAL_LIVE as u8);
    kani::assume(bounded_restored_input_valid(
        resource_count,
        r0,
        r1,
        live_count,
        l0,
        l1,
    ));
    RestoreInput {
        resources: [r0, r1],
        resource_count: resource_count as usize,
        live: [l0, l1],
        live_count: live_count as usize,
    }
}

fn any_arbitrary_resource() -> ResourceSnapshot {
    ResourceSnapshot {
        id: kani::any(),
        range: PhysicalRange {
            start: kani::any(),
            len: kani::any(),
        },
        initialized: kani::any(),
    }
}

fn any_arbitrary_live() -> AllocationSnapshot {
    AllocationSnapshot {
        resource_id: kani::any(),
        range: PhysicalRange {
            start: kani::any(),
            len: kani::any(),
        },
    }
}

fn any_arbitrary_restore_input() -> RestoreInput {
    let resources = [any_arbitrary_resource(), any_arbitrary_resource()];
    let resource_count: usize = kani::any();
    kani::assume(resource_count <= MAX_INITIAL_RESOURCES);
    let live = [any_arbitrary_live(), any_arbitrary_live()];
    let live_count: usize = kani::any();
    kani::assume(live_count <= MAX_INITIAL_LIVE);
    RestoreInput {
        resources,
        resource_count,
        live,
        live_count,
    }
}

fn resources_valid_unique_disjoint(input: &RestoreInput) -> bool {
    match input.resource_count {
        0 => true,
        1 => resource_valid_model(input.resources[0]),
        2 => {
            let first = input.resources[0];
            let second = input.resources[1];
            resource_valid_model(first)
                && resource_valid_model(second)
                && first.id != second.id
                && !range_overlaps_model(first.range, second.range)
        }
        _ => false,
    }
}

fn live_layouts_valid(input: &RestoreInput) -> bool {
    match input.live_count {
        0 => true,
        1 => live_valid_model(input.live[0]),
        2 => live_valid_model(input.live[0]) && live_valid_model(input.live[1]),
        _ => false,
    }
}

fn live_conflicts_any_resource(live: AllocationSnapshot, input: &RestoreInput) -> bool {
    match input.resource_count {
        0 => false,
        1 => live_conflicts_with_resource(live, input.resources[0]),
        2 => {
            live_conflicts_with_resource(live, input.resources[0])
                || live_conflicts_with_resource(live, input.resources[1])
        }
        _ => false,
    }
}

fn live_has_prefix_conflict(input: &RestoreInput) -> bool {
    match input.live_count {
        0 => false,
        1 => live_conflicts_any_resource(input.live[0], input),
        2 => {
            live_conflicts_any_resource(input.live[0], input)
                || live_conflicts_any_resource(input.live[1], input)
        }
        _ => false,
    }
}

fn live_ranges_overlap(input: &RestoreInput) -> bool {
    input.live_count == 2 && range_overlaps_model(input.live[0].range, input.live[1].range)
}

fn assert_restore_rejected(
    arena: &mut BootResourceArena,
    model: &mut ModelState,
    before: &ArenaState,
    resources: &[ResourceSnapshot],
    live: &[AllocationSnapshot],
) {
    let actual = arena.restore(resources, live);
    let expected = model_restore(model.generation, resources, live);
    match (actual, expected) {
        (Err(actual), Err(expected)) => {
            assert_same_error(actual, expected);
            assert_same_state(before, arena);
        }
        _ => assert!(false),
    }
}

fn assert_restore_accepted(
    arena: &mut BootResourceArena,
    model: &mut ModelState,
    resources: &[ResourceSnapshot],
    live: &[AllocationSnapshot],
) {
    let actual = arena.restore(resources, live);
    if actual.is_err() {
        assert!(false);
        return;
    }
    let expected = match model_restore(model.generation, resources, live) {
        Ok(restored) => restored,
        Err(_) => {
            assert!(false);
            return;
        }
    };
    assert_restored_state(arena, model.generation, resources, live);
    apply_restore_model(model, expected);
}

fn dispatch_restore_rejected(
    arena: &mut BootResourceArena,
    model: &mut ModelState,
    before: &ArenaState,
    input: &RestoreInput,
) {
    match (input.resource_count, input.live_count) {
        (0, 0) => assert_restore_rejected(arena, model, before, &[], &[]),
        (0, 1) => assert_restore_rejected(arena, model, before, &[], &input.live[..1]),
        (0, 2) => assert_restore_rejected(arena, model, before, &[], &input.live[..2]),
        (1, 0) => assert_restore_rejected(arena, model, before, &input.resources[..1], &[]),
        (1, 1) => assert_restore_rejected(
            arena,
            model,
            before,
            &input.resources[..1],
            &input.live[..1],
        ),
        (1, 2) => assert_restore_rejected(
            arena,
            model,
            before,
            &input.resources[..1],
            &input.live[..2],
        ),
        (2, 0) => assert_restore_rejected(arena, model, before, &input.resources[..2], &[]),
        (2, 1) => assert_restore_rejected(
            arena,
            model,
            before,
            &input.resources[..2],
            &input.live[..1],
        ),
        (2, 2) => assert_restore_rejected(
            arena,
            model,
            before,
            &input.resources[..2],
            &input.live[..2],
        ),
        _ => assert!(false),
    }
}

fn dispatch_restore_accepted(
    arena: &mut BootResourceArena,
    model: &mut ModelState,
    input: &RestoreInput,
) {
    match (input.resource_count, input.live_count) {
        (0, 0) => assert_restore_accepted(arena, model, &[], &[]),
        (0, 1) => assert_restore_accepted(arena, model, &[], &input.live[..1]),
        (0, 2) => assert_restore_accepted(arena, model, &[], &input.live[..2]),
        (1, 0) => assert_restore_accepted(arena, model, &input.resources[..1], &[]),
        (1, 1) => assert_restore_accepted(arena, model, &input.resources[..1], &input.live[..1]),
        (1, 2) => assert_restore_accepted(arena, model, &input.resources[..1], &input.live[..2]),
        (2, 0) => assert_restore_accepted(arena, model, &input.resources[..2], &[]),
        (2, 1) => assert_restore_accepted(arena, model, &input.resources[..2], &input.live[..1]),
        (2, 2) => assert_restore_accepted(arena, model, &input.resources[..2], &input.live[..2]),
        _ => assert!(false),
    }
}

fn assert_same_error(actual: ResourceError, expected: ResourceError) {
    match (actual, expected) {
        (ResourceError::InvalidRequest, ResourceError::InvalidRequest)
        | (ResourceError::InvalidSnapshot, ResourceError::InvalidSnapshot)
        | (ResourceError::DuplicateId, ResourceError::DuplicateId)
        | (ResourceError::Overlap, ResourceError::Overlap)
        | (ResourceError::Capacity, ResourceError::Capacity)
        | (ResourceError::Unavailable, ResourceError::Unavailable) => {}
        (ResourceError::Firmware(actual), ResourceError::Firmware(expected)) => {
            assert!(actual == expected);
        }
        _ => assert!(false),
    }
}

fn target_retire_range(model: &ModelState) -> PhysicalRange {
    for i in 0..MAX_EXPLORED_LIVE {
        if i >= model.live_count {
            break;
        }
        if model.live[i].inherited {
            return model.live[i].allocation.range;
        }
    }
    PhysicalRange::default()
}

const EMPTY_MODEL: ModelState = ModelState {
    resources: EMPTY_RESOURCES,
    generation: 0,
    live: [ModelLive::EMPTY; MAX_EXPLORED_LIVE],
    live_count: 0,
};

fn live_conflicts_with_resource(live: AllocationSnapshot, resource: ResourceSnapshot) -> bool {
    resource.id == live.resource_id
        && range_overlaps_model(resource.range, live.range)
        && (live.range.start as u128)
            < (resource.range.start as u128 + resource.initialized as u128)
}

fn bounded_restored_input_valid(
    resource_count: u8,
    r0: ResourceSnapshot,
    r1: ResourceSnapshot,
    live_count: u8,
    l0: AllocationSnapshot,
    l1: AllocationSnapshot,
) -> bool {
    let resources_valid = if resource_count == 0 {
        true
    } else if resource_count == 1 {
        resource_valid_model(r0)
    } else if resource_count == 2 {
        resource_valid_model(r0)
            && resource_valid_model(r1)
            && r0.id != r1.id
            && !range_overlaps_model(r0.range, r1.range)
    } else {
        false
    };
    if !resources_valid {
        return false;
    }
    let live_valid = |live: AllocationSnapshot| -> bool {
        live_valid_model(live)
            && !(resource_count >= 1 && live_conflicts_with_resource(live, r0))
            && !(resource_count == 2 && live_conflicts_with_resource(live, r1))
    };
    if live_count == 0 {
        true
    } else if live_count == 1 {
        live_valid(l0)
    } else if live_count == 2 {
        live_valid(l0) && live_valid(l1) && !range_overlaps_model(l0.range, l1.range)
    } else {
        false
    }
}

macro_rules! setup_restored_state {
    ($arena:ident, $model:ident) => {{
        let r0 = any_bounded_resource();
        let r1 = any_bounded_resource();
        let l0 = any_bounded_live();
        let l1 = any_bounded_live();
        let resource_count: u8 = kani::any();
        let live_count: u8 = kani::any();
        kani::assume(resource_count <= MAX_INITIAL_RESOURCES as u8);
        kani::assume(live_count <= MAX_INITIAL_LIVE as u8);
        kani::assume(bounded_restored_input_valid(
            resource_count,
            r0,
            r1,
            live_count,
            l0,
            l1,
        ));
        let res0 = if resource_count >= 1 {
            r0
        } else {
            EMPTY_RESOURCE
        };
        let res1 = if resource_count == 2 {
            r1
        } else {
            EMPTY_RESOURCE
        };
        let resources = resources_literal!(res0, res1);
        let live0 = if live_count >= 1 {
            l0
        } else {
            EMPTY_ALLOCATION
        };
        let live0_generation = if live_count >= 1 { 1 } else { 0 };
        let live1 = if live_count == 2 {
            l1
        } else {
            EMPTY_ALLOCATION
        };
        let live1_generation = if live_count == 2 { 2 } else { 0 };
        let slot0 = Slot {
            allocation: live0,
            generation: live0_generation,
        };
        let slot1 = Slot {
            allocation: live1,
            generation: live1_generation,
        };
        $arena = BootResourceArena {
            resources,
            slots: slots_literal!(slot0, slot1),
            generation: live_count as u64,
        };
        $model.resources = resources;
        $model.generation = live_count as u64;
        $model.live = [ModelLive::EMPTY; MAX_EXPLORED_LIVE];
        $model.live[0] = ModelLive {
            slot: 0,
            allocation: live0,
            generation: live0_generation,
            inherited: true,
        };
        $model.live[1] = ModelLive {
            slot: 1,
            allocation: live1,
            generation: live1_generation,
            inherited: true,
        };
        $model.live_count = live_count as usize;
    }};
}

fn apply_allocate_params(
    arena: &mut BootResourceArena,
    model: &mut ModelState,
    id: u64,
    bytes: u64,
    alignment: u64,
) -> Option<(usize, u64)> {
    let before = ArenaState::capture(arena);
    let actual = arena.allocate(ResourceId(id), bytes, alignment);
    let expected = model_allocate(model, id, bytes, alignment);
    match (actual, expected) {
        (
            Ok((range, slot, generation)),
            Ok((expected_range, expected_slot, expected_generation)),
        ) => {
            assert!(
                same_range(range, expected_range)
                    && slot == expected_slot
                    && generation == expected_generation
            );
            assert_allocated_only(
                &before,
                arena,
                expected_slot,
                AllocationSnapshot {
                    resource_id: id,
                    range: expected_range,
                },
                expected_generation,
            );
            Some((expected_slot, expected_generation))
        }
        (Err(actual), Err(expected)) => {
            assert_same_error(actual, expected);
            assert_same_state(&before, arena);
            None
        }
        _ => {
            assert!(false);
            None
        }
    }
}

fn apply_release_params(
    arena: &mut BootResourceArena,
    model: &mut ModelState,
    index: usize,
    generation: u64,
) {
    let before = ArenaState::capture(arena);
    let actual = arena.release(index, generation);
    let expected = model_release(model, index, generation);
    match (actual, expected) {
        (Ok(()), Ok(())) => assert_released_only(&before, arena, index),
        (Err(actual), Err(expected)) => {
            assert_same_error(actual, expected);
            assert_same_state(&before, arena);
        }
        _ => assert!(false),
    }
}

fn apply_restore_operation(arena: &mut BootResourceArena, model: &mut ModelState) {
    let input = any_valid_restore_input();
    dispatch_restore_accepted(arena, model, &input);
}

fn apply_retire_operation(arena: &mut BootResourceArena, model: &mut ModelState) {
    let before = ArenaState::capture(arena);
    let target = target_retire_range(model);
    // SAFETY: this harness models only integer metadata. No allocation,
    // mapping or byte borrow exists in the arena, and the target is either an
    // inherited live range whose owners have been ended in the model or the
    // empty range that matches no live slot.
    let actual = unsafe { arena.retire_transferred(target) };
    let expected = model_retire(model, target);
    assert!(actual == expected.returned);
    match expected.removed_slot {
        Some(slot) => assert_released_only(&before, arena, slot),
        None => assert_same_state(&before, arena),
    }
}

// One arbitrary request on a bounded restored state returns the lowest
// non-overlapping page-aligned fit and matches the independent model.
#[kani::proof]
#[kani::unwind(130)]
fn allocate_first_fit_from_restored_state() {
    let mut arena = empty_arena!();
    let mut model = EMPTY_MODEL;
    setup_restored_state!(arena, model);
    let id: u64 = kani::any();
    let bytes: u64 = kani::any();
    let alignment: u64 = kani::any();
    let _ = apply_allocate_params(&mut arena, &mut model, id, bytes, alignment);
}

// A bounded restored state followed by allocate, release and reallocation
// with the first resource identity reuses the released slot with a new
// generation.
#[kani::proof]
#[kani::unwind(130)]
fn three_step_sequence_reuses_released_slot() {
    let mut arena = empty_arena!();
    let mut model = EMPTY_MODEL;
    setup_restored_state!(arena, model);
    let id = model.resources[0].id;
    let first = apply_allocate_params(&mut arena, &mut model, id, 1, 1);
    let (index, generation) = match first {
        Some(handle) => handle,
        None => (MAX_ALLOCATIONS, 0),
    };
    apply_release_params(&mut arena, &mut model, index, generation);
    let _ = apply_allocate_params(&mut arena, &mut model, id, 1, 1);
}

/// **Release rejects out-of-range, empty, and mismatched-generation handles
/// while preserving the complete arena state.**
#[kani::proof]
#[kani::unwind(130)]
fn release_rejects_mismatched_slot_and_generation() {
    let resource = ResourceSnapshot {
        id: 1,
        range: PhysicalRange::new(PAGE_SIZE, 5 * PAGE_SIZE),
        initialized: 3,
    };
    let live = AllocationSnapshot {
        resource_id: 1,
        range: PhysicalRange::new(2 * PAGE_SIZE, PAGE_SIZE),
    };
    let mut arena = empty_arena!();
    arena.resources[0] = resource;
    arena.slots[0] = Slot {
        allocation: live,
        generation: 1,
    };
    arena.generation = 1;
    let mut model = EMPTY_MODEL;
    model.resources[0] = resource;
    model.live[0] = ModelLive {
        slot: 0,
        allocation: live,
        generation: 1,
        inherited: true,
    };
    model.live_count = 1;
    model.generation = 1;
    let index: usize = kani::any();
    let generation: u64 = kani::any();
    apply_release_params(&mut arena, &mut model, index, generation);
}

/// **A bounded restore followed by restore and retirement keeps ownership
/// exclusive and matches the independent interval and live-set model.**
#[kani::proof]
#[kani::unwind(130)]
fn bounded_restore_and_retire_sequence() {
    let mut arena = empty_arena!();
    let mut model = EMPTY_MODEL;
    setup_restored_state!(arena, model);
    apply_restore_operation(&mut arena, &mut model);
    apply_retire_operation(&mut arena, &mut model);
}

fn existing_restored_arena_and_model() -> (BootResourceArena, ModelState) {
    let setup_resource = ResourceSnapshot {
        id: 1,
        range: PhysicalRange::new(PAGE_SIZE, 5 * PAGE_SIZE),
        initialized: 3,
    };
    let setup_live = AllocationSnapshot {
        resource_id: 2,
        range: PhysicalRange::new(2 * PAGE_SIZE, PAGE_SIZE),
    };
    let mut arena = empty_arena!();
    arena.resources[0] = setup_resource;
    arena.slots[0] = Slot {
        allocation: setup_live,
        generation: 1,
    };
    arena.generation = 1;
    let mut model = EMPTY_MODEL;
    model.resources[0] = setup_resource;
    model.live[0] = ModelLive {
        slot: 0,
        allocation: setup_live,
        generation: 1,
        inherited: true,
    };
    model.live_count = 1;
    model.generation = 1;
    (arena, model)
}

/// **An arbitrary bounded snapshot whose resources are invalid or duplicate or
/// overlap is rejected without changing the existing arena.**
#[kani::proof]
#[kani::unwind(130)]
fn restore_rejects_invalid_or_overlapping_resources() {
    let (mut arena, mut model) = existing_restored_arena_and_model();
    let before = ArenaState::capture(&arena);
    let input = any_arbitrary_restore_input();
    kani::assume(!resources_valid_unique_disjoint(&input));
    dispatch_restore_rejected(&mut arena, &mut model, &before, &input);
}

/// **With valid resources, an arbitrary snapshot with an invalid live layout or
/// prefix conflict is rejected without changing the existing arena.**
#[kani::proof]
#[kani::unwind(130)]
fn restore_rejects_invalid_or_prefix_conflicting_live() {
    let (mut arena, mut model) = existing_restored_arena_and_model();
    let before = ArenaState::capture(&arena);
    let input = any_arbitrary_restore_input();
    kani::assume(resources_valid_unique_disjoint(&input));
    kani::assume(!live_layouts_valid(&input) || live_has_prefix_conflict(&input));
    dispatch_restore_rejected(&mut arena, &mut model, &before, &input);
}

/// **With valid resources and prefix-free live layouts, overlapping live
/// allocations are rejected without changing the existing arena.**
#[kani::proof]
#[kani::unwind(130)]
fn restore_rejects_overlapping_live_allocations() {
    let (mut arena, mut model) = existing_restored_arena_and_model();
    let before = ArenaState::capture(&arena);
    let input = any_arbitrary_restore_input();
    kani::assume(resources_valid_unique_disjoint(&input));
    kani::assume(live_layouts_valid(&input));
    kani::assume(!live_has_prefix_conflict(&input));
    kani::assume(live_ranges_overlap(&input));
    dispatch_restore_rejected(&mut arena, &mut model, &before, &input);
}

/// **An arbitrary bounded snapshot with valid, disjoint, prefix-free resources
/// and live allocations replaces the complete arena with new generations.**
#[kani::proof]
#[kani::unwind(130)]
fn restore_accepts_valid_arbitrary_snapshot() {
    let (mut arena, mut model) = existing_restored_arena_and_model();
    let input = any_arbitrary_restore_input();
    kani::assume(resources_valid_unique_disjoint(&input));
    kani::assume(live_layouts_valid(&input));
    kani::assume(!live_has_prefix_conflict(&input));
    kani::assume(!live_ranges_overlap(&input));
    dispatch_restore_accepted(&mut arena, &mut model, &input);
}

/// **Named cross-resource blocking: an inherited segment of another resource
/// forces the request past its end to the first aligned fit.**
#[kani::proof]
#[kani::unwind(130)]
fn named_cross_resource_blocking() {
    let resource = ResourceSnapshot {
        id: 1,
        range: PhysicalRange::new(PAGE_SIZE, 5 * PAGE_SIZE),
        initialized: 3,
    };
    let inherited = AllocationSnapshot {
        resource_id: 2,
        range: PhysicalRange::new(2 * PAGE_SIZE, PAGE_SIZE),
    };
    let mut arena = empty_arena!();
    arena.resources[0] = resource;
    arena.slots[0] = Slot {
        allocation: inherited,
        generation: 1,
    };
    arena.generation = 1;
    let blocked = arena.allocate(ResourceId(1), 1, 1);
    assert!(matches!(
        blocked,
        Ok((range, 1, 2)) if same_range(range, PhysicalRange::new(3 * PAGE_SIZE, PAGE_SIZE))
    ));
    kani::cover!(
        matches!(
            blocked,
            Ok((range, 1, 2)) if same_range(range, PhysicalRange::new(3 * PAGE_SIZE, PAGE_SIZE))
        ),
        "cross_resource_blocking"
    );
}

/// **Named failed restore: a partially valid snapshot whose second live segment
/// overlaps the first is rejected without disturbing an existing owner.**
#[kani::proof]
#[kani::unwind(130)]
fn named_failed_restore_preserves_owner() {
    let resource = ResourceSnapshot {
        id: 1,
        range: PhysicalRange::new(PAGE_SIZE, 5 * PAGE_SIZE),
        initialized: 3,
    };
    let inherited = AllocationSnapshot {
        resource_id: 2,
        range: PhysicalRange::new(2 * PAGE_SIZE, PAGE_SIZE),
    };
    let owner = AllocationSnapshot {
        resource_id: 1,
        range: PhysicalRange::new(3 * PAGE_SIZE, PAGE_SIZE),
    };
    let mut arena = empty_arena!();
    arena.resources[0] = resource;
    arena.slots[0] = Slot {
        allocation: inherited,
        generation: 1,
    };
    arena.slots[1] = Slot {
        allocation: owner,
        generation: 2,
    };
    arena.generation = 2;
    let before_failed = ArenaState::capture(&arena);
    let first_live = AllocationSnapshot {
        resource_id: 2,
        range: PhysicalRange::new(2 * PAGE_SIZE, 2 * PAGE_SIZE),
    };
    let second_live = AllocationSnapshot {
        resource_id: 3,
        range: PhysicalRange::new(3 * PAGE_SIZE, PAGE_SIZE),
    };
    let failed = arena.restore(&[resource], &[first_live, second_live]);
    let failed_overlap = matches!(failed, Err(ResourceError::Overlap));
    assert!(failed_overlap);
    assert_same_state(&before_failed, &arena);
    let released = arena.release(1, 2);
    assert!(released.is_ok());
    kani::cover!(
        failed_overlap && released.is_ok(),
        "failed_restore_preserves_owner"
    );
}

/// **Named missing-resource retirement: an inherited segment is removed by its
/// complete range while returning no resource range, and stays gone.**
#[kani::proof]
#[kani::unwind(130)]
fn named_missing_resource_retirement() {
    let vanished = AllocationSnapshot {
        resource_id: 9,
        range: PhysicalRange::new(4 * PAGE_SIZE, PAGE_SIZE),
    };
    let mut retired = empty_arena!();
    retired.slots[0] = Slot {
        allocation: vanished,
        generation: 1,
    };
    retired.generation = 1;
    // SAFETY: the arena contains only integer metadata and no live owner or
    // byte borrow of the inherited range exists outside this harness.
    let first_retire = unsafe { retired.retire_transferred(vanished.range) };
    assert!(first_retire.is_none());
    assert!(matches!(
        retired.slots[0].allocation,
        AllocationSnapshot {
            resource_id: 0,
            range: PhysicalRange { start: 0, len: 0 },
        }
    ));
    assert!(retired.slots[0].generation == 1);
    kani::cover!(first_retire.is_none(), "missing_resource_retirement");
}

/// **Allocating, releasing, reallocating equal parameters and replaying the old
/// handle rejects the stale generation while the second allocation stays live.**
#[kani::proof]
#[kani::unwind(130)]
fn four_step_release_rejects_reused_handle() {
    let resource = ResourceSnapshot {
        id: 7,
        range: PhysicalRange::new(PAGE_SIZE, 2 * PAGE_SIZE),
        initialized: 0,
    };
    let mut arena = empty_arena!();
    arena.resources[0] = resource;
    let (first_range, first_slot, first_generation) = arena.allocate(ResourceId(7), 1, 1).unwrap();
    assert!(same_range(
        first_range,
        PhysicalRange::new(PAGE_SIZE, PAGE_SIZE)
    ));
    assert!(first_slot == 0 && first_generation == 1);
    assert!(arena.release(first_slot, first_generation).is_ok());
    let empty_state = ArenaState::capture(&arena);
    let duplicate = arena.release(first_slot, first_generation);
    assert!(matches!(duplicate, Err(ResourceError::InvalidSnapshot)));
    assert_same_state(&empty_state, &arena);
    let (second_range, second_slot, second_generation) =
        arena.allocate(ResourceId(7), 1, 1).unwrap();
    assert!(same_range(second_range, first_range) && second_slot == first_slot);
    assert!(second_generation == first_generation + 1);
    let before_stale = ArenaState::capture(&arena);
    let stale = arena.release(first_slot, first_generation);
    let stale_rejected = matches!(stale, Err(ResourceError::InvalidSnapshot));
    assert!(stale_rejected);
    assert_same_state(&before_stale, &arena);
    let out_of_range = arena.release(MAX_ALLOCATIONS, second_generation);
    assert!(matches!(out_of_range, Err(ResourceError::InvalidSnapshot)));
    assert_same_state(&before_stale, &arena);
    assert!(same_allocation(
        arena.slots[second_slot].allocation,
        AllocationSnapshot {
            resource_id: 7,
            range: second_range,
        }
    ));
    assert!(arena.slots[second_slot].generation == second_generation);
    kani::cover!(stale_rejected, "old_handle_replay_rejected");
}

/// **Request validation and page rounding take precedence over resource lookup;
/// a missing resource observes only the post-rounding errors.**
#[kani::proof]
#[kani::unwind(130)]
fn request_validation_precedes_resource_lookup() {
    let mut arena = empty_arena!();
    let before = ArenaState::capture(&arena);
    assert!(matches!(
        arena.allocate(ResourceId(0), u64::MAX, PAGE_SIZE),
        Err(ResourceError::InvalidRequest)
    ));
    assert!(matches!(
        arena.allocate(ResourceId(1), 0, PAGE_SIZE),
        Err(ResourceError::InvalidRequest)
    ));
    assert!(matches!(
        arena.allocate(ResourceId(1), u64::MAX, 3),
        Err(ResourceError::InvalidRequest)
    ));
    let rounding = arena.allocate(ResourceId(1), u64::MAX, PAGE_SIZE);
    let rounding_overflow = matches!(rounding, Err(ResourceError::Capacity));
    assert!(rounding_overflow);
    kani::cover!(
        rounding_overflow,
        "rounding_overflow_precedes_missing_resource"
    );
    assert!(matches!(
        arena.allocate(ResourceId(1), 1, 1),
        Err(ResourceError::Unavailable)
    ));
    assert_same_state(&before, &arena);
}

/// **A full 128-slot table with a free resource hole reports capacity without
/// partial writes.**
#[kani::proof]
#[kani::unwind(130)]
fn full_slot_table_reports_capacity_without_mutation() {
    let mut full = BootResourceArena {
        resources: FULL_RESOURCES,
        slots: OCCUPIED_SLOTS,
        generation: 1,
    };
    let full_before = ArenaState::capture(&full);
    assert!(matches!(
        full.allocate(ResourceId(1), 1, 1),
        Err(ResourceError::Capacity)
    ));
    assert_same_state(&full_before, &full);
}

/// **Generation near `u64::MAX` allows the last successful allocation and
/// rejects the next one even though a free hole exists.**
#[kani::proof]
#[kani::unwind(130)]
fn generation_overflow_reports_capacity_without_mutation() {
    let mut near_max = BootResourceArena {
        resources: NEAR_RESOURCES,
        slots: EMPTY_SLOTS,
        generation: u64::MAX - 1,
    };
    let first = near_max.allocate(ResourceId(1), 1, 1);
    assert!(matches!(
        first,
        Ok((range, 0, u64::MAX)) if same_range(range, PhysicalRange::new(PAGE_SIZE, PAGE_SIZE))
    ));
    let near_max_before = ArenaState::capture(&near_max);
    assert!(matches!(
        near_max.allocate(ResourceId(1), 1, 1),
        Err(ResourceError::Capacity)
    ));
    assert_same_state(&near_max_before, &near_max);

    let mut restore_near_max = BootResourceArena {
        resources: EMPTY_RESOURCES,
        slots: EMPTY_SLOTS,
        generation: u64::MAX,
    };
    let live = AllocationSnapshot {
        resource_id: 1,
        range: PhysicalRange::new(PAGE_SIZE, PAGE_SIZE),
    };
    let restore_before = ArenaState::capture(&restore_near_max);
    assert!(matches!(
        restore_near_max.restore(&[], &[live]),
        Err(ResourceError::Capacity)
    ));
    assert_same_state(&restore_before, &restore_near_max);
}

/// **Over-limit snapshots are rejected without mutation while an exact
/// eight-resource snapshot is accepted.**
#[kani::proof]
#[kani::unwind(130)]
fn snapshot_capacity_boundaries_preserve_state() {
    let mut snapshot = empty_arena!();
    let setup_resource = ResourceSnapshot {
        id: 1,
        range: PhysicalRange::new(PAGE_SIZE, 5 * PAGE_SIZE),
        initialized: 0,
    };
    let setup_live = AllocationSnapshot {
        resource_id: 2,
        range: PhysicalRange::new(0x100_0000, PAGE_SIZE),
    };
    snapshot.resources[0] = setup_resource;
    snapshot.slots[0] = Slot {
        allocation: setup_live,
        generation: 1,
    };
    snapshot.generation = 1;
    let snapshot_before = ArenaState::capture(&snapshot);
    let too_many_resources = [ResourceSnapshot::default(); MAX_RESOURCES + 1];
    assert!(matches!(
        snapshot.restore(&too_many_resources, &[]),
        Err(ResourceError::Capacity)
    ));
    assert_same_state(&snapshot_before, &snapshot);
    let too_many_live = [AllocationSnapshot::default(); MAX_ALLOCATIONS + 1];
    assert!(matches!(
        snapshot.restore(&[], &too_many_live),
        Err(ResourceError::Capacity)
    ));
    assert_same_state(&snapshot_before, &snapshot);
    let eight = EIGHT_RESOURCES;
    let generation_before = snapshot.generation;
    assert!(snapshot.restore(&eight, &[]).is_ok());
    assert_restored_state(&snapshot, generation_before, &eight, &[]);
}
