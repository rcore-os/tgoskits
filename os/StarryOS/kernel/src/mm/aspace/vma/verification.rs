//! Mathematical views, specifications, and proofs for the persistent VMA search
//! and path-copy updates.
//!
//! Proof notes identify the reviewed obligations; changing these definitions or
//! the production contracts still requires manual review.

#[cfg(verus_only)]
use alloc::sync::Arc;

#[cfg(verus_only)]
use ax_memory_addr::{VirtAddr, VirtAddrRange};
#[cfg(feature = "verus")]
use vstd::prelude::*;
#[cfg(verus_only)]
use vstd::{
    arithmetic::{div_mod::*, mul::*, power2::*},
    std_specs::num::next_multiple_of,
};

#[cfg(verus_only)]
use super::{FreeAreaSearch, VmaEntry, VmaMap, VmaNode};

verus! {

pub(crate) open spec fn max_int(a: int, b: int) -> int {
    if a >= b { a } else { b }
}

pub(crate) open spec fn min_int(a: int, b: int) -> int {
    if a <= b { a } else { b }
}

pub(crate) open spec fn max_nat(a: nat, b: nat) -> nat {
    if a >= b { a } else { b }
}

pub(crate) open spec fn MAX_ADDR() -> int {
    usize::MAX as int
}

/// Fuel large enough to traverse every tree allowed by `height_bound`.
pub(crate) open spec fn FUEL() -> nat {
    130
}

pub(crate) open spec fn is_power_of_two(value: usize) -> bool {
    value != 0 && (value & ((value - 1) as usize)) == 0
}

pub(crate) open spec fn search_params_ok(size: usize, align: usize) -> bool {
    size > 0
        && (size as int) <= MAX_ADDR()
        && is_power_of_two(align)
        && (align as int) <= MAX_ADDR()
        && (size as int) % (align as int) == 0
}

pub(crate) open spec fn request_is_valid(
    hint: VirtAddr,
    size: usize,
    limit: VirtAddrRange,
    align: usize,
) -> bool {
    &&& limit.start@ < limit.end@
    &&& search_params_ok(size, align)
}

pub(crate) open spec fn search_wf(s: &FreeAreaSearch) -> bool {
    &&& search_params_ok(s.size, s.align)
    &&& s.end@ >= 0
    &&& s.end@ <= MAX_ADDR()
    &&& match s.candidate {
        None => true,
        Some(c) => {
            &&& c@ >= 0
            &&& c@ <= MAX_ADDR()
            &&& c@ % (s.align as int) == 0
            &&& c@ + (s.size as int) <= s.end@
        }
    }
}

pub(crate) open spec fn candidate_value(s: &FreeAreaSearch) -> Option<int> {
    match s.candidate {
        None => None,
        Some(c) => Some(c@),
    }
}

pub(crate) open spec fn next_multiple_math(x: int, align: int) -> int {
    if x % align == 0 {
        x
    } else {
        x + (align - x % align)
    }
}

pub(crate) open spec fn advance_result(
    address: int,
    size: int,
    align: int,
    end: int,
) -> Option<int> {
    if align <= 0 || align > MAX_ADDR()
        || size <= 0 || size > MAX_ADDR()
        || address < 0 || address > MAX_ADDR()
        || end < 0 || end > MAX_ADDR()
    {
        None
    } else {
        let candidate = next_multiple_math(address, align);
        if candidate > MAX_ADDR() || candidate + size > end {
            None
        } else {
            Some(candidate)
        }
    }
}

/// An occupied half-open range represented by its integer endpoints.
pub(crate) open spec fn search_new_acceptance_ok(
    hint: VirtAddr,
    size: usize,
    limit: VirtAddrRange,
    align: usize,
    ret: &Option<FreeAreaSearch>,
) -> bool {
    request_is_valid(hint, size, limit, align) <==> ret is Some
}

pub(crate) open spec fn search_new_initial_cursor_ok(
    hint: VirtAddr,
    size: usize,
    limit: VirtAddrRange,
    align: usize,
    ret: &Option<FreeAreaSearch>,
) -> bool {
    ret is Some ==> {
        &&& search_wf(&ret->0)
        &&& ret->0.size == size
        &&& ret->0.align == align
        &&& ret->0.end@ == limit.end@
        &&& candidate_value(&ret->0)
            == advance_result(
                max_int(hint@, limit.start@),
                size as int,
                align as int,
                limit.end@,
            )
    }
}

pub(crate) open spec fn advance_cursor_ok(
    state: &FreeAreaSearch,
    address: int,
) -> bool {
    candidate_value(state)
        == advance_result(
            address,
            state.size as int,
            state.align as int,
            state.end@,
        )
}

pub(crate) open spec fn advance_monotone_ok(
    old_candidate: Option<int>,
    new_candidate: Option<int>,
) -> bool {
    old_candidate is Some && new_candidate is Some
        ==> new_candidate->0 >= old_candidate->0
}

pub(crate) open spec fn is_free_in_node<R, O>(node: &VmaNode<R, O>, address: int, size: int) -> bool {
    !(address < node.entry.snapshot.range.end@ && node.entry.snapshot.range.start@ < address + size)
}

pub(crate) open spec fn free_in_tree_upto<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
    address: int,
    size: int,
) -> bool
    decreases fuel,
{
    if fuel == 0 {
        node.is_none()
    } else {
        match node {
            None => true,
            Some(x) => {
                free_in_tree_upto(&x.left, (fuel - 1) as nat, address, size)
                    && is_free_in_node(x, address, size)
                    && free_in_tree_upto(&x.right, (fuel - 1) as nat, address, size)
            },
        }
    }
}

pub(crate) open spec fn free_in_tree<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    address: int,
    size: int,
) -> bool {
    free_in_tree_upto(node, FUEL(), address, size)
}

pub(crate) open spec fn overlaps_tree_upto<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
    start: int,
    end: int,
) -> bool
    decreases fuel,
{
    if fuel == 0 {
        !node.is_none()
    } else {
        match node {
            None => false,
            Some(x) => {
                overlaps_tree_upto(&x.left, (fuel - 1) as nat, start, end)
                    || (start < x.entry.snapshot.range.end@
                        && x.entry.snapshot.range.start@ < end)
                    || overlaps_tree_upto(&x.right, (fuel - 1) as nat, start, end)
            },
        }
    }
}

pub(crate) open spec fn overlaps_tree<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    start: int,
    end: int,
) -> bool {
    overlaps_tree_upto(node, FUEL(), start, end)
}

pub(crate) open spec fn before_first<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    address: int,
    size: int,
) -> bool {
    match node {
        None => true,
        Some(x) => address + size <= x.first_start@,
    }
}

pub(crate) open spec fn after_last<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    address: int,
) -> bool {
    match node {
        None => true,
        Some(x) => address >= x.last_end@,
    }
}

pub(crate) open spec fn inside_span<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    address: int,
    size: int,
) -> bool {
    match node {
        None => false,
        Some(x) => (size > 0
            && (x.max_gap as int) < size
            && address < x.last_end@
            && address + size > x.first_start@),
    }
}

pub(crate) open spec fn is_candidate<R, O>(
    address: int,
    size: int,
    align: int,
    end: int,
    node: &Option<Arc<VmaNode<R, O>>>,
) -> bool {
    &&& 0 <= address
    &&& address <= MAX_ADDR()
    &&& 0 < size
    &&& size <= MAX_ADDR()
    &&& 0 < align
    &&& align <= MAX_ADDR()
    &&& address % align == 0
    &&& address + size <= end
    &&& free_in_tree(node, address, size)
}

pub(crate) open spec fn lowest_candidate<R, O>(
    found: int,
    cursor: int,
    size: int,
    align: int,
    end: int,
    node: &Option<Arc<VmaNode<R, O>>>,
) -> bool {
    &&& found >= cursor
    &&& is_candidate(found, size, align, end, node)
    &&& forall|y: int| cursor <= y && y < found ==> !is_candidate(y, size, align, end, node)
}

pub(crate) open spec fn no_candidate_from<R, O>(
    cursor: int,
    size: int,
    align: int,
    end: int,
    node: &Option<Arc<VmaNode<R, O>>>,
) -> bool {
    forall|y: int| y >= cursor ==> !is_candidate(y, size, align, end, node)
}

pub(crate) open spec fn node_locked_pages_irrelevant<R, O>(x: &VmaNode<R, O>) -> bool {
    true
}

pub(crate) open spec fn own_start<R, O>(x: &VmaNode<R, O>) -> int {
    x.entry.snapshot.range.start@
}

pub(crate) open spec fn own_end<R, O>(x: &VmaNode<R, O>) -> int {
    x.entry.snapshot.range.end@
}

pub(crate) open spec fn left_len<R, O>(x: &VmaNode<R, O>) -> nat {
    match &x.left {
        None => 0nat,
        Some(c) => c.subtree_len as nat,
    }
}

pub(crate) open spec fn right_len<R, O>(x: &VmaNode<R, O>) -> nat {
    match &x.right {
        None => 0nat,
        Some(c) => c.subtree_len as nat,
    }
}

pub(crate) open spec fn left_height<R, O>(x: &VmaNode<R, O>) -> nat {
    match &x.left {
        None => 0nat,
        Some(c) => c.height as nat,
    }
}

pub(crate) open spec fn right_height<R, O>(x: &VmaNode<R, O>) -> nat {
    match &x.right {
        None => 0nat,
        Some(c) => c.height as nat,
    }
}

pub(crate) open spec fn len_of<R, O>(node: &Option<Arc<VmaNode<R, O>>>) -> nat {
    match node {
        None => 0nat,
        Some(x) => x.subtree_len as nat,
    }
}

pub(crate) open spec fn height_of<R, O>(node: &Option<Arc<VmaNode<R, O>>>) -> nat {
    match node {
        None => 0nat,
        Some(x) => x.height as nat,
    }
}

pub(crate) open spec fn left_boundary_ok<R, O>(x: &VmaNode<R, O>) -> bool {
    match &x.left {
        None => true,
        Some(c) => c.last_end@ <= own_start(x),
    }
}

pub(crate) open spec fn right_boundary_ok<R, O>(x: &VmaNode<R, O>) -> bool {
    match &x.right {
        None => true,
        Some(c) => own_end(x) <= c.first_start@,
    }
}

pub(crate) open spec fn first_start_ok<R, O>(x: &VmaNode<R, O>) -> bool {
    match &x.left {
        None => x.first_start@ == own_start(x),
        Some(c) => x.first_start@ == c.first_start@,
    }
}

pub(crate) open spec fn last_end_ok<R, O>(x: &VmaNode<R, O>) -> bool {
    match &x.right {
        None => x.last_end@ == own_end(x),
        Some(c) => x.last_end@ == c.last_end@,
    }
}

pub(crate) open spec fn left_gap<R, O>(x: &VmaNode<R, O>) -> int {
    match &x.left {
        None => 0,
        Some(c) => max_int(c.max_gap as int, own_start(x) - c.last_end@),
    }
}

pub(crate) open spec fn right_gap<R, O>(x: &VmaNode<R, O>) -> int {
    match &x.right {
        None => 0,
        Some(c) => max_int(c.max_gap as int, c.first_start@ - own_end(x)),
    }
}

pub(crate) open spec fn max_gap_ok<R, O>(x: &VmaNode<R, O>) -> bool {
    (x.max_gap as int) == max_int(left_gap(x), right_gap(x))
}

pub(crate) open spec fn height_ok<R, O>(x: &VmaNode<R, O>) -> bool {
    (x.height as nat) == 1 + max_nat(left_height(x), right_height(x))
}

pub(crate) open spec fn avl_ok<R, O>(x: &VmaNode<R, O>) -> bool {
    left_height(x) <= right_height(x) + 1 && right_height(x) <= left_height(x) + 1
}

pub(crate) open spec fn min_nodes(h: nat) -> nat
    decreases h,
{
    if h == 0 {
        0
    } else if h == 1 {
        1
    } else {
        1 + min_nodes((h - 1) as nat) + min_nodes((h - 2) as nat)
    }
}

pub(crate) open spec fn height_bound<R, O>(x: &VmaNode<R, O>) -> bool {
    (x.height as nat) >= 1 && (x.height as nat) <= 127
}

pub(crate) open spec fn len_ok<R, O>(x: &VmaNode<R, O>) -> bool {
    (x.subtree_len as nat) == 1 + left_len(x) + right_len(x)
}

pub(crate) open spec fn len_bound<R, O>(x: &VmaNode<R, O>) -> bool {
    &&& (x.subtree_len as nat) <= usize::MAX as nat
    &&& (x.subtree_len as nat) >= min_nodes(x.height as nat)
}

pub(crate) open spec fn span_bound<R, O>(x: &VmaNode<R, O>) -> bool {
    (x.subtree_len as int) <= x.last_end@ - x.first_start@
}

pub(crate) open spec fn node_fields_ok<R, O>(x: &VmaNode<R, O>) -> bool {
    &&& own_start(x) >= 0
    &&& own_start(x) < own_end(x)
    &&& own_end(x) <= MAX_ADDR()
    &&& x.first_start@ >= 0
    &&& x.first_start@ <= own_start(x)
    &&& own_end(x) <= x.last_end@
    &&& x.first_start@ < x.last_end@
    &&& x.last_end@ <= MAX_ADDR()
    &&& left_boundary_ok(x)
    &&& right_boundary_ok(x)
    &&& first_start_ok(x)
    &&& last_end_ok(x)
    &&& max_gap_ok(x)
    &&& height_ok(x)
    &&& len_ok(x)
    &&& span_bound(x)
}

pub(crate) open spec fn node_local_ok<R, O>(x: &VmaNode<R, O>) -> bool {
    &&& node_fields_ok(x)
    &&& avl_ok(x)
}

pub(crate) open spec fn tree_ok_upto<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
) -> bool
    decreases fuel,
{
    if fuel == 0 {
        node.is_none()
    } else {
        match node {
            None => true,
            Some(x) => {
                node_local_ok(x)
                    && tree_ok_upto(&x.left, (fuel - 1) as nat)
                    && tree_ok_upto(&x.right, (fuel - 1) as nat)
            },
        }
    }
}

pub(crate) open spec fn tree_ok<R, O>(node: &Option<Arc<VmaNode<R, O>>>) -> bool {
    tree_ok_upto(node, FUEL())
}

pub(crate) open spec fn tree_struct_upto<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
) -> bool
    decreases fuel,
{
    if fuel == 0 {
        node.is_none()
    } else {
        match node {
            None => true,
            Some(x) => {
                node_fields_ok(x)
                    && tree_struct_upto(&x.left, (fuel - 1) as nat)
                    && tree_struct_upto(&x.right, (fuel - 1) as nat)
            },
        }
    }
}

pub(crate) open spec fn tree_struct<R, O>(node: &Option<Arc<VmaNode<R, O>>>) -> bool {
    tree_struct_upto(node, FUEL())
}

pub(crate) open spec fn tree_struct_node<R, O>(r: &Arc<VmaNode<R, O>>) -> bool {
    &&& node_fields_ok(r)
    &&& tree_struct(&r.left)
    &&& tree_struct(&r.right)
}

pub(crate) open spec fn tree_local_struct<R, O>(r: &Arc<VmaNode<R, O>>) -> bool {
    &&& node_fields_ok(r)
    &&& tree_ok(&r.left)
    &&& tree_ok(&r.right)
}

pub(crate) open spec fn tree_ok_node<R, O>(r: &Arc<VmaNode<R, O>>) -> bool {
    tree_local_struct(r) && avl_ok(r)
}

pub(crate) open spec fn abs_int(x: int) -> int {
    if x >= 0 { x } else { -x }
}

pub(crate) open spec fn node_membership_same<R, O>(
    a: &Arc<VmaNode<R, O>>,
    b: &Arc<VmaNode<R, O>>,
) -> bool {
    forall|s: int, e: int|
        node_member_range(a, s, e) <==> node_member_range(b, s, e)
}

pub(crate) open spec fn rotate_right_post<R, O>(
    old: &Arc<VmaNode<R, O>>,
    ret: &Arc<VmaNode<R, O>>,
) -> bool {
    &&& tree_local_struct(ret)
    &&& node_membership_same(old, ret)
    &&& (ret.height as nat) <= (old.height as nat)
    &&& ret.first_start@ == old.first_start@
    &&& ret.last_end@ == old.last_end@
    &&& match &old.left {
        None => tree_ok_node(ret),
        Some(p) => {
            let new_right_height: nat = 1 + max_nat(
                height_of(&p.right),
                height_of(&old.right),
            );
            &&& (ret.height as nat) == 1 + max_nat(
                height_of(&p.left),
                new_right_height,
            )
            &&& height_of(&ret.left) == height_of(&p.left)
            &&& height_of(&ret.right) == new_right_height
            &&& (abs_int((height_of(&p.left) as int) - (new_right_height as int)) <= 1
                ==> tree_ok_node(ret))
        },
    }
}

pub(crate) open spec fn rotate_left_post<R, O>(
    old: &Arc<VmaNode<R, O>>,
    ret: &Arc<VmaNode<R, O>>,
) -> bool {
    &&& tree_local_struct(ret)
    &&& node_membership_same(old, ret)
    &&& (ret.height as nat) <= (old.height as nat)
    &&& ret.first_start@ == old.first_start@
    &&& ret.last_end@ == old.last_end@
    &&& match &old.right {
        None => tree_ok_node(ret),
        Some(p) => {
            let new_left_height: nat = 1 + max_nat(
                height_of(&old.left),
                height_of(&p.left),
            );
            &&& (ret.height as nat) == 1 + max_nat(
                new_left_height,
                height_of(&p.right),
            )
            &&& height_of(&ret.left) == new_left_height
            &&& height_of(&ret.right) == height_of(&p.right)
            &&& (abs_int((height_of(&p.right) as int) - (new_left_height as int)) <= 1
                ==> tree_ok_node(ret))
        },
    }
}

pub(crate) open spec fn inserted_first_start<R, O>(
    old: &Option<Arc<VmaNode<R, O>>>,
    entry: &Arc<VmaEntry<R, O>>,
) -> int {
    match old {
        None => entry_start(entry),
        Some(x) => min_int(x.first_start@, entry_start(entry)),
    }
}

pub(crate) open spec fn inserted_last_end<R, O>(
    old: &Option<Arc<VmaNode<R, O>>>,
    entry: &Arc<VmaEntry<R, O>>,
) -> int {
    match old {
        None => entry_end(entry),
        Some(x) => max_int(x.last_end@, entry_end(entry)),
    }
}

pub(crate) open spec fn insert_success_post<R, O>(
    old: &Option<Arc<VmaNode<R, O>>>,
    entry: &Arc<VmaEntry<R, O>>,
    root: &Arc<VmaNode<R, O>>,
) -> bool {
    &&& tree_ok_node(root)
    &&& height_of(old) <= (root.height as nat)
    &&& (root.height as nat) <= height_of(old) + 1
    &&& !overlaps_tree(old, entry_start(entry), entry_end(entry))
    &&& root.first_start@ == inserted_first_start(old, entry)
    &&& root.last_end@ == inserted_last_end(old, entry)
    &&& (forall|s: int, e: int|
        node_member_range(root, s, e) <==> (
            member_range(old, s, e)
                || (s == entry_start(entry) && e == entry_end(entry))
        ))
}

pub(crate) open spec fn insert_node_post<R, O>(
    old: &Option<Arc<VmaNode<R, O>>>,
    entry: &Arc<VmaEntry<R, O>>,
    result: Result<Arc<VmaNode<R, O>>, ()>,
) -> bool {
    match result {
        Ok(root) => insert_success_post(old, entry, &root),
        Err(()) => overlaps_tree(old, entry_start(entry), entry_end(entry)),
    }
}

pub(crate) open spec fn rebalance_post<R, O>(
    old: &Arc<VmaNode<R, O>>,
    ret: &Arc<VmaNode<R, O>>,
) -> bool {
    &&& tree_ok_node(ret)
    &&& ret.first_start@ == old.first_start@
    &&& ret.last_end@ == old.last_end@
    &&& node_membership_same(old, ret)
    &&& ((ret.height as nat) == (old.height as nat)
        || (ret.height as nat) + 1 == (old.height as nat))
    &&& (abs_int((height_of(&old.left) as int) - (height_of(&old.right) as int)) <= 1
        ==> (ret.height as nat) == (old.height as nat))
}

pub(crate) open spec fn remove_min_post<R, O>(
    old: &Arc<VmaNode<R, O>>,
    new_root: &Option<Arc<VmaNode<R, O>>>,
    minimum: &Arc<VmaNode<R, O>>,
) -> bool {
    &&& tree_ok_node(minimum)
    &&& minimum.left is None
    &&& own_start(minimum) == old.first_start@
    &&& node_member_range(old, own_start(minimum), own_end(minimum))
    &&& match new_root {
        None => true,
        Some(r) => {
            &&& tree_ok_node(r)
            &&& own_end(minimum) <= r.first_start@
            &&& r.first_start@ >= old.first_start@
            &&& r.last_end@ <= old.last_end@
        },
    }
    &&& height_of(new_root) <= (old.height as nat)
    &&& height_of(new_root) + 1 >= (old.height as nat)
    &&& !member_range(
        new_root,
        entry_start(&minimum.entry),
        entry_end(&minimum.entry),
    )
    &&& (forall|s: int, e: int|
        node_member_range(old, s, e) <==> (
            member_range(new_root, s, e)
                || (s == entry_start(&minimum.entry)
                    && e == entry_end(&minimum.entry))
        ))
}

pub(crate) open spec fn remove_found_post<R, O>(
    old: &Option<Arc<VmaNode<R, O>>>,
    start: int,
    new_root: &Option<Arc<VmaNode<R, O>>>,
    removed: &Arc<VmaEntry<R, O>>,
) -> bool {
    &&& entry_start(removed) == start
    &&& match old {
        None => false,
        Some(x) => tree_ok_node(x),
    }
    &&& match new_root {
        None => true,
        Some(r) => {
            &&& tree_ok_node(r)
            &&& r.first_start@ >= first_start_of(old)
            &&& r.last_end@ <= last_end_of(old)
        },
    }
    &&& height_of(old) <= height_of(new_root) + 1
    &&& height_of(new_root) <= height_of(old)
    &&& !member_range(
        new_root,
        entry_start(removed),
        entry_end(removed),
    )
    &&& (forall|s: int, e: int|
        member_range(old, s, e) <==> (
            member_range(new_root, s, e)
                || (s == entry_start(removed) && e == entry_end(removed))
        ))
}

pub(crate) open spec fn insert_entry_post<R, O>(
    old: &VmaMap<R, O>,
    entry: &Arc<VmaEntry<R, O>>,
    ret: &Option<VmaMap<R, O>>,
) -> bool {
    match ret {
        None => overlaps_tree(
            &old.root,
            entry_start(entry),
            entry_end(entry),
        ),
        Some(new_map) => match &new_map.root {
            None => false,
            Some(root) => insert_success_post(&old.root, entry, root),
        },
    }
}

pub(crate) open spec fn remove_entry_post<R, O>(
    old: &VmaMap<R, O>,
    start: int,
    ret: &Option<(VmaMap<R, O>, Arc<VmaEntry<R, O>>)>,
) -> bool {
    match ret {
        None => forall|s: int, e: int|
            member_range(&old.root, s, e) ==> s != start,
        Some(value) => remove_found_post(
            &old.root,
            start,
            &value.0.root,
            &value.1,
        ),
    }
}

pub(crate) open spec fn remove_node_post<R, O>(
    old: &Option<Arc<VmaNode<R, O>>>,
    start: int,
    new_root: &Option<Arc<VmaNode<R, O>>>,
    removed: &Option<Arc<VmaEntry<R, O>>>,
) -> bool {
    match removed {
        None => {
            &&& tree_ok(new_root)
            &&& height_of(new_root) == height_of(old)
            &&& first_start_of(new_root) == first_start_of(old)
            &&& last_end_of(new_root) == last_end_of(old)
            &&& (forall|s: int, e: int|
                member_range(old, s, e) <==> member_range(new_root, s, e))
            &&& (forall|s: int, e: int|
                member_range(new_root, s, e) ==> s != start)
        },
        Some(rem) => remove_found_post(old, start, new_root, rem),
    }
}

pub(crate) open spec fn remove_here_post<R, O>(
    old: &Arc<VmaNode<R, O>>,
    start: int,
    new_root: &Option<Arc<VmaNode<R, O>>>,
    removed: &Arc<VmaEntry<R, O>>,
) -> bool {
    &&& entry_start(removed) == start
    &&& tree_ok_node(old)
    &&& match new_root {
        None => true,
        Some(r) => {
            &&& tree_ok_node(r)
            &&& r.first_start@ >= old.first_start@
            &&& r.last_end@ <= old.last_end@
        },
    }
    &&& height_of(new_root) <= (old.height as nat)
    &&& (old.height as nat) <= height_of(new_root) + 1
    &&& !member_range(
        new_root,
        entry_start(removed),
        entry_end(removed),
    )
    &&& (forall|s: int, e: int|
        node_member_range(old, s, e) <==> (
            member_range(new_root, s, e)
                || (s == entry_start(removed) && e == entry_end(removed))
        ))
}

pub(crate) open spec fn node_ok_when_some<R, O>(node: &Option<Arc<VmaNode<R, O>>>) -> bool {
    match node {
        None => true,
        Some(x) => node_local_ok(x),
    }
}

pub(crate) open spec fn children_ok<R, O>(node: &Option<Arc<VmaNode<R, O>>>) -> bool {
    match node {
        None => true,
        Some(x) => tree_ok(&x.left) && tree_ok(&x.right),
    }
}

pub(crate) open spec fn first_le_last<R, O>(node: &Option<Arc<VmaNode<R, O>>>) -> bool {
    match node {
        None => true,
        Some(x) => x.first_start@ <= x.last_end@,
    }
}


pub(crate) open spec fn candidate_le_address(s: &FreeAreaSearch, address: int) -> bool {
    match candidate_value(s) {
        Some(c) => c <= address,
        None => false,
    }
}

pub(crate) open spec fn fits_before_post(
    s: &FreeAreaSearch,
    end: VirtAddr,
    ret: Option<VirtAddr>,
) -> bool {
    match candidate_value(s) {
        None => ret is None,
        Some(c) => {
            if c + (s.size as int) <= end@ && c + (s.size as int) <= s.end@ {
                ret is Some && ret->0@ == c
            } else {
                ret is None
            }
        },
    }
}

pub(crate) open spec fn first_start_of<R, O>(node: &Option<Arc<VmaNode<R, O>>>) -> int {
    match node {
        None => 0,
        Some(x) => x.first_start@,
    }
}

pub(crate) open spec fn last_end_of<R, O>(node: &Option<Arc<VmaNode<R, O>>>) -> int {
    match node {
        None => 0,
        Some(x) => x.last_end@,
    }
}

pub(crate) open spec fn max_gap_of<R, O>(node: &Option<Arc<VmaNode<R, O>>>) -> int {
    match node {
        None => 0,
        Some(x) => x.max_gap as int,
    }
}

pub(crate) open spec fn visit_some_post<R, O>(
    found: int,
    cursor: int,
    size: int,
    align: int,
    end: int,
    node: &Option<Arc<VmaNode<R, O>>>,
) -> bool {
    &&& node is Some
    &&& lowest_candidate(found, cursor, size, align, end, node)
    &&& found + size <= last_end_of(node)
}

pub(crate) open spec fn visit_none_post<R, O>(
    cursor: int,
    new_cursor: Option<int>,
    size: int,
    align: int,
    end: int,
    node: &Option<Arc<VmaNode<R, O>>>,
) -> bool {
    match new_cursor {
        None => no_candidate_from(cursor, size, align, end, node),
        Some(c1) => {
            &&& c1 >= cursor
            &&& is_candidate(c1, size, align, end, node)
            &&& forall|y: int| cursor <= y && y < c1 ==> !is_candidate(y, size, align, end, node)
        },
    }
}

pub(crate) open spec fn visit_post<R, O>(
    s: &FreeAreaSearch,
    node: &Option<Arc<VmaNode<R, O>>>,
    old_candidate: Option<int>,
    ret: Option<VirtAddr>,
) -> bool {
    match old_candidate {
        None => candidate_value(s) is None && ret is None,
        Some(c0) => match ret {
            Some(found) => visit_some_post(
                found@,
                c0,
                s.size as int,
                s.align as int,
                s.end@,
                node,
            ),
            None => visit_none_post(
                c0,
                candidate_value(s),
                s.size as int,
                s.align as int,
                s.end@,
                node,
            ),
        },
    }
}

pub(crate) open spec fn find_free_area_post_root<R, O>(
    root: &Option<Arc<VmaNode<R, O>>>,
    hint: VirtAddr,
    size: usize,
    limit: VirtAddrRange,
    align: usize,
    ret: Option<VirtAddr>,
) -> bool {
    if !request_is_valid(hint, size, limit, align) {
        ret is None
    } else {
        let lower = max_int(hint@, limit.start@);
        match ret {
            Some(found) => lowest_candidate(
                found@,
                lower,
                size as int,
                align as int,
                limit.end@,
                root,
            ),
            None => no_candidate_from(
                lower,
                size as int,
                align as int,
                limit.end@,
                root,
            ),
        }
    }
}

pub(crate) open spec fn find_free_area_post<R, O>(
    map: &VmaMap<R, O>,
    hint: VirtAddr,
    size: usize,
    limit: VirtAddrRange,
    align: usize,
    ret: Option<VirtAddr>,
) -> bool {
    find_free_area_post_root(&map.root, hint, size, limit, align, ret)
}

/// Two's-complement bit tricks for power-of-two alignment match the
/// mathematical next multiple, as used by `FreeAreaSearch::advance`.
pub(crate) proof fn lemma_next_multiple_props(x: int, align: int)
    requires
        x >= 0,
        align > 0,
    ensures
        next_multiple_math(x, align) >= x,
        next_multiple_math(x, align) % align == 0,
        forall|y: int|
            y >= x && #[trigger] (y % align) == 0 ==> y >= next_multiple_math(x, align),
{
    let nm = next_multiple_math(x, align);
    let r = x % align;
    assert(x == align * (x / align) + r) by {
        lemma_fundamental_div_mod(x, align);
    }
    if r == 0 {
        assert(nm == x);
        assert(nm % align == 0) by {
            lemma_mod_multiples_basic(x / align, align);
        }
    } else {
        assert(0 < r && r < align) by {
            lemma_remainder_upper(x, align);
            lemma_remainder_lower(x, align);
        }
        assert(nm == x + align - r);
        assert(nm >= x);
        assert(x + align - r == align * (x / align + 1)) by (nonlinear_arith)
            requires
                x == align * (x / align) + r,
        ;
        assert(nm == align * (x / align + 1));
        assert(nm % align == 0) by {
            lemma_mod_multiples_basic(x / align + 1, align);
        }
        assert forall|y: int| y >= x && #[trigger] (y % align) == 0 implies y >= nm by {
            if y < nm {
                assert(y <= x - r) by {
                    let qy = y / align;
                    assert(y == align * qy) by {
                        lemma_fundamental_div_mod(y, align);
                        lemma_mod_multiples_basic(qy, align);
                    }
                    assert(qy <= x / align) by {
                        if qy >= x / align + 1 {
                            lemma_mul_inequality(x / align + 1, qy, align);
                        }
                    }
                    lemma_mul_inequality(qy, x / align, align);
                    lemma_mul_is_commutative(qy, align);
                    lemma_mul_is_commutative(x / align, align);
                    assert(align * qy <= align * (x / align));
                    assert(y <= x - r) by (nonlinear_arith)
                        requires
                            y == align * qy,
                            align * qy <= align * (x / align),
                            x == align * (x / align) + r,
                    ;
                }
            }
        }
    }
}

pub(crate) proof fn lemma_tree_ok_mono<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
    other: nat,
)
    requires
        fuel <= other,
        tree_ok_upto(node, fuel),
    ensures
        tree_ok_upto(node, other),
    decreases fuel,
{
    if fuel == 0 {
        assert(node.is_none());
    } else {
        match node {
            None => {},
            Some(x) => {
                assert(node_local_ok(x));
                assert(tree_ok_upto(&x.left, (fuel - 1) as nat));
                assert(tree_ok_upto(&x.right, (fuel - 1) as nat));
                lemma_tree_ok_mono(&x.left, (fuel - 1) as nat, (other - 1) as nat);
                lemma_tree_ok_mono(&x.right, (fuel - 1) as nat, (other - 1) as nat);
            },
        }
    }
    assert(tree_ok_upto(node, other));
}

pub(crate) proof fn lemma_tree_ok_unfold<R, O>(node: &Option<Arc<VmaNode<R, O>>>)
    requires
        tree_ok(node),
    ensures
        node_ok_when_some(node),
        children_ok(node),
        first_le_last(node),
{
    assert(FUEL() > 0);
    match node {
        None => {},
        Some(x) => {
            assert(node_local_ok(x));
            assert(tree_ok_upto(&x.left, (FUEL() - 1) as nat));
            assert(tree_ok_upto(&x.right, (FUEL() - 1) as nat));
            lemma_tree_ok_mono(&x.left, (FUEL() - 1) as nat, FUEL());
            lemma_tree_ok_mono(&x.right, (FUEL() - 1) as nat, FUEL());
            assert(tree_ok(&x.left));
            assert(tree_ok(&x.right));
            assert(x.first_start@ <= x.last_end@);
        },
    }
    assert(first_le_last(node));
}

pub(crate) proof fn lemma_tree_ok_implies_struct_upto<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
)
    requires
        tree_ok_upto(node, fuel),
    ensures
        tree_struct_upto(node, fuel),
    decreases fuel,
{
    if fuel == 0 {
        assert(node.is_none());
    } else {
        match node {
            None => {},
            Some(x) => {
                assert(node_local_ok(x));
                assert(node_fields_ok(x));
                assert(tree_ok_upto(&x.left, (fuel - 1) as nat));
                assert(tree_ok_upto(&x.right, (fuel - 1) as nat));
                lemma_tree_ok_implies_struct_upto(&x.left, (fuel - 1) as nat);
                lemma_tree_ok_implies_struct_upto(&x.right, (fuel - 1) as nat);
            },
        }
    }
}

pub(crate) proof fn lemma_tree_ok_implies_struct<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
)
    requires
        tree_ok(node),
    ensures
        tree_struct(node),
{
    lemma_tree_ok_implies_struct_upto(node, FUEL());
}

pub(crate) proof fn lemma_tree_struct_upto_reduce<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
)
    requires
        tree_struct_upto(node, fuel),
        height_of(node) < fuel,
    ensures
        fuel >= 1,
        tree_struct_upto(node, (fuel - 1) as nat),
    decreases fuel,
{
    assert(fuel >= 1);
    if node is Some {
        match node {
            Some(x) => {
                assert(node_fields_ok(x));
                assert(height_ok(x));
                assert(height_of(node) == x.height as nat);
                assert((x.height as nat) < fuel);
                assert(left_height(x) < fuel - 1);
                assert(right_height(x) < fuel - 1);
                assert(height_of(&x.left) == left_height(x));
                assert(height_of(&x.right) == right_height(x));
                assert(fuel >= 2);
                assert(tree_struct_upto(&x.left, (fuel - 1) as nat));
                assert(tree_struct_upto(&x.right, (fuel - 1) as nat));
                lemma_tree_struct_upto_reduce(&x.left, (fuel - 1) as nat);
                lemma_tree_struct_upto_reduce(&x.right, (fuel - 1) as nat);
                assert(tree_struct_upto(&x.left, ((fuel - 1) - 1) as nat));
                assert(tree_struct_upto(&x.right, ((fuel - 1) - 1) as nat));
            },
            None => {},
        }
    }
    assert(tree_struct_upto(node, (fuel - 1) as nat));
}

pub(crate) proof fn lemma_tree_ok_node_unfold<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
)
    requires
        tree_ok(node),
    ensures
        match node {
            None => true,
            Some(x) => tree_ok_node(x),
        },
{
    match node {
        None => {},
        Some(x) => {
            assert(node_local_ok(x));
            assert(node_fields_ok(x));
            assert(avl_ok(x));
            assert(tree_ok_upto(&x.left, (FUEL() - 1) as nat));
            assert(tree_ok_upto(&x.right, (FUEL() - 1) as nat));
            lemma_tree_ok_mono(&x.left, (FUEL() - 1) as nat, FUEL());
            lemma_tree_ok_mono(&x.right, (FUEL() - 1) as nat, FUEL());
            assert(tree_ok(&x.left));
            assert(tree_ok(&x.right));
            assert(tree_ok_node(x));
        },
    }
}

pub(crate) proof fn lemma_node_height_children<R, O>(x: &VmaNode<R, O>)
    requires
        node_local_ok(x),
    ensures
        left_height(x) < x.height as nat,
        right_height(x) < x.height as nat,
{
    assert(left_height(x) <= x.height as nat);
    assert(right_height(x) <= x.height as nat);
}

pub(crate) proof fn lemma_min_nodes_monotone(a: nat, b: nat)
    requires
        a <= b,
    ensures
        min_nodes(a) <= min_nodes(b),
    decreases b,
{
    if a == b {
    } else if b <= 1 {
        assert(min_nodes(0) == 0);
        assert(min_nodes(1) == 1) by (compute);
    } else {
        lemma_min_nodes_monotone(a, (b - 1) as nat);
        assert(min_nodes(b) == 1 + min_nodes((b - 1) as nat) + min_nodes((b - 2) as nat));
        assert(min_nodes((b - 1) as nat) <= min_nodes(b));
    }
}

pub(crate) proof fn lemma_min_nodes_double(h: nat)
    requires
        h >= 1,
    ensures
        min_nodes((h + 2) as nat) >= 2 * min_nodes(h),
{
    lemma_min_nodes_monotone(h, (h + 1) as nat);
    assert(min_nodes((h + 2) as nat)
        == 1 + min_nodes((h + 1) as nat) + min_nodes(h));
}

pub(crate) proof fn lemma_min_nodes_even(k: nat)
    requires
        k >= 1,
    ensures
        min_nodes((2 * k) as nat) >= pow2(k),
    decreases k,
{
    if k == 1 {
        lemma2_to64();
        assert(min_nodes(2) == 2) by (compute);
        assert(pow2(1) == 2);
    } else {
        lemma_min_nodes_even((k - 1) as nat);
        lemma_min_nodes_double((2 * (k - 1)) as nat);
        assert((2 * (k - 1)) as nat + 2 == (2 * k) as nat);
        lemma_pow2_unfold(k);
        assert(pow2(k) == 2 * pow2((k - 1) as nat));
    }
}

pub(crate) proof fn lemma_min_nodes_odd(k: nat)
    ensures
        min_nodes((2 * k + 1) as nat) >= pow2(k),
{
    if k == 0 {
        lemma2_to64();
        assert(min_nodes(1) == 1) by (compute);
        assert(pow2(0) == 1);
    } else {
        lemma_min_nodes_even(k);
        lemma_min_nodes_monotone((2 * k) as nat, (2 * k + 1) as nat);
    }
}

pub(crate) proof fn lemma_min_nodes_ge_pow2_half(h: nat)
    requires
        h >= 1,
    ensures
        min_nodes(h) >= pow2((h / 2) as nat),
{
    let k: nat = (h / 2) as nat;
    lemma_fundamental_div_mod(h as int, 2);
    if h % 2 == 0 {
        assert(h == 2 * k);
        assert(k >= 1);
        lemma_min_nodes_even(k);
    } else {
        assert(h % 2 == 1);
        assert(h == 2 * k + 1);
        lemma_min_nodes_odd(k);
    }
}

pub(crate) proof fn lemma_min_nodes_growth_limit(h: nat)
    requires
        h >= 128,
    ensures
        min_nodes(h) > usize::MAX as nat,
{
    lemma_min_nodes_ge_pow2_half(h);
    let k: nat = (h / 2) as nat;
    assert(k >= 64);
    lemma2_to64();
    assert((usize::MAX as nat) <= (u64::MAX as nat));
    assert((usize::MAX as nat) < pow2(64));
    assert(pow2(64) == 0x10000000000000000);
    if k > 64 {
        lemma_pow2_strictly_increases(64, k);
    }
    assert(pow2(k) >= pow2(64));
    assert(min_nodes(h) >= pow2(k));
}

pub(crate) proof fn lemma_tree_len_ge_min_nodes<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
)
    requires
        tree_ok_upto(node, fuel),
    ensures
        match node {
            None => true,
            Some(x) => (x.subtree_len as nat) >= min_nodes(x.height as nat),
        },
    decreases fuel,
{
    if fuel == 0 {
        assert(node.is_none());
    } else {
        match node {
            None => {},
            Some(x) => {
                assert(node_local_ok(x));
                assert(node_fields_ok(x));
                assert(height_ok(x));
                assert(len_ok(x));
                assert(avl_ok(x));
                assert(tree_ok_upto(&x.left, (fuel - 1) as nat));
                assert(tree_ok_upto(&x.right, (fuel - 1) as nat));
                lemma_tree_len_ge_min_nodes(&x.left, (fuel - 1) as nat);
                lemma_tree_len_ge_min_nodes(&x.right, (fuel - 1) as nat);
                let hl: nat = left_height(x);
                let hr: nat = right_height(x);
                assert((x.height as nat) == 1 + max_nat(hl, hr));
                assert((x.subtree_len as nat) == 1 + left_len(x) + right_len(x));
                if hl >= hr {
                    assert(hl >= 1 || hr == 0);
                    if hl == 0 {
                        assert((x.height as nat) == 1);
                        assert(min_nodes(1) == 1) by (compute);
                    } else {
                        assert(hr + 1 >= hl);
                        assert(hr >= hl - 1);
                        lemma_min_nodes_monotone((hl - 1) as nat, hr);
                        assert(min_nodes(hr) >= min_nodes((hl - 1) as nat));
                        assert((x.height as nat) == 1 + hl);
                        assert((x.height as nat) >= 2);
                        assert(min_nodes(x.height as nat)
                            == 1 + min_nodes(hl) + min_nodes((hl - 1) as nat));
                    }
                } else {
                    assert(hr >= 1);
                    assert(hl + 1 >= hr);
                    assert(hl >= hr - 1);
                    lemma_min_nodes_monotone((hr - 1) as nat, hl);
                    assert(min_nodes(hl) >= min_nodes((hr - 1) as nat));
                    assert((x.height as nat) == 1 + hr);
                    assert((x.height as nat) >= 2);
                    assert(min_nodes(x.height as nat)
                        == 1 + min_nodes(hr) + min_nodes((hr - 1) as nat));
                }
            },
        }
    }
}

pub(crate) proof fn lemma_tree_ok_height_le_127<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
)
    requires
        tree_ok(node),
    ensures
        height_of(node) <= 127,
{
    match node {
        None => {
            assert(height_of(node) == 0);
        },
        Some(x) => {
            assert(node_local_ok(x));
            lemma_tree_len_ge_min_nodes(node, FUEL());
            assert((x.subtree_len as nat) >= min_nodes(x.height as nat));
            assert(span_bound(x));
            assert((x.subtree_len as int) <= x.last_end@ - x.first_start@);
            assert(x.last_end@ <= MAX_ADDR());
            assert(x.first_start@ >= 0);
            assert(MAX_ADDR() == usize::MAX as int);
            assert((x.subtree_len as nat) <= usize::MAX as nat);
            if (x.height as nat) >= 128 {
                lemma_min_nodes_growth_limit(x.height as nat);
                assert(false);
            }
            assert((x.height as nat) <= 127);
            assert(height_of(node) == x.height as nat);
        },
    }
}

pub(crate) proof fn lemma_free_fuel_eq<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
    other: nat,
    address: int,
    size: int,
)
    requires
        1 <= fuel,
        fuel <= other,
        tree_ok_upto(node, fuel),
    ensures
        free_in_tree_upto(node, fuel, address, size)
            == free_in_tree_upto(node, other, address, size),
    decreases fuel,
{
    if fuel == 1 {
        match node {
            None => {},
            Some(x) => {
                assert(tree_ok_upto(&x.left, 0));
                assert(tree_ok_upto(&x.right, 0));
                assert(x.left.is_none());
                assert(x.right.is_none());
                assert(free_in_tree_upto(&x.left, 0, address, size));
                assert(free_in_tree_upto(&x.right, 0, address, size));
                assert(free_in_tree_upto(&x.left, (other - 1) as nat, address, size));
                assert(free_in_tree_upto(&x.right, (other - 1) as nat, address, size));
                assert(free_in_tree_upto(node, fuel, address, size)
                    == (is_free_in_node(x, address, size)));
                assert(free_in_tree_upto(node, other, address, size)
                    == (is_free_in_node(x, address, size)));
            },
        }
    } else {
        match node {
            None => {},
            Some(x) => {
                assert(tree_ok_upto(&x.left, (fuel - 1) as nat));
                assert(tree_ok_upto(&x.right, (fuel - 1) as nat));
                lemma_free_fuel_eq(&x.left, (fuel - 1) as nat, (other - 1) as nat, address, size);
                lemma_free_fuel_eq(&x.right, (fuel - 1) as nat, (other - 1) as nat, address, size);
            },
        }
    }
}

pub(crate) proof fn lemma_free_decompose<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    address: int,
    size: int,
)
    requires
        tree_ok(node),
    ensures
        match node {
            None => free_in_tree(node, address, size),
            Some(x) => {
                free_in_tree(node, address, size) <==> (
                    free_in_tree(&x.left, address, size)
                        && is_free_in_node(x, address, size)
                        && free_in_tree(&x.right, address, size)
                )
            },
        },
{
    lemma_tree_ok_unfold(node);
    match node {
        None => {},
        Some(x) => {
            assert(FUEL() > 0);
            lemma_free_fuel_eq(&x.left, (FUEL() - 1) as nat, FUEL(), address, size);
            lemma_free_fuel_eq(&x.right, (FUEL() - 1) as nat, FUEL(), address, size);
        },
    }
}

pub(crate) proof fn lemma_free_before_first_fuel<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
    address: int,
    size: int,
)
    requires
        tree_ok_upto(node, fuel),
        before_first(node, address, size),
    ensures
        free_in_tree_upto(node, fuel, address, size),
    decreases fuel,
{
    if fuel == 0 {
        assert(node.is_none());
    } else {
        match node {
            None => {},
            Some(x) => {
                assert(node_local_ok(x));
                assert(tree_ok_upto(&x.left, (fuel - 1) as nat));
                assert(tree_ok_upto(&x.right, (fuel - 1) as nat));
                assert(address + size <= x.first_start@);
                assert(address + size <= own_start(x));
                assert(!(address < own_end(x) && own_start(x) < address + size));
                lemma_free_before_first_fuel(&x.left, (fuel - 1) as nat, address, size);
                lemma_free_before_first_fuel(&x.right, (fuel - 1) as nat, address, size);
            },
        }
    }
}

pub(crate) proof fn lemma_free_before_first<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    address: int,
    size: int,
)
    requires
        tree_ok(node),
        before_first(node, address, size),
    ensures
        free_in_tree(node, address, size),
{
    lemma_free_before_first_fuel(node, FUEL(), address, size);
}

pub(crate) proof fn lemma_free_after_last_fuel<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
    address: int,
    size: int,
)
    requires
        tree_ok_upto(node, fuel),
        after_last(node, address),
    ensures
        free_in_tree_upto(node, fuel, address, size),
    decreases fuel,
{
    if fuel == 0 {
        assert(node.is_none());
    } else {
        match node {
            None => {},
            Some(x) => {
                assert(node_local_ok(x));
                assert(tree_ok_upto(&x.left, (fuel - 1) as nat));
                assert(tree_ok_upto(&x.right, (fuel - 1) as nat));
                assert(address >= x.last_end@);
                assert(address >= own_end(x));
                assert(!(address < own_end(x) && own_start(x) < address + size));
                lemma_free_after_last_fuel(&x.left, (fuel - 1) as nat, address, size);
                lemma_free_after_last_fuel(&x.right, (fuel - 1) as nat, address, size);
            },
        }
    }
}

pub(crate) proof fn lemma_free_after_last<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    address: int,
    size: int,
)
    requires
        tree_ok(node),
        after_last(node, address),
    ensures
        free_in_tree(node, address, size),
{
    lemma_free_after_last_fuel(node, FUEL(), address, size);
}

pub(crate) proof fn lemma_checked_next_multiple_math(x: int, align: int)
    requires
        align > 0,
    ensures
        next_multiple_of(x, align) == next_multiple_math(x, align),
{
    assert(next_multiple_of(x, align) == next_multiple_math(x, align));
}

/// If a range is free in a valid subtree, it lies before the first entry,
/// after the last entry, or the largest internal raw gap is at least its size.
pub(crate) proof fn lemma_free_span_bound_fuel<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
    address: int,
    size: int,
)
    requires
        tree_ok_upto(node, fuel),
        size > 0,
    ensures
        free_in_tree_upto(node, fuel, address, size) ==> match node {
            None => true,
            Some(x) => {
                address + size <= x.first_start@
                    || address >= x.last_end@
                    || (x.max_gap as int) >= size
            },
        },
    decreases fuel,
{
    if fuel == 0 {
        assert(node.is_none());
    } else {
        match node {
            None => {},
            Some(x) => {
                assert(node_local_ok(x));
                assert(tree_ok_upto(&x.left, (fuel - 1) as nat));
                assert(tree_ok_upto(&x.right, (fuel - 1) as nat));
                if free_in_tree_upto(node, fuel, address, size) {
                    assert(free_in_tree_upto(&x.left, (fuel - 1) as nat, address, size));
                    assert(free_in_tree_upto(&x.right, (fuel - 1) as nat, address, size));
                    assert(is_free_in_node(x, address, size));
                    if !(address + size <= x.first_start@)
                        && !(address >= x.last_end@)
                    {
                        if (x.max_gap as int) >= size {
                            assert((x.max_gap as int) >= size);
                        } else {
                            assert((x.max_gap as int) < size);
                            match &x.left {
                                Some(l) => {
                                    assert(x.first_start@ == l.first_start@);
                                    assert(l.last_end@ <= own_start(x));
                                    assert((x.max_gap as int) >= left_gap(x));
                                    assert(left_gap(x) >= l.max_gap as int);
                                    assert((l.max_gap as int) < size);
                                    lemma_free_span_bound_fuel(
                                        &x.left, (fuel - 1) as nat, address, size,
                                    );
                                    if address + size <= l.first_start@ {
                                        assert(false);
                                    }
                                    assert(address >= l.last_end@);
                                    assert((x.max_gap as int) >= own_start(x) - l.last_end@);
                                    if address < own_end(x) {
                                        assert(own_start(x) >= address + size);
                                        assert(own_start(x) - l.last_end@ >= size);
                                        assert(false);
                                    }
                                    assert(address >= own_end(x));
                                },
                                None => {
                                    assert(x.first_start@ == own_start(x));
                                    if address < own_end(x) {
                                        assert(own_start(x) >= address + size);
                                        assert(address + size <= x.first_start@);
                                        assert(false);
                                    }
                                    assert(address >= own_end(x));
                                },
                            }
                            assert(address >= own_end(x));
                            match &x.right {
                                None => {
                                    assert(x.last_end@ == own_end(x));
                                    assert(false);
                                },
                                Some(r) => {
                                    assert(own_end(x) <= r.first_start@);
                                    assert(x.last_end@ == r.last_end@);
                                    assert((x.max_gap as int) >= right_gap(x));
                                    assert(right_gap(x) >= r.max_gap as int);
                                    assert(right_gap(x) >= r.first_start@ - own_end(x));
                                    assert((r.max_gap as int) < size);
                                    assert(r.first_start@ - own_end(x) < size);
                                    lemma_free_span_bound_fuel(
                                        &x.right, (fuel - 1) as nat, address, size,
                                    );
                                    if address + size <= r.first_start@ {
                                        assert(r.first_start@ - own_end(x) >= size);
                                        assert(false);
                                    } else if address >= r.last_end@ {
                                        assert(address >= x.last_end@);
                                        assert(false);
                                    } else {
                                        assert((r.max_gap as int) >= size);
                                        assert(false);
                                    }
                                },
                            }
                        }
                    }
                }
            },
        }
    }
}

pub(crate) proof fn lemma_no_free_inside_fuel<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
    address: int,
    size: int,
)
    requires
        tree_ok_upto(node, fuel),
        inside_span(node, address, size),
    ensures
        !free_in_tree_upto(node, fuel, address, size),
    decreases fuel,
{
    lemma_free_span_bound_fuel(node, fuel, address, size);
}

pub(crate) proof fn lemma_no_free_inside<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    address: int,
    size: int,
)
    requires
        tree_ok(node),
        inside_span(node, address, size),
    ensures
        !free_in_tree(node, address, size),
{
    lemma_no_free_inside_fuel(node, FUEL(), address, size);
}

pub(crate) proof fn lemma_advance_none(
    address: int,
    size: int,
    align: int,
    end: int,
)
    requires
        0 < size && size <= MAX_ADDR(),
        0 < align && align <= MAX_ADDR(),
        0 <= address && address <= MAX_ADDR(),
        0 <= end && end <= MAX_ADDR(),
        advance_result(address, size, align, end) is None,
    ensures
        forall|y: int|
            address <= y && y <= MAX_ADDR() && #[trigger] (y % align) == 0
                ==> y + size > end,
{
    lemma_next_multiple_props(address, align);
    let candidate = next_multiple_math(address, align);
    if candidate > MAX_ADDR() {
        assert forall|y: int|
            address <= y && y <= MAX_ADDR() && #[trigger] (y % align) == 0
                implies y + size > end
        by {
            assert(y >= candidate);
        }
    } else {
        assert(candidate + size > end);
        assert forall|y: int|
            address <= y && y <= MAX_ADDR() && #[trigger] (y % align) == 0
                implies y + size > end
        by {
            assert(y >= candidate);
        }
    }
}

pub(crate) proof fn lemma_advance_some(
    address: int,
    size: int,
    align: int,
    end: int,
    candidate: int,
)
    requires
        0 < size && size <= MAX_ADDR(),
        0 < align && align <= MAX_ADDR(),
        0 <= address && address <= MAX_ADDR(),
        0 <= end && end <= MAX_ADDR(),
        advance_result(address, size, align, end) == Some(candidate),
    ensures
        candidate == next_multiple_math(address, align),
        candidate >= address,
        candidate % align == 0,
        candidate + size <= end,
        candidate <= MAX_ADDR(),
        forall|y: int|
            address <= y && y < candidate && #[trigger] (y % align) == 0 ==> false,
{
    lemma_next_multiple_props(address, align);
    assert forall|y: int|
        address <= y && y < candidate && #[trigger] (y % align) == 0 implies false
    by {
        assert(y >= next_multiple_math(address, align));
    }
}

pub(crate) proof fn lemma_candidate_after_last<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    address: int,
    size: int,
    align: int,
    end: int,
)
    requires
        tree_ok(node),
        after_last(node, address),
        0 <= address && address <= MAX_ADDR(),
        0 < size && size <= MAX_ADDR(),
        0 < align && align <= MAX_ADDR(),
        address % align == 0,
        address + size <= end,
    ensures
        is_candidate(address, size, align, end, node),
{
    lemma_free_after_last(node, address, size);
}

pub(crate) proof fn lemma_candidate_before_first<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    address: int,
    size: int,
    align: int,
    end: int,
)
    requires
        tree_ok(node),
        before_first(node, address, size),
        0 <= address && address <= MAX_ADDR(),
        0 < size && size <= MAX_ADDR(),
        0 < align && align <= MAX_ADDR(),
        address % align == 0,
        address + size <= end,
    ensures
        is_candidate(address, size, align, end, node),
{
    lemma_free_before_first(node, address, size);
}

pub(crate) proof fn lemma_visit_empty_node<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    cursor: int,
    size: int,
    align: int,
    end: int,
)
    requires
        node is None,
        0 <= cursor && cursor <= MAX_ADDR(),
        0 < size && size <= MAX_ADDR(),
        0 < align && align <= MAX_ADDR(),
        cursor % align == 0,
        cursor + size <= end,
    ensures
        visit_none_post(cursor, Some(cursor), size, align, end, node),
{
    assert(FUEL() > 0);
    assert(free_in_tree(node, cursor, size));
    assert(is_candidate(cursor, size, align, end, node));
    assert(visit_none_post(cursor, Some(cursor), size, align, end, node));
}

pub(crate) proof fn lemma_visit_after_last<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    cursor: int,
    size: int,
    align: int,
    end: int,
)
    requires
        tree_ok(node),
        node is Some,
        after_last(node, cursor),
        0 <= cursor && cursor <= MAX_ADDR(),
        0 < size && size <= MAX_ADDR(),
        0 < align && align <= MAX_ADDR(),
        cursor % align == 0,
        cursor + size <= end,
        end <= MAX_ADDR(),
    ensures
        visit_none_post(cursor, Some(cursor), size, align, end, node),
{
    lemma_candidate_after_last(node, cursor, size, align, end);
    assert(visit_none_post(cursor, Some(cursor), size, align, end, node));
}

pub(crate) proof fn lemma_visit_some_before_first<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    found: int,
    cursor: int,
    size: int,
    align: int,
    end: int,
)
    requires
        tree_ok(node),
        node is Some,
        found == cursor,
        before_first(node, found, size),
        0 <= cursor && cursor <= MAX_ADDR(),
        0 < size && size <= MAX_ADDR(),
        0 < align && align <= MAX_ADDR(),
        cursor % align == 0,
        cursor + size <= end,
        end <= MAX_ADDR(),
    ensures
        visit_some_post(found, cursor, size, align, end, node),
{
    lemma_tree_ok_unfold(node);
    lemma_candidate_before_first(node, found, size, align, end);
    assert(found + size <= last_end_of(node));
    assert(visit_some_post(found, cursor, size, align, end, node));
}

pub(crate) proof fn lemma_visit_pruned<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    cursor: int,
    size: int,
    align: int,
    end: int,
    new_cursor: Option<int>,
)
    requires
        tree_ok(node),
        node is Some,
        0 <= cursor && cursor <= MAX_ADDR(),
        0 < size && size <= MAX_ADDR(),
        0 < align && align <= MAX_ADDR(),
        cursor % align == 0,
        cursor + size <= end,
        end <= MAX_ADDR(),
        cursor < last_end_of(node),
        cursor + size > first_start_of(node),
        max_gap_of(node) < size,
        new_cursor == advance_result(last_end_of(node), size, align, end),
    ensures
        visit_none_post(cursor, new_cursor, size, align, end, node),
{
    lemma_tree_ok_unfold(node);
    match node {
        Some(x) => {
            assert(x.last_end@ <= MAX_ADDR());
            assert(last_end_of(node) == x.last_end@);
            assert(first_start_of(node) == x.first_start@);
            assert(max_gap_of(node) == x.max_gap as int);
        },
        None => {
            assert(false);
        },
    }
    match new_cursor {
        None => {
            lemma_advance_none(last_end_of(node), size, align, end);
            assert forall|y: int|
                y >= cursor implies !is_candidate(y, size, align, end, node)
            by {
                if is_candidate(y, size, align, end, node) {
                    if y < last_end_of(node) {
                        assert(inside_span(node, y, size));
                        lemma_no_free_inside(node, y, size);
                        assert(false);
                    } else {
                        assert(y <= MAX_ADDR());
                        assert(y % align == 0);
                        assert(y + size > end);
                        assert(false);
                    }
                }
            };
        },
        Some(c1) => {
            lemma_advance_some(last_end_of(node), size, align, end, c1);
            assert(c1 >= cursor);
            assert(after_last(node, c1));
            lemma_candidate_after_last(node, c1, size, align, end);
            assert forall|y: int|
                cursor <= y && y < c1 implies !is_candidate(y, size, align, end, node)
            by {
                if is_candidate(y, size, align, end, node) {
                    if y < last_end_of(node) {
                        assert(inside_span(node, y, size));
                        lemma_no_free_inside(node, y, size);
                        assert(false);
                    } else {
                        assert(y % align == 0);
                        assert(false);
                    }
                }
            };
        },
    }
    assert(visit_none_post(cursor, new_cursor, size, align, end, node));
}

pub(crate) open spec fn own_start_of<R, O>(node: &Option<Arc<VmaNode<R, O>>>) -> int {
    match node {
        None => 0,
        Some(x) => own_start(x),
    }
}

pub(crate) open spec fn own_end_of<R, O>(node: &Option<Arc<VmaNode<R, O>>>) -> int {
    match node {
        None => 0,
        Some(x) => own_end(x),
    }
}

pub(crate) open spec fn opt_candidate(o: Option<VirtAddr>) -> Option<int> {
    match o {
        None => None,
        Some(v) => Some(v@),
    }
}

pub(crate) open spec fn prefix_excluded<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    cursor: int,
    end_cursor: Option<int>,
    size: int,
    align: int,
    end: int,
) -> bool {
    match end_cursor {
        None => no_candidate_from(cursor, size, align, end, node),
        Some(c) => forall|y: int| cursor <= y && y < c ==> !is_candidate(y, size, align, end, node),
    }
}

pub(crate) proof fn lemma_left_some_parent<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    cursor: int,
    found: int,
    size: int,
    align: int,
    end: int,
)
    requires
        tree_ok(node),
        node is Some,
        match node {
            None => false,
            Some(x) => visit_some_post(found, cursor, size, align, end, &x.left),
        },
        0 <= cursor && cursor <= MAX_ADDR(),
        0 < size && size <= MAX_ADDR(),
        0 < align && align <= MAX_ADDR(),
        cursor % align == 0,
        cursor + size <= end,
        end <= MAX_ADDR(),
    ensures
        visit_some_post(found, cursor, size, align, end, node),
{
    lemma_tree_ok_unfold(node);
    match node {
        Some(x) => {
            assert(node_local_ok(x));
            assert(children_ok(node));
            assert(tree_ok(&x.left));
            assert(tree_ok(&x.right));
            assert(visit_some_post(found, cursor, size, align, end, &x.left));
            assert(&x.left is Some);
            match &x.left {
                Some(l) => {
                    assert(lowest_candidate(found, cursor, size, align, end, &x.left));
                    assert(is_candidate(found, size, align, end, &x.left));
                    assert(found + size <= last_end_of(&x.left));
                    assert(last_end_of(&x.left) == l.last_end@);
                    assert(left_boundary_ok(x));
                    assert(l.last_end@ <= own_start(x));
                    assert(found + size <= own_start(x));
                    assert(!(found < own_end(x) && own_start(x) < found + size));
                    match &x.right {
                        Some(_) => {
                            assert(before_first(&x.right, found, size));
                            lemma_free_before_first(&x.right, found, size);
                        },
                        None => {
                            assert(FUEL() > 0);
                            assert(free_in_tree(&x.right, found, size));
                        },
                    }
                    assert(free_in_tree(&x.left, found, size));
                    lemma_free_decompose(node, found, size);
                    assert(free_in_tree(node, found, size));
                    assert(is_candidate(found, size, align, end, node));
                    assert forall|y: int|
                        cursor <= y && y < found implies !is_candidate(y, size, align, end, node)
                    by {
                        if is_candidate(y, size, align, end, node) {
                            assert(free_in_tree(node, y, size));
                            lemma_free_decompose(node, y, size);
                            assert(free_in_tree(&x.left, y, size));
                            assert(is_candidate(y, size, align, end, &x.left));
                            assert(lowest_candidate(found, cursor, size, align, end, &x.left));
                        }
                    };
                    assert(lowest_candidate(found, cursor, size, align, end, node));
                    assert(own_start(x) < own_end(x));
                    assert(own_end(x) <= x.last_end@);
                    assert(last_end_of(node) == x.last_end@);
                    assert(found + size <= last_end_of(node));
                    assert(visit_some_post(found, cursor, size, align, end, node));
                },
                None => {
                    assert(false);
                },
            }
        },
        None => {
            assert(false);
        },
    }
}

pub(crate) proof fn lemma_left_none_prefix<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    cursor: int,
    new_cursor: Option<int>,
    size: int,
    align: int,
    end: int,
)
    requires
        tree_ok(node),
        node is Some,
        match node {
            None => false,
            Some(x) => visit_none_post(cursor, new_cursor, size, align, end, &x.left),
        },
        0 <= cursor && cursor <= MAX_ADDR(),
        0 < size && size <= MAX_ADDR(),
        0 < align && align <= MAX_ADDR(),
        cursor % align == 0,
        cursor + size <= end,
        end <= MAX_ADDR(),
    ensures
        prefix_excluded(node, cursor, new_cursor, size, align, end),
        match new_cursor {
            None => true,
            Some(c1) => {
                &&& c1 >= cursor
                &&& 0 <= c1 && c1 <= MAX_ADDR()
                &&& c1 % align == 0
                &&& c1 + size <= end
            },
        },
{
    lemma_tree_ok_unfold(node);
    match node {
        Some(x) => {
            assert(node_local_ok(x));
            assert(tree_ok(&x.left));
            assert(visit_none_post(cursor, new_cursor, size, align, end, &x.left));
            match new_cursor {
                None => {
                    assert(no_candidate_from(cursor, size, align, end, &x.left));
                    assert forall|y: int|
                        y >= cursor implies !is_candidate(y, size, align, end, node)
                    by {
                        if is_candidate(y, size, align, end, node) {
                            assert(free_in_tree(node, y, size));
                            lemma_free_decompose(node, y, size);
                            assert(free_in_tree(&x.left, y, size));
                            assert(is_candidate(y, size, align, end, &x.left));
                        }
                    };
                    assert(no_candidate_from(cursor, size, align, end, node));
                },
                Some(c1) => {
                    assert(c1 >= cursor);
                    assert(is_candidate(c1, size, align, end, &x.left));
                    assert(0 <= c1 && c1 <= MAX_ADDR());
                    assert(c1 % align == 0);
                    assert(c1 + size <= end);
                    assert forall|y: int|
                        cursor <= y && y < c1 implies !is_candidate(y, size, align, end, node)
                    by {
                        if is_candidate(y, size, align, end, node) {
                            assert(free_in_tree(node, y, size));
                            lemma_free_decompose(node, y, size);
                            assert(free_in_tree(&x.left, y, size));
                            assert(is_candidate(y, size, align, end, &x.left));
                            assert(!is_candidate(y, size, align, end, &x.left));
                        }
                    };
                },
            }
        },
        None => {
            assert(false);
        },
    }
}

pub(crate) proof fn lemma_some_after_left_none_before_own<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    cursor: int,
    c1: int,
    size: int,
    align: int,
    end: int,
)
    requires
        tree_ok(node),
        node is Some,
        prefix_excluded(node, cursor, Some(c1), size, align, end),
        match node {
            None => false,
            Some(x) => {
                &&& is_candidate(c1, size, align, end, &x.left)
                &&& c1 + size <= own_start(x)
            },
        },
        c1 >= cursor,
        0 <= cursor && cursor <= MAX_ADDR(),
        0 < size && size <= MAX_ADDR(),
        0 < align && align <= MAX_ADDR(),
        cursor % align == 0,
        cursor + size <= end,
        end <= MAX_ADDR(),
    ensures
        visit_some_post(c1, cursor, size, align, end, node),
{
    lemma_tree_ok_unfold(node);
    match node {
        Some(x) => {
            assert(node_local_ok(x));
            assert(tree_ok(&x.left));
            assert(tree_ok(&x.right));
            assert(is_candidate(c1, size, align, end, &x.left));
            assert(free_in_tree(&x.left, c1, size));
            assert(0 <= c1 && c1 <= MAX_ADDR());
            assert(c1 % align == 0);
            assert(c1 + size <= end);
            assert(c1 + size <= own_start(x));
            assert(!(c1 < own_end(x) && own_start(x) < c1 + size));
            match &x.right {
                Some(_) => {
                    assert(before_first(&x.right, c1, size));
                    lemma_free_before_first(&x.right, c1, size);
                },
                None => {
                    assert(FUEL() > 0);
                    assert(free_in_tree(&x.right, c1, size));
                },
            }
            lemma_free_decompose(node, c1, size);
            assert(free_in_tree(node, c1, size));
            assert(is_candidate(c1, size, align, end, node));
            assert forall|y: int|
                cursor <= y && y < c1 implies !is_candidate(y, size, align, end, node)
            by {
                assert(!is_candidate(y, size, align, end, node));
            };
            assert(lowest_candidate(c1, cursor, size, align, end, node));
            assert(own_start(x) < own_end(x));
            assert(own_end(x) <= x.last_end@);
            assert(c1 + size <= last_end_of(node));
            assert(visit_some_post(c1, cursor, size, align, end, node));
        },
        None => {
            assert(false);
        },
    }
}

pub(crate) proof fn lemma_prefix_after_own_advance<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    cursor: int,
    c1: int,
    c2: Option<int>,
    size: int,
    align: int,
    end: int,
)
    requires
        tree_ok(node),
        node is Some,
        prefix_excluded(node, cursor, Some(c1), size, align, end),
        c1 >= cursor,
        0 <= cursor && cursor <= MAX_ADDR(),
        0 < size && size <= MAX_ADDR(),
        0 < align && align <= MAX_ADDR(),
        cursor % align == 0,
        cursor + size <= end,
        end <= MAX_ADDR(),
        0 <= c1 && c1 <= MAX_ADDR(),
        c1 % align == 0,
        c1 + size <= end,
        c1 + size > own_start_of(node),
        match node {
            None => false,
            Some(x) => {
                if own_end(x) > c1 {
                    c2 == advance_result(own_end(x), size, align, end)
                } else {
                    c2 == Some(c1)
                }
            },
        },
    ensures
        prefix_excluded(node, cursor, c2, size, align, end),
        match c2 {
            None => true,
            Some(next) => {
                &&& next >= cursor
                &&& next >= own_end_of(node)
                &&& 0 <= next && next <= MAX_ADDR()
                &&& next % align == 0
                &&& next + size <= end
            },
        },
{
    lemma_tree_ok_unfold(node);
    match node {
        Some(x) => {
            assert(node_local_ok(x));
            assert(own_start_of(node) == own_start(x));
            assert(own_end_of(node) == own_end(x));
            if own_end(x) > c1 {
                assert(c2 == advance_result(own_end(x), size, align, end));
                match c2 {
                    None => {
                        lemma_advance_none(own_end(x), size, align, end);
                        assert forall|y: int|
                            y >= cursor implies !is_candidate(y, size, align, end, node)
                        by {
                            if is_candidate(y, size, align, end, node) {
                                if y < c1 {
                                    assert(!is_candidate(y, size, align, end, node));
                                } else if y < own_end(x) {
                                    assert(!(y < own_end(x) && own_start(x) < y + size));
                                    assert(own_start(x) < y + size);
                                } else {
                                    assert(y <= MAX_ADDR());
                                    assert(y % align == 0);
                                    assert(y + size > end);
                                }
                                assert(false);
                            }
                        };
                        assert(no_candidate_from(cursor, size, align, end, node));
                    },
                    Some(next) => {
                        lemma_advance_some(own_end(x), size, align, end, next);
                        assert(next >= cursor);
                        assert(next >= own_end(x));
                        assert(next >= own_end_of(node));
                        assert(0 <= next && next <= MAX_ADDR());
                        assert(next % align == 0);
                        assert(next + size <= end);
                        assert forall|y: int|
                            cursor <= y && y < next implies !is_candidate(y, size, align, end, node)
                        by {
                            if is_candidate(y, size, align, end, node) {
                                if y < c1 {
                                    assert(!is_candidate(y, size, align, end, node));
                                } else if y < own_end(x) {
                                    assert(!(y < own_end(x) && own_start(x) < y + size));
                                    assert(own_start(x) < y + size);
                                } else {
                                    assert(y % align == 0);
                                    assert(false);
                                }
                                assert(false);
                            }
                        };
                    },
                }
            } else {
                assert(c2 == Some(c1));
                assert(c1 >= own_end(x));
                assert(c1 >= own_end_of(node));
                assert(cursor <= c1);
            }
        },
        None => {
            assert(false);
        },
    }
}

pub(crate) proof fn lemma_right_some_parent<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    cursor: int,
    c2: int,
    found: int,
    size: int,
    align: int,
    end: int,
)
    requires
        tree_ok(node),
        node is Some,
        prefix_excluded(node, cursor, Some(c2), size, align, end),
        match node {
            None => false,
            Some(x) => {
                &&& c2 >= own_end(x)
                &&& visit_some_post(found, c2, size, align, end, &x.right)
            },
        },
        cursor <= c2,
        0 <= cursor && cursor <= MAX_ADDR(),
        0 < size && size <= MAX_ADDR(),
        0 < align && align <= MAX_ADDR(),
        cursor % align == 0,
        cursor + size <= end,
        end <= MAX_ADDR(),
    ensures
        visit_some_post(found, cursor, size, align, end, node),
{
    lemma_tree_ok_unfold(node);
    match node {
        Some(x) => {
            assert(node_local_ok(x));
            assert(tree_ok(&x.left));
            assert(tree_ok(&x.right));
            assert(visit_some_post(found, c2, size, align, end, &x.right));
            assert(&x.right is Some);
            match &x.right {
                Some(r) => {
                    assert(lowest_candidate(found, c2, size, align, end, &x.right));
                    assert(is_candidate(found, size, align, end, &x.right));
                    assert(found + size <= last_end_of(&x.right));
                    assert(last_end_of(&x.right) == r.last_end@);
                    assert(found >= c2);
                    assert(found >= own_end(x));
                    assert(c2 >= cursor);
                    assert(!(found < own_end(x) && own_start(x) < found + size));
                    assert(after_last(&x.left, found));
                    lemma_free_after_last(&x.left, found, size);
                    assert(free_in_tree(&x.left, found, size));
                    assert(free_in_tree(&x.right, found, size));
                    lemma_free_decompose(node, found, size);
                    assert(free_in_tree(node, found, size));
                    assert(is_candidate(found, size, align, end, node));
                    assert forall|y: int|
                        cursor <= y && y < found implies !is_candidate(y, size, align, end, node)
                    by {
                        if is_candidate(y, size, align, end, node) {
                            if y < c2 {
                                assert(!is_candidate(y, size, align, end, node));
                            } else {
                                assert(free_in_tree(node, y, size));
                                lemma_free_decompose(node, y, size);
                                assert(free_in_tree(&x.right, y, size));
                                assert(is_candidate(y, size, align, end, &x.right));
                                assert(lowest_candidate(found, c2, size, align, end, &x.right));
                            }
                            assert(false);
                        }
                    };
                    assert(lowest_candidate(found, cursor, size, align, end, node));
                    assert(last_end_ok(x));
                    assert(x.last_end@ == r.last_end@);
                    assert(last_end_of(node) == x.last_end@);
                    assert(found + size <= last_end_of(node));
                    assert(visit_some_post(found, cursor, size, align, end, node));
                },
                None => {
                    assert(false);
                },
            }
        },
        None => {
            assert(false);
        },
    }
}

pub(crate) proof fn lemma_right_none_parent<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    cursor: int,
    c2: Option<int>,
    new_cursor: Option<int>,
    size: int,
    align: int,
    end: int,
)
    requires
        tree_ok(node),
        node is Some,
        prefix_excluded(node, cursor, c2, size, align, end),
        match c2 {
            None => new_cursor is None,
            Some(c) => {
                &&& match node {
                    None => false,
                    Some(x) => {
                        &&& c >= own_end(x)
                        &&& visit_none_post(c, new_cursor, size, align, end, &x.right)
                    },
                }
                &&& c >= cursor
            },
        },
        0 <= cursor && cursor <= MAX_ADDR(),
        0 < size && size <= MAX_ADDR(),
        0 < align && align <= MAX_ADDR(),
        cursor % align == 0,
        cursor + size <= end,
        end <= MAX_ADDR(),
    ensures
        visit_none_post(cursor, new_cursor, size, align, end, node),
{
    lemma_tree_ok_unfold(node);
    match node {
        Some(x) => {
            assert(node_local_ok(x));
            assert(tree_ok(&x.left));
            assert(tree_ok(&x.right));
            match c2 {
                None => {
                    assert(new_cursor is None);
                    assert(no_candidate_from(cursor, size, align, end, node));
                    assert(visit_none_post(cursor, new_cursor, size, align, end, node));
                },
                Some(c) => {
                    assert(c >= own_end(x));
                    assert(c >= cursor);
                    assert(visit_none_post(c, new_cursor, size, align, end, &x.right));
                    match new_cursor {
                        None => {
                            assert(no_candidate_from(c, size, align, end, &x.right));
                            assert forall|y: int|
                                y >= cursor implies !is_candidate(y, size, align, end, node)
                            by {
                                if is_candidate(y, size, align, end, node) {
                                    if y < c {
                                        assert(!is_candidate(y, size, align, end, node));
                                    } else {
                                        assert(free_in_tree(node, y, size));
                                        lemma_free_decompose(node, y, size);
                                        assert(free_in_tree(&x.right, y, size));
                                        assert(is_candidate(y, size, align, end, &x.right));
                                    }
                                    assert(false);
                                }
                            };
                            assert(no_candidate_from(cursor, size, align, end, node));
                            assert(visit_none_post(cursor, None, size, align, end, node));
                        },
                        Some(c3) => {
                            assert(c3 >= c);
                            assert(is_candidate(c3, size, align, end, &x.right));
                            assert(c3 >= own_end(x));
                            assert(c3 >= cursor);
                            assert(0 <= c3 && c3 <= MAX_ADDR());
                            assert(c3 % align == 0);
                            assert(c3 + size <= end);
                            assert(after_last(&x.left, c3));
                            lemma_free_after_last(&x.left, c3, size);
                            assert(free_in_tree(&x.left, c3, size));
                            assert(free_in_tree(&x.right, c3, size));
                            assert(!(c3 < own_end(x) && own_start(x) < c3 + size));
                            lemma_free_decompose(node, c3, size);
                            assert(free_in_tree(node, c3, size));
                            assert(is_candidate(c3, size, align, end, node));
                            assert forall|y: int|
                                cursor <= y && y < c3 implies !is_candidate(y, size, align, end, node)
                            by {
                                if is_candidate(y, size, align, end, node) {
                                    if y < c {
                                        assert(!is_candidate(y, size, align, end, node));
                                    } else {
                                        assert(free_in_tree(node, y, size));
                                        lemma_free_decompose(node, y, size);
                                        assert(free_in_tree(&x.right, y, size));
                                        assert(is_candidate(y, size, align, end, &x.right));
                                        assert(!is_candidate(y, size, align, end, &x.right));
                                    }
                                    assert(false);
                                }
                            };
                            assert(visit_none_post(cursor, Some(c3), size, align, end, node));
                        },
                    }
                },
            }
        },
        None => {
            assert(false);
        },
    }
}

pub(crate) proof fn lemma_right_none_parent_cursor<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    cursor: int,
    c2: int,
    new_cursor: Option<int>,
    size: int,
    align: int,
    end: int,
)
    requires
        tree_ok(node),
        node is Some,
        prefix_excluded(node, cursor, Some(c2), size, align, end),
        c2 >= cursor,
        match node {
            None => false,
            Some(x) => {
                &&& c2 >= own_end(x)
                &&& visit_none_post(c2, new_cursor, size, align, end, &x.right)
            },
        },
        0 <= cursor && cursor <= MAX_ADDR(),
        0 < size && size <= MAX_ADDR(),
        0 < align && align <= MAX_ADDR(),
        cursor % align == 0,
        cursor + size <= end,
        end <= MAX_ADDR(),
    ensures
        visit_none_post(cursor, new_cursor, size, align, end, node),
{
    lemma_tree_ok_unfold(node);
    match node {
        Some(x) => {
            assert(node_local_ok(x));
            assert(tree_ok(&x.left));
            assert(tree_ok(&x.right));
            assert(c2 >= own_end(x));
            assert(c2 >= cursor);
            assert(visit_none_post(c2, new_cursor, size, align, end, &x.right));
            match new_cursor {
                None => {
                    assert(no_candidate_from(c2, size, align, end, &x.right));
                    assert forall|y: int|
                        y >= cursor implies !is_candidate(y, size, align, end, node)
                    by {
                        if is_candidate(y, size, align, end, node) {
                            if y < c2 {
                                assert(!is_candidate(y, size, align, end, node));
                            } else {
                                assert(free_in_tree(node, y, size));
                                lemma_free_decompose(node, y, size);
                                assert(free_in_tree(&x.right, y, size));
                                assert(is_candidate(y, size, align, end, &x.right));
                            }
                            assert(false);
                        }
                    };
                    assert(no_candidate_from(cursor, size, align, end, node));
                    assert(visit_none_post(cursor, None, size, align, end, node));
                },
                Some(c3) => {
                    assert(c3 >= c2);
                    assert(is_candidate(c3, size, align, end, &x.right));
                    assert(c3 >= own_end(x));
                    assert(c3 >= cursor);
                    assert(0 <= c3 && c3 <= MAX_ADDR());
                    assert(c3 % align == 0);
                    assert(c3 + size <= end);
                    assert(after_last(&x.left, c3));
                    lemma_free_after_last(&x.left, c3, size);
                    assert(free_in_tree(&x.left, c3, size));
                    assert(free_in_tree(&x.right, c3, size));
                    assert(!(c3 < own_end(x) && own_start(x) < c3 + size));
                    lemma_free_decompose(node, c3, size);
                    assert(free_in_tree(node, c3, size));
                    assert(is_candidate(c3, size, align, end, node));
                    assert forall|y: int|
                        cursor <= y && y < c3 implies !is_candidate(y, size, align, end, node)
                    by {
                        if is_candidate(y, size, align, end, node) {
                            if y < c2 {
                                assert(!is_candidate(y, size, align, end, node));
                            } else {
                                assert(free_in_tree(node, y, size));
                                lemma_free_decompose(node, y, size);
                                assert(free_in_tree(&x.right, y, size));
                                assert(is_candidate(y, size, align, end, &x.right));
                                assert(!is_candidate(y, size, align, end, &x.right));
                            }
                            assert(false);
                        }
                    };
                    assert(visit_none_post(cursor, Some(c3), size, align, end, node));
                },
            }
        },
        None => {
            assert(false);
        },
    }
}

pub(crate) proof fn lemma_find_some_from_visit<R, O>(
    root: &Option<Arc<VmaNode<R, O>>>,
    hint: VirtAddr,
    size: usize,
    limit: VirtAddrRange,
    align: usize,
    old_candidate: Option<int>,
    found: int,
)
    requires
        tree_ok(root),
        request_is_valid(hint, size, limit, align),
        0 <= hint@ && hint@ <= MAX_ADDR(),
        0 <= limit.start@ && limit.start@ <= MAX_ADDR(),
        0 <= limit.end@ && limit.end@ <= MAX_ADDR(),
        old_candidate == advance_result(
            max_int(hint@, limit.start@),
            size as int,
            align as int,
            limit.end@,
        ),
        match old_candidate {
            None => false,
            Some(c0) => visit_some_post(
                found,
                c0,
                size as int,
                align as int,
                limit.end@,
                root,
            ),
        },
    ensures
        lowest_candidate(
            found,
            max_int(hint@, limit.start@),
            size as int,
            align as int,
            limit.end@,
            root,
        ),
{
    let lower: int = max_int(hint@, limit.start@);
    lemma_next_multiple_props(lower, align as int);
    match old_candidate {
        None => {
            assert(false);
        },
        Some(c0) => {
            assert(advance_result(
                lower, size as int, align as int, limit.end@,
            ) == Some(c0));
            lemma_advance_some(lower, size as int, align as int, limit.end@, c0);
            assert(c0 >= lower);
            assert(c0 % (align as int) == 0);
            assert(visit_some_post(
                found,
                c0,
                size as int,
                align as int,
                limit.end@,
                root,
            ));
            assert(lowest_candidate(
                found, c0, size as int, align as int, limit.end@, root,
            ));
            assert(found >= c0);
            assert(found >= lower);
            assert(is_candidate(
                found, size as int, align as int, limit.end@, root,
            ));
            assert forall|y: int|
                lower <= y && y < found implies !is_candidate(
                    y, size as int, align as int, limit.end@, root,
                )
            by {
                if is_candidate(y, size as int, align as int, limit.end@, root) {
                    assert(y % (align as int) == 0);
                    if y < c0 {
                        assert(false);
                    } else {
                        assert(!is_candidate(
                            y, size as int, align as int, limit.end@, root,
                        ));
                    }
                    assert(false);
                }
            };
            assert(lowest_candidate(
                found, lower, size as int, align as int, limit.end@, root,
            ));
        },
    }
}

pub(crate) proof fn lemma_find_none_from_visit<R, O>(
    search: &FreeAreaSearch,
    root: &Option<Arc<VmaNode<R, O>>>,
    hint: VirtAddr,
    size: usize,
    limit: VirtAddrRange,
    align: usize,
    old_candidate: Option<int>,
    new_candidate: Option<int>,
    ret: Option<VirtAddr>,
)
    requires
        tree_ok(root),
        request_is_valid(hint, size, limit, align),
        0 <= hint@ && hint@ <= MAX_ADDR(),
        0 <= limit.start@ && limit.start@ <= MAX_ADDR(),
        0 <= limit.end@ && limit.end@ <= MAX_ADDR(),
        search_wf(search),
        search.size == size,
        search.align == align,
        search.end@ == limit.end@,
        candidate_value(search) == new_candidate,
        fits_before_post(search, limit.end, ret),
        old_candidate == advance_result(
            max_int(hint@, limit.start@),
            size as int,
            align as int,
            limit.end@,
        ),
        match old_candidate {
            None => new_candidate is None,
            Some(c0) => visit_none_post(
                c0,
                new_candidate,
                size as int,
                align as int,
                limit.end@,
                root,
            ),
        },
    ensures
        find_free_area_post_root(root, hint, size, limit, align, ret),
{
    let lower: int = max_int(hint@, limit.start@);
    lemma_next_multiple_props(lower, align as int);
    assert(request_is_valid(hint, size, limit, align));
    assert(0 <= size as int && (size as int) <= MAX_ADDR());
    assert(0 <= align as int && (align as int) <= MAX_ADDR());
    match old_candidate {
        None => {
            assert(new_candidate is None);
            assert(advance_result(
                lower, size as int, align as int, limit.end@,
            ) is None);
            lemma_advance_none(lower, size as int, align as int, limit.end@);
            assert(ret is None);
            assert forall|y: int|
                y >= lower implies !is_candidate(
                    y, size as int, align as int, limit.end@, root,
                )
            by {
                if is_candidate(y, size as int, align as int, limit.end@, root) {
                    assert(y >= lower);
                    assert(y <= MAX_ADDR());
                    assert(y % (align as int) == 0);
                    assert(y + (size as int) > limit.end@);
                }
            };
            assert(no_candidate_from(
                lower, size as int, align as int, limit.end@, root,
            ));
            assert(find_free_area_post_root(root, hint, size, limit, align, ret));
        },
        Some(c0) => {
            assert(advance_result(
                lower, size as int, align as int, limit.end@,
            ) == Some(c0));
            lemma_advance_some(lower, size as int, align as int, limit.end@, c0);
            assert(c0 >= lower);
            assert(visit_none_post(
                c0,
                new_candidate,
                size as int,
                align as int,
                limit.end@,
                root,
            ));
            match new_candidate {
                None => {
                    assert(ret is None);
                    assert(no_candidate_from(
                        c0, size as int, align as int, limit.end@, root,
                    ));
                    assert forall|y: int|
                        y >= lower implies !is_candidate(
                            y, size as int, align as int, limit.end@, root,
                        )
                    by {
                        if is_candidate(y, size as int, align as int, limit.end@, root) {
                            assert(y % (align as int) == 0);
                            assert(y >= c0);
                            assert(false);
                        }
                    };
                    assert(no_candidate_from(
                        lower, size as int, align as int, limit.end@, root,
                    ));
                },
                Some(c1) => {
                    assert(c1 >= c0);
                    assert(is_candidate(
                        c1, size as int, align as int, limit.end@, root,
                    ));
                    assert(c1 + (size as int) <= limit.end@);
                    assert(c1 + (size as int) <= search.end@);
                    assert(ret is Some);
                    assert(ret->0@ == c1);
                    assert(c1 >= lower);
                    assert forall|y: int|
                        lower <= y && y < c1 implies !is_candidate(
                            y, size as int, align as int, limit.end@, root,
                        )
                    by {
                        if is_candidate(y, size as int, align as int, limit.end@, root) {
                            assert(y % (align as int) == 0);
                            if y < c0 {
                                assert(false);
                            } else {
                                assert(!is_candidate(
                                    y, size as int, align as int, limit.end@, root,
                                ));
                            }
                            assert(false);
                        }
                    };
                    assert(lowest_candidate(
                        c1, lower, size as int, align as int, limit.end@, root,
                    ));
                },
            }
        },
    }
}

pub(crate) open spec fn joined_first_start<R, O>(
    own_s: int,
    left: &Option<Arc<VmaNode<R, O>>>,
) -> int {
    match left {
        None => own_s,
        Some(l) => l.first_start@,
    }
}

pub(crate) open spec fn joined_last_end<R, O>(
    own_e: int,
    right: &Option<Arc<VmaNode<R, O>>>,
) -> int {
    match right {
        None => own_e,
        Some(r) => r.last_end@,
    }
}

pub(crate) open spec fn member_range_upto<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
    start: int,
    end: int,
) -> bool
    decreases fuel,
{
    if fuel == 0 {
        false
    } else {
        match node {
            None => false,
            Some(x) => {
                member_range_upto(&x.left, (fuel - 1) as nat, start, end)
                    || (own_start(x) == start && own_end(x) == end)
                    || member_range_upto(&x.right, (fuel - 1) as nat, start, end)
            },
        }
    }
}

pub(crate) open spec fn member_range<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    start: int,
    end: int,
) -> bool {
    member_range_upto(node, FUEL(), start, end)
}

pub(crate) open spec fn entry_start<R, O>(e: &Arc<VmaEntry<R, O>>) -> int {
    e.snapshot.range.start@
}

pub(crate) open spec fn entry_end<R, O>(e: &Arc<VmaEntry<R, O>>) -> int {
    e.snapshot.range.end@
}

pub(crate) open spec fn range_endpoints_ok(start: int, end: int) -> bool {
    &&& 0 <= start
    &&& start < end
    &&& end <= MAX_ADDR()
}

pub(crate) open spec fn entry_range_ok<R, O>(e: &Arc<VmaEntry<R, O>>) -> bool {
    range_endpoints_ok(entry_start(e), entry_end(e))
}

pub(crate) open spec fn left_gap_formula<R, O>(left: &Option<Arc<VmaNode<R, O>>>, own_s: int) -> int {
    match left {
        None => 0,
        Some(l) => max_int(l.max_gap as int, own_s - l.last_end@),
    }
}

pub(crate) open spec fn right_gap_formula<R, O>(right: &Option<Arc<VmaNode<R, O>>>, own_e: int) -> int {
    match right {
        None => 0,
        Some(r) => max_int(r.max_gap as int, r.first_start@ - own_e),
    }
}

pub(crate) open spec fn result_children_ok<R, O>(r: &Arc<VmaNode<R, O>>) -> bool {
    tree_struct(&r.left) && tree_struct(&r.right)
}

pub(crate) open spec fn node_member_range<R, O>(x: &VmaNode<R, O>, start: int, end: int) -> bool {
    member_range_upto(&x.left, 129, start, end)
        || (own_start(x) == start && own_end(x) == end)
        || member_range_upto(&x.right, 129, start, end)
}

pub(crate) open spec fn with_children_post<R, O>(
    r: &Arc<VmaNode<R, O>>,
    entry: &Arc<VmaEntry<R, O>>,
    left: &Option<Arc<VmaNode<R, O>>>,
    right: &Option<Arc<VmaNode<R, O>>>,
) -> bool {
    let own_s: int = entry_start(entry);
    let own_e: int = entry_end(entry);
    &&& r.entry.snapshot.range.start@ == own_s
    &&& r.entry.snapshot.range.end@ == own_e
    &&& r.first_start@ == match left {
        None => own_s,
        Some(l) => l.first_start@,
    }
    &&& r.last_end@ == match right {
        None => own_e,
        Some(r) => r.last_end@,
    }
    &&& (r.max_gap as int) == max_int(
        left_gap_formula(left, own_s),
        right_gap_formula(right, own_e),
    )
    &&& (r.height as nat) == 1 + max_nat(height_of(left), height_of(right))
    &&& (r.subtree_len as nat) == 1 + len_of(left) + len_of(right)
    &&& r.left == left
    &&& r.right == right
    &&& node_fields_ok(r)
    &&& result_children_ok(r)
    &&& (match left {
        None => true,
        Some(l) => l.last_end@ <= own_s,
    })
    &&& (match right {
        None => true,
        Some(r) => own_e <= r.first_start@,
    })
    &&& (forall|s: int, e: int|
        node_member_range(r, s, e) <==> (
            member_range(left, s, e)
                || (s == own_s && e == own_e)
                || member_range(right, s, e)
        ))
}

pub(crate) proof fn lemma_tree_ok_upto_reduce<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
)
    requires
        tree_ok_upto(node, fuel),
        height_of(node) < fuel,
    ensures
        fuel >= 1,
        tree_ok_upto(node, (fuel - 1) as nat),
    decreases fuel,
{
    assert(fuel >= 1);
    if node is Some {
        match node {
            Some(x) => {
                assert(node_local_ok(x));
                assert(height_ok(x));
                assert(height_of(node) == x.height as nat);
                assert((x.height as nat) < fuel);
                assert(left_height(x) < fuel - 1);
                assert(right_height(x) < fuel - 1);
                assert(height_of(&x.left) == left_height(x));
                assert(height_of(&x.right) == right_height(x));
                assert(fuel >= 2);
                assert(tree_ok_upto(&x.left, (fuel - 1) as nat));
                assert(tree_ok_upto(&x.right, (fuel - 1) as nat));
                lemma_tree_ok_upto_reduce(&x.left, (fuel - 1) as nat);
                lemma_tree_ok_upto_reduce(&x.right, (fuel - 1) as nat);
                assert(tree_ok_upto(&x.left, ((fuel - 1) - 1) as nat));
                assert(tree_ok_upto(&x.right, ((fuel - 1) - 1) as nat));
            },
            None => {},
        }
    }
    assert(tree_ok_upto(node, (fuel - 1) as nat));
}

pub(crate) proof fn lemma_tree_ok_children_fuel129<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
)
    requires
        tree_ok(node),
    ensures
        tree_ok_upto(node, 129),
{
    assert(FUEL() == 130);
    if node is None {
        assert(tree_ok_upto(node, 129));
    } else {
        match node {
            Some(x) => {
                assert(node_local_ok(x));
                lemma_tree_ok_height_le_127(node);
                assert(height_of(node) == x.height as nat);
                assert(height_of(node) <= 127);
                assert(height_of(node) < FUEL());
                lemma_tree_ok_upto_reduce(node, FUEL());
            },
            None => {},
        }
    }
}

pub(crate) proof fn lemma_member_fuel_eq<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
    other: nat,
    start: int,
    end: int,
)
    requires
        1 <= fuel,
        fuel <= other,
        tree_ok_upto(node, fuel),
    ensures
        member_range_upto(node, fuel, start, end)
            == member_range_upto(node, other, start, end),
    decreases fuel,
{
    if fuel == 1 {
        match node {
            None => {},
            Some(x) => {
                assert(tree_ok_upto(&x.left, 0));
                assert(tree_ok_upto(&x.right, 0));
                assert(x.left.is_none());
                assert(x.right.is_none());
                let rest: nat = (other - 1) as nat;
                assert(!member_range_upto(&x.left, 0, start, end));
                assert(!member_range_upto(&x.right, 0, start, end));
                assert(!member_range_upto(&x.left, rest, start, end));
                assert(!member_range_upto(&x.right, rest, start, end));
                assert(member_range_upto(node, fuel, start, end)
                    == (own_start(x) == start && own_end(x) == end));
                assert(member_range_upto(node, other, start, end)
                    == (own_start(x) == start && own_end(x) == end));
            },
        }
    } else {
        match node {
            None => {},
            Some(x) => {
                assert(tree_ok_upto(&x.left, (fuel - 1) as nat));
                assert(tree_ok_upto(&x.right, (fuel - 1) as nat));
                lemma_member_fuel_eq(
                    &x.left,
                    (fuel - 1) as nat,
                    (other - 1) as nat,
                    start,
                    end,
                );
                lemma_member_fuel_eq(
                    &x.right,
                    (fuel - 1) as nat,
                    (other - 1) as nat,
                    start,
                    end,
                );
            },
        }
    }
}

pub(crate) proof fn lemma_member_fuel_eq_height<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
    other: nat,
    start: int,
    end: int,
)
    requires
        1 <= fuel,
        fuel <= other,
        tree_struct_upto(node, fuel),
        height_of(node) < fuel,
    ensures
        member_range_upto(node, fuel, start, end)
            == member_range_upto(node, other, start, end),
    decreases fuel,
{
    if fuel == 1 {
        match node {
            None => {
                assert(!member_range_upto(node, fuel, start, end));
                assert(other >= 1);
                assert(!member_range_upto(node, other, start, end));
            },
            Some(x) => {
                assert(node_fields_ok(x));
                assert(height_ok(x));
                assert(height_of(node) == x.height as nat);
                assert((x.height as nat) >= 1);
                assert(false);
            },
        }
    } else {
        match node {
            None => {
                assert(!member_range_upto(node, fuel, start, end));
                assert(fuel <= other);
                assert(other >= 1);
                assert(!member_range_upto(node, other, start, end));
            },
            Some(x) => {
                assert(node_fields_ok(x));
                assert(height_ok(x));
                assert(height_of(node) == x.height as nat);
                assert(tree_struct_upto(&x.left, (fuel - 1) as nat));
                assert(tree_struct_upto(&x.right, (fuel - 1) as nat));
                assert(left_height(x) < fuel - 1);
                assert(right_height(x) < fuel - 1);
                assert(height_of(&x.left) == left_height(x));
                assert(height_of(&x.right) == right_height(x));
                lemma_member_fuel_eq_height(
                    &x.left,
                    (fuel - 1) as nat,
                    (other - 1) as nat,
                    start,
                    end,
                );
                lemma_member_fuel_eq_height(
                    &x.right,
                    (fuel - 1) as nat,
                    (other - 1) as nat,
                    start,
                    end,
                );
            },
        }
    }
}

pub(crate) proof fn lemma_member_decompose<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    start: int,
    end: int,
)
    requires
        tree_ok(node),
    ensures
        match node {
            None => !member_range(node, start, end),
            Some(x) => {
                member_range(node, start, end) <==> (
                    member_range(&x.left, start, end)
                        || (own_start(x) == start && own_end(x) == end)
                        || member_range(&x.right, start, end)
                )
            },
        },
{
    if node is None {
        assert(!member_range(node, start, end));
    } else {
        match node {
            None => {},
            Some(x) => {
                assert(tree_ok_upto(&x.left, (FUEL() - 1) as nat));
                assert(tree_ok_upto(&x.right, (FUEL() - 1) as nat));
                assert(tree_ok_upto(&x.left, 129));
                assert(tree_ok_upto(&x.right, 129));
                lemma_member_fuel_eq(&x.left, 129, FUEL(), start, end);
                lemma_member_fuel_eq(&x.right, 129, FUEL(), start, end);
                assert(member_range_upto(&x.left, 129, start, end)
                    == member_range(&x.left, start, end));
                assert(member_range_upto(&x.right, 129, start, end)
                    == member_range(&x.right, start, end));
            },
        }
    }
}

pub(crate) proof fn lemma_tree_struct_upto_reduce_to<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
    target: nat,
)
    requires
        target <= fuel,
        tree_struct_upto(node, fuel),
        height_of(node) < target,
    ensures
        tree_struct_upto(node, target),
    decreases fuel,
{
    if fuel == target {
    } else {
        assert(fuel >= 1);
        lemma_tree_struct_upto_reduce(node, fuel);
        lemma_tree_struct_upto_reduce_to(node, (fuel - 1) as nat, target);
    }
}

pub(crate) proof fn lemma_tree_ok_member_wide<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
    start: int,
    end: int,
)
    requires
        1 <= fuel,
        fuel <= FUEL(),
        tree_ok(node),
        height_of(node) < fuel,
    ensures
        member_range_upto(node, fuel, start, end) == member_range(node, start, end),
{
    lemma_tree_ok_implies_struct(node);
    lemma_tree_struct_upto_reduce_to(node, FUEL(), fuel);
    assert(tree_struct_upto(node, fuel));
    lemma_member_fuel_eq_height(node, fuel, FUEL(), start, end);
}

pub(crate) proof fn lemma_tree_ok_child129_iff<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
)
    ensures
        tree_ok_upto(node, 129) <==> tree_ok(node),
{
    assert(FUEL() == 130);
    if tree_ok_upto(node, 129) {
        lemma_tree_ok_mono(node, 129, FUEL());
    }
    if tree_ok(node) {
        lemma_tree_ok_height_le_127(node);
        assert(height_of(node) < FUEL());
        lemma_tree_ok_upto_reduce(node, FUEL());
    }
}

pub(crate) proof fn lemma_tree_ok_option_iff_node<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
)
    ensures
        tree_ok(node) <==> match node {
            None => true,
            Some(x) => tree_ok_node(x),
        },
{
    assert(FUEL() == 130);
    match node {
        None => {
            assert(tree_ok_upto(node, FUEL()));
        },
        Some(x) => {
            assert(tree_ok_upto(node, FUEL()) <==> (
                node_local_ok(x)
                    && tree_ok_upto(&x.left, 129)
                    && tree_ok_upto(&x.right, 129)
            ));
            lemma_tree_ok_child129_iff(&x.left);
            lemma_tree_ok_child129_iff(&x.right);
            assert(tree_ok_node(x) <==> (
                node_fields_ok(x)
                    && avl_ok(x)
                    && tree_ok(&x.left)
                    && tree_ok(&x.right)
            ));
        },
    }
}

pub(crate) proof fn lemma_member_bounds_fuel<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
    start: int,
    end: int,
)
    requires
        tree_struct_upto(node, fuel),
        member_range_upto(node, fuel, start, end),
    ensures
        match node {
            None => false,
            Some(x) => {
                x.first_start@ <= start
                    && start < end
                    && end <= x.last_end@
            },
        },
    decreases fuel,
{
    if fuel == 0 {
        assert(node.is_none());
        assert(false);
    } else {
        match node {
            None => {
                assert(false);
            },
            Some(x) => {
                assert(node_fields_ok(x));
                assert(tree_struct_upto(&x.left, (fuel - 1) as nat));
                assert(tree_struct_upto(&x.right, (fuel - 1) as nat));
                if member_range_upto(&x.left, (fuel - 1) as nat, start, end) {
                    match &x.left {
                        Some(l) => {
                            lemma_member_bounds_fuel(
                                &x.left, (fuel - 1) as nat, start, end,
                            );
                            assert(l.first_start@ <= start);
                            assert(start < end);
                            assert(end <= l.last_end@);
                            assert(x.first_start@ == l.first_start@);
                            assert(l.last_end@ <= own_start(x));
                            assert(own_start(x) < own_end(x));
                            assert(own_end(x) <= x.last_end@);
                        },
                        None => {
                            assert(false);
                        },
                    }
                } else if own_start(x) == start && own_end(x) == end {
                    assert(x.first_start@ <= own_start(x));
                    assert(own_start(x) < own_end(x));
                    assert(own_end(x) <= x.last_end@);
                } else {
                    assert(member_range_upto(&x.right, (fuel - 1) as nat, start, end));
                    match &x.right {
                        Some(r) => {
                            lemma_member_bounds_fuel(
                                &x.right, (fuel - 1) as nat, start, end,
                            );
                            assert(r.first_start@ <= start);
                            assert(start < end);
                            assert(end <= r.last_end@);
                            assert(x.first_start@ <= own_start(x));
                            assert(own_start(x) < own_end(x));
                            assert(own_end(x) <= r.first_start@);
                            assert(x.last_end@ == r.last_end@);
                        },
                        None => {
                            assert(false);
                        },
                    }
                }
            },
        }
    }
}

pub(crate) proof fn lemma_no_overlap_before_first_fuel<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
    start: int,
    end: int,
)
    requires
        tree_struct_upto(node, fuel),
        end <= first_start_of(node),
    ensures
        !overlaps_tree_upto(node, fuel, start, end),
    decreases fuel,
{
    if fuel == 0 {
        assert(node.is_none());
        assert(!overlaps_tree_upto(node, fuel, start, end));
    } else {
        match node {
            None => {
                assert(!overlaps_tree_upto(node, fuel, start, end));
            },
            Some(x) => {
                assert(node_fields_ok(x));
                assert(tree_struct_upto(&x.left, (fuel - 1) as nat));
                assert(tree_struct_upto(&x.right, (fuel - 1) as nat));
                assert(end <= x.first_start@);
                assert(x.first_start@ <= own_start(x));
                assert(!(start < own_end(x) && own_start(x) < end));
                assert(overlaps_tree_upto(node, fuel, start, end) == (
                    overlaps_tree_upto(&x.left, (fuel - 1) as nat, start, end)
                        || (start < own_end(x) && own_start(x) < end)
                        || overlaps_tree_upto(&x.right, (fuel - 1) as nat, start, end)
                ));
                match &x.left {
                    None => {
                        assert(!overlaps_tree_upto(
                            &x.left, (fuel - 1) as nat, start, end,
                        ));
                    },
                    Some(l) => {
                        assert(x.first_start@ == l.first_start@);
                        assert(end <= first_start_of(&x.left));
                        lemma_no_overlap_before_first_fuel(
                            &x.left, (fuel - 1) as nat, start, end,
                        );
                    },
                }
                match &x.right {
                    None => {
                        assert(!overlaps_tree_upto(
                            &x.right, (fuel - 1) as nat, start, end,
                        ));
                    },
                    Some(r) => {
                        assert(own_end(x) <= r.first_start@);
                        assert(end <= r.first_start@);
                        assert(end <= first_start_of(&x.right));
                        lemma_no_overlap_before_first_fuel(
                            &x.right, (fuel - 1) as nat, start, end,
                        );
                    },
                }
                assert(!overlaps_tree_upto(&x.left, (fuel - 1) as nat, start, end));
                assert(!overlaps_tree_upto(&x.right, (fuel - 1) as nat, start, end));
                assert(!overlaps_tree_upto(node, fuel, start, end));
            },
        }
    }
}

pub(crate) proof fn lemma_no_overlap_before_first<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    start: int,
    end: int,
)
    requires
        tree_ok(node),
        end <= first_start_of(node),
    ensures
        !overlaps_tree(node, start, end),
{
    lemma_tree_ok_implies_struct(node);
    lemma_no_overlap_before_first_fuel(node, FUEL(), start, end);
}

pub(crate) proof fn lemma_no_overlap_after_last_fuel<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
    start: int,
    end: int,
)
    requires
        tree_struct_upto(node, fuel),
        start >= last_end_of(node),
    ensures
        !overlaps_tree_upto(node, fuel, start, end),
    decreases fuel,
{
    if fuel == 0 {
        assert(node.is_none());
        assert(!overlaps_tree_upto(node, fuel, start, end));
    } else {
        match node {
            None => {
                assert(!overlaps_tree_upto(node, fuel, start, end));
            },
            Some(x) => {
                assert(node_fields_ok(x));
                assert(tree_struct_upto(&x.left, (fuel - 1) as nat));
                assert(tree_struct_upto(&x.right, (fuel - 1) as nat));
                assert(start >= x.last_end@);
                assert(x.last_end@ >= own_end(x));
                assert(!(start < own_end(x) && own_start(x) < end));
                assert(overlaps_tree_upto(node, fuel, start, end) == (
                    overlaps_tree_upto(&x.left, (fuel - 1) as nat, start, end)
                        || (start < own_end(x) && own_start(x) < end)
                        || overlaps_tree_upto(&x.right, (fuel - 1) as nat, start, end)
                ));
                match &x.left {
                    None => {
                        assert(!overlaps_tree_upto(
                            &x.left, (fuel - 1) as nat, start, end,
                        ));
                    },
                    Some(l) => {
                        assert(l.last_end@ <= own_start(x));
                        assert(own_start(x) < own_end(x));
                        assert(own_end(x) <= x.last_end@);
                        assert(start >= l.last_end@);
                        assert(start >= last_end_of(&x.left));
                        lemma_no_overlap_after_last_fuel(
                            &x.left, (fuel - 1) as nat, start, end,
                        );
                    },
                }
                match &x.right {
                    None => {
                        assert(!overlaps_tree_upto(
                            &x.right, (fuel - 1) as nat, start, end,
                        ));
                    },
                    Some(r) => {
                        assert(x.last_end@ == r.last_end@);
                        assert(last_end_of(node) == last_end_of(&x.right));
                        assert(start >= last_end_of(&x.right));
                        lemma_no_overlap_after_last_fuel(
                            &x.right, (fuel - 1) as nat, start, end,
                        );
                    },
                }
                assert(!overlaps_tree_upto(&x.left, (fuel - 1) as nat, start, end));
                assert(!overlaps_tree_upto(&x.right, (fuel - 1) as nat, start, end));
                assert(!overlaps_tree_upto(node, fuel, start, end));
            },
        }
    }
}

pub(crate) proof fn lemma_no_overlap_after_last<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    start: int,
    end: int,
)
    requires
        tree_ok(node),
        start >= last_end_of(node),
    ensures
        !overlaps_tree(node, start, end),
{
    lemma_tree_ok_implies_struct(node);
    lemma_no_overlap_after_last_fuel(node, FUEL(), start, end);
}

pub(crate) proof fn lemma_children_span_and_len<R, O>(
    own_s: int,
    own_e: int,
    left: &Option<Arc<VmaNode<R, O>>>,
    right: &Option<Arc<VmaNode<R, O>>>,
)
    requires
        0 <= own_s,
        own_s < own_e,
        own_e <= MAX_ADDR(),
        tree_struct(left),
        tree_struct(right),
        match left {
            None => true,
            Some(l) => l.last_end@ <= own_s,
        },
        match right {
            None => true,
            Some(r) => own_e <= r.first_start@,
        },
    ensures
        0 <= joined_first_start(own_s, left),
        joined_first_start(own_s, left) < joined_last_end(own_e, right),
        joined_last_end(own_e, right) <= MAX_ADDR(),
        (1 + len_of(left) + len_of(right)) as int
            <= joined_last_end(own_e, right) - joined_first_start(own_s, left),
        (1 + len_of(left) + len_of(right)) <= usize::MAX as nat,
{
    match (left, right) {
        (None, None) => {
            assert(len_of(left) == 0);
            assert(len_of(right) == 0);
            assert(own_e - own_s >= 1);
        },
        (Some(l), None) => {
            assert(tree_struct_upto(left, FUEL()));
            assert(node_fields_ok(l));
            assert(span_bound(l));
            assert(len_of(left) == l.subtree_len as nat);
            assert(len_of(right) == 0);
            assert(l.first_start@ >= 0);
            assert(l.last_end@ <= own_s);
            assert((l.subtree_len as int) <= l.last_end@ - l.first_start@);
            assert((1 + len_of(left) + len_of(right)) as int <= own_e - l.first_start@);
            assert(own_e - l.first_start@ <= MAX_ADDR());
        },
        (None, Some(r)) => {
            assert(tree_struct_upto(right, FUEL()));
            assert(node_fields_ok(r));
            assert(span_bound(r));
            assert(len_of(left) == 0);
            assert(len_of(right) == r.subtree_len as nat);
            assert(r.first_start@ >= own_e);
            assert(own_s < own_e);
            assert(r.last_end@ <= MAX_ADDR());
            assert((r.subtree_len as int) <= r.last_end@ - r.first_start@);
            assert((1 + len_of(left) + len_of(right)) as int <= r.last_end@ - own_s);
            assert(r.last_end@ - own_s <= MAX_ADDR());
        },
        (Some(l), Some(r)) => {
            assert(tree_struct_upto(left, FUEL()));
            assert(tree_struct_upto(right, FUEL()));
            assert(node_fields_ok(l));
            assert(node_fields_ok(r));
            assert(span_bound(l));
            assert(span_bound(r));
            assert(len_of(left) == l.subtree_len as nat);
            assert(len_of(right) == r.subtree_len as nat);
            assert(l.last_end@ <= own_s);
            assert(own_s < own_e);
            assert(own_e <= r.first_start@);
            assert(l.first_start@ >= 0);
            assert(r.last_end@ <= MAX_ADDR());
            assert((l.subtree_len as int) <= l.last_end@ - l.first_start@);
            assert((r.subtree_len as int) <= r.last_end@ - r.first_start@);
            assert((1 + len_of(left) + len_of(right)) as int <= r.last_end@ - l.first_start@);
            assert(r.last_end@ - l.first_start@ <= MAX_ADDR());
        },
    }
}





pub(crate) proof fn lemma_member_range_bounds<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    start: int,
    end: int,
)
    requires
        tree_ok(node),
        member_range(node, start, end),
    ensures
        node is Some,
        first_start_of(node) <= start,
        start < end,
        end <= last_end_of(node),
{
    lemma_tree_ok_implies_struct(node);
    lemma_member_bounds_fuel(node, FUEL(), start, end);
    match node {
        None => {},
        Some(x) => {
            assert(first_start_of(node) == x.first_start@);
            assert(last_end_of(node) == x.last_end@);
            assert(x.first_start@ <= start);
            assert(start < end);
            assert(end <= x.last_end@);
        },
    }
}

pub(crate) proof fn lemma_node_member_bounds<R, O>(
    node: &Arc<VmaNode<R, O>>,
    start: int,
    end: int,
)
    requires
        tree_ok_node(node),
        node_member_range(node, start, end),
    ensures
        node.first_start@ <= start,
        end <= node.last_end@,
{
    assert(tree_ok(&node.left));
    assert(tree_ok(&node.right));
    lemma_tree_ok_implies_struct(&node.left);
    lemma_tree_ok_implies_struct(&node.right);
    lemma_tree_ok_height_le_127(&node.left);
    lemma_tree_ok_height_le_127(&node.right);
    assert(height_of(&node.left) < 129);
    assert(height_of(&node.right) < 129);
    lemma_tree_struct_upto_reduce_to(&node.left, FUEL(), 129);
    lemma_tree_struct_upto_reduce_to(&node.right, FUEL(), 129);
    if member_range_upto(&node.left, 129, start, end) {
        lemma_member_bounds_fuel(&node.left, 129, start, end);
        assert(node.left is Some);
        assert(node.first_start@ == first_start_of(&node.left));
        assert(first_start_of(&node.left) <= start);
        assert(end <= last_end_of(&node.left));
        assert(last_end_of(&node.left) <= own_start(node));
        assert(own_start(node) < own_end(node));
        assert(own_end(node) <= node.last_end@);
    } else if start == own_start(node) && end == own_end(node) {
        assert(node.first_start@ <= own_start(node));
        assert(own_end(node) <= node.last_end@);
    } else {
        assert(member_range_upto(&node.right, 129, start, end));
        lemma_member_bounds_fuel(&node.right, 129, start, end);
        assert(node.right is Some);
        assert(node.first_start@ <= own_start(node));
        assert(own_start(node) < own_end(node));
        assert(own_end(node) <= node.right->0.first_start@);
        assert(node.right->0.first_start@ <= start);
        assert(end <= last_end_of(&node.right));
        assert(node.last_end@ == last_end_of(&node.right));
    }
}

pub(crate) proof fn lemma_overlaps_fuel_eq_height<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    fuel: nat,
    other: nat,
    start: int,
    end: int,
)
    requires
        1 <= fuel,
        fuel <= other,
        tree_struct_upto(node, fuel),
        height_of(node) < fuel,
    ensures
        overlaps_tree_upto(node, fuel, start, end)
            == overlaps_tree_upto(node, other, start, end),
    decreases fuel,
{
    if fuel == 1 {
        match node {
            None => {
                assert(!overlaps_tree_upto(node, fuel, start, end));
                match node {
                    None => {},
                    Some(x) => {
                        assert(false);
                    },
                }
                assert(!overlaps_tree_upto(node, other, start, end));
            },
            Some(x) => {
                assert(node_fields_ok(x));
                assert(height_ok(x));
                assert(height_of(node) == x.height as nat);
                assert((x.height as nat) >= 1);
                assert(false);
            },
        }
    } else {
        match node {
            None => {
                assert(!overlaps_tree_upto(node, fuel, start, end));
                assert(!overlaps_tree_upto(node, other, start, end));
            },
            Some(x) => {
                assert(node_fields_ok(x));
                assert(height_ok(x));
                assert(height_of(node) == x.height as nat);
                assert((x.height as nat) < fuel);
                assert(height_of(&x.left) == left_height(x));
                assert(height_of(&x.right) == right_height(x));
                assert(height_of(&x.left) < (fuel - 1) as nat);
                assert(height_of(&x.right) < (fuel - 1) as nat);
                assert(tree_struct_upto(&x.left, (fuel - 1) as nat));
                assert(tree_struct_upto(&x.right, (fuel - 1) as nat));
                assert(fuel - 1 >= 1);
                assert((fuel - 1) as nat <= (other - 1) as nat);
                lemma_overlaps_fuel_eq_height(
                    &x.left,
                    (fuel - 1) as nat,
                    (other - 1) as nat,
                    start,
                    end,
                );
                lemma_overlaps_fuel_eq_height(
                    &x.right,
                    (fuel - 1) as nat,
                    (other - 1) as nat,
                    start,
                    end,
                );
                assert(overlaps_tree_upto(node, fuel, start, end)
                    == (overlaps_tree_upto(&x.left, (fuel - 1) as nat, start, end)
                        || (start < x.entry.snapshot.range.end@
                            && x.entry.snapshot.range.start@ < end)
                        || overlaps_tree_upto(&x.right, (fuel - 1) as nat, start, end)));
                assert(overlaps_tree_upto(node, other, start, end)
                    == (overlaps_tree_upto(&x.left, (other - 1) as nat, start, end)
                        || (start < x.entry.snapshot.range.end@
                            && x.entry.snapshot.range.start@ < end)
                        || overlaps_tree_upto(&x.right, (other - 1) as nat, start, end)));
            },
        }
    }
}

pub(crate) proof fn lemma_overlaps_tree_wide<R, O>(
    node: &Option<Arc<VmaNode<R, O>>>,
    start: int,
    end: int,
)
    requires
        tree_ok(node),
    ensures
        overlaps_tree_upto(node, 129, start, end) == overlaps_tree(node, start, end),
{
    assert(FUEL() == 130);
    lemma_tree_ok_implies_struct(node);
    lemma_tree_ok_height_le_127(node);
    assert(height_of(node) <= 127);
    assert(height_of(node) < 130);
    lemma_tree_struct_upto_reduce(node, FUEL());
    assert(tree_struct_upto(node, 129));
    assert(height_of(node) < 129);
    lemma_overlaps_fuel_eq_height(node, 129, FUEL(), start, end);
}

pub(crate) proof fn lemma_tree_ok_node_member_decompose<R, O>(
    node: &Arc<VmaNode<R, O>>,
)
    requires
        tree_ok_node(node),
    ensures
        forall|s: int, e: int|
            node_member_range(node, s, e) <==> (
                member_range(&node.left, s, e)
                    || (own_start(node) == s && own_end(node) == e)
                    || member_range(&node.right, s, e)
            ),
{
    assert(tree_ok(&node.left));
    assert(tree_ok(&node.right));
    lemma_tree_ok_height_le_127(&node.left);
    lemma_tree_ok_height_le_127(&node.right);
    assert forall|s: int, e: int|
        node_member_range(node, s, e) <==> (
            member_range(&node.left, s, e)
                || (own_start(node) == s && own_end(node) == e)
                || member_range(&node.right, s, e)
        )
    by {
        lemma_tree_ok_member_wide(&node.left, 129, s, e);
        lemma_tree_ok_member_wide(&node.right, 129, s, e);
        assert(member_range_upto(&node.left, 129, s, e)
            <==> member_range(&node.left, s, e));
        assert(member_range_upto(&node.right, 129, s, e)
            <==> member_range(&node.right, s, e));
    };
}

pub(crate) proof fn lemma_membership_same_trans<R, O>(
    a: &Arc<VmaNode<R, O>>,
    b: &Arc<VmaNode<R, O>>,
    c: &Arc<VmaNode<R, O>>,
)
    requires
        node_membership_same(a, b),
        node_membership_same(b, c),
    ensures
        node_membership_same(a, c),
{
    assert forall|s: int, e: int|
        node_member_range(a, s, e) <==> node_member_range(c, s, e)
    by {
        assert(node_member_range(a, s, e) <==> node_member_range(b, s, e));
        assert(node_member_range(b, s, e) <==> node_member_range(c, s, e));
    };
}

pub(crate) proof fn lemma_replace_left_membership_same<R, O>(
    old: &Arc<VmaNode<R, O>>,
    new_node: &Arc<VmaNode<R, O>>,
)
    requires
        old.left is Some,
        new_node.left is Some,
        match (&old.left, &new_node.left) {
            (Some(a), Some(b)) => node_membership_same(a, b),
            _ => false,
        },
        new_node.right == old.right,
        entry_start(&new_node.entry) == entry_start(&old.entry),
        entry_end(&new_node.entry) == entry_end(&old.entry),
        tree_ok(&old.left),
        tree_struct(&new_node.left),
        height_of(&old.left) < 129,
        height_of(&new_node.left) < 129,
    ensures
        node_membership_same(old, new_node),
{
    assert(own_start(old) == own_start(new_node));
    assert(own_end(old) == own_end(new_node));
    assert forall|s: int, e: int|
        node_member_range(old, s, e) <==> node_member_range(new_node, s, e)
    by {
        assert(member_range_upto(&new_node.right, 129, s, e)
            == member_range_upto(&old.right, 129, s, e));
        match (&old.left, &new_node.left) {
            (Some(a), Some(b)) => {
                lemma_tree_ok_member_wide(&old.left, 129, s, e);
                lemma_tree_struct_upto_reduce_to(&new_node.left, FUEL(), 129);
                lemma_member_fuel_eq_height(&new_node.left, 129, FUEL(), s, e);
                assert(member_range(&old.left, s, e)
                    == member_range_upto(&old.left, 129, s, e));
                assert(member_range(&new_node.left, s, e)
                    == member_range_upto(&new_node.left, 129, s, e));
                assert(member_range(&old.left, s, e)
                    <==> node_member_range(a, s, e));
                assert(member_range(&new_node.left, s, e)
                    <==> node_member_range(b, s, e));
                assert(node_member_range(a, s, e)
                    <==> node_member_range(b, s, e));
            },
            _ => {},
        }
    };
}

pub(crate) proof fn lemma_replace_right_membership_same<R, O>(
    old: &Arc<VmaNode<R, O>>,
    new_node: &Arc<VmaNode<R, O>>,
)
    requires
        old.right is Some,
        new_node.right is Some,
        match (&old.right, &new_node.right) {
            (Some(a), Some(b)) => node_membership_same(a, b),
            _ => false,
        },
        new_node.left == old.left,
        entry_start(&new_node.entry) == entry_start(&old.entry),
        entry_end(&new_node.entry) == entry_end(&old.entry),
        tree_ok(&old.right),
        tree_struct(&new_node.right),
        height_of(&old.right) < 129,
        height_of(&new_node.right) < 129,
    ensures
        node_membership_same(old, new_node),
{
    assert(own_start(old) == own_start(new_node));
    assert(own_end(old) == own_end(new_node));
    assert forall|s: int, e: int|
        node_member_range(old, s, e) <==> node_member_range(new_node, s, e)
    by {
        assert(member_range_upto(&new_node.left, 129, s, e)
            == member_range_upto(&old.left, 129, s, e));
        match (&old.right, &new_node.right) {
            (Some(a), Some(b)) => {
                lemma_tree_ok_member_wide(&old.right, 129, s, e);
                lemma_tree_struct_upto_reduce_to(&new_node.right, FUEL(), 129);
                lemma_member_fuel_eq_height(&new_node.right, 129, FUEL(), s, e);
                assert(member_range(&old.right, s, e)
                    == member_range_upto(&old.right, 129, s, e));
                assert(member_range(&new_node.right, s, e)
                    == member_range_upto(&new_node.right, 129, s, e));
                assert(member_range(&old.right, s, e)
                    <==> node_member_range(a, s, e));
                assert(member_range(&new_node.right, s, e)
                    <==> node_member_range(b, s, e));
                assert(node_member_range(a, s, e)
                    <==> node_member_range(b, s, e));
            },
            _ => {},
        }
    };
}

} // verus!
