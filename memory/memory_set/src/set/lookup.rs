#[cfg(verus_only)]
use vstd::std_specs::iter::IteratorSpec;

use super::*;

#[cfg(verus_only)]
verus! {
use ax_memory_addr::verification::addr_to_usize;
use vstd::seq::Seq;
use vstd::set::Set;
use vstd::std_specs::btree::{
    btree_map_inv, btree_map_wf, key_obeys_cmp_spec,
};
use vstd::std_specs::cmp::OrdSpec;

broadcast use {
    vstd::std_specs::btree::group_btree_axioms,
    vstd::std_specs::iter::group_iter_axioms,
};

pub open spec fn key_candidate<B: MappingBackend>(
    kind: u8,
    key: B::Addr,
    a: Option<B::Addr>,
    b: Option<B::Addr>,
) -> bool {
    let kv = addr_to_usize(key);
    if kind == 0 {
        match a {
            Some(bound) => kv <= addr_to_usize(bound),
            None => false,
        }
    } else if kind == 1 {
        match a {
            Some(bound) => kv < addr_to_usize(bound),
            None => false,
        }
    } else if kind == 2 {
        match a {
            Some(bound) => addr_to_usize(bound) <= kv,
            None => false,
        }
    } else if kind == 3 {
        match a {
            Some(bound) => addr_to_usize(bound) < kv,
            None => false,
        }
    } else if kind == 4 {
        match (a, b) {
            (Some(start), Some(end)) => {
                addr_to_usize(start) <= kv && kv < addr_to_usize(end)
            },
            _ => false,
        }
    } else {
        kind == 5
    }
}

pub open spec fn remaining_has_key_audit<B: MappingBackend>(
    remaining: Seq<(&B::Addr, &MemoryArea<B>)>,
    key: B::Addr,
) -> bool {
    exists|i: int|
        0 <= i && i < remaining.len() && *remaining[i].0 == key
}
}

/// Scans the published keys once and returns the numerically least and
/// greatest keys satisfying the selected lookup predicate.
#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            ax_memory_addr::verification::addr_laws::<B::Addr>(),
            vstd::laws_cmp::obeys_cmp::<B::Addr>(),
            vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
            vstd::std_specs::btree::btree_map_inv(map),
            kind <= 5,
            kind <= 3 ==> a is Some,
            kind == 4 ==> (a is Some && b is Some),
        ensures
            match ret.0 {
                Some(found) => {
                    &&& map@.dom().contains(found)
                    &&& crate::set::lookup::key_candidate::<B>(kind, found, a, b)
                    &&& forall|other: B::Addr|
                        map@.dom().contains(other)
                            && crate::set::lookup::key_candidate::<B>(kind, other, a, b)
                        ==> ax_memory_addr::verification::addr_to_usize(found)
                            <= ax_memory_addr::verification::addr_to_usize(other)
                },
                None => forall|other: B::Addr|
                    map@.dom().contains(other)
                        && crate::set::lookup::key_candidate::<B>(kind, other, a, b)
                    ==> false,
            },
            match ret.1 {
                Some(found) => {
                    &&& map@.dom().contains(found)
                    &&& crate::set::lookup::key_candidate::<B>(kind, found, a, b)
                    &&& forall|other: B::Addr|
                        map@.dom().contains(other)
                            && crate::set::lookup::key_candidate::<B>(kind, other, a, b)
                        ==> ax_memory_addr::verification::addr_to_usize(found)
                            >= ax_memory_addr::verification::addr_to_usize(other)
                },
                None => forall|other: B::Addr|
                    map@.dom().contains(other)
                        && crate::set::lookup::key_candidate::<B>(kind, other, a, b)
                    ==> false,
            },
    )
)]
pub(crate) fn scan_keys_audit<B: MappingBackend>(
    map: &BTreeMap<B::Addr, MemoryArea<B>>,
    kind: u8,
    a: Option<B::Addr>,
    b: Option<B::Addr>,
) -> (Option<B::Addr>, Option<B::Addr>) {
    let mut iter = map.iter();
    let mut min_found: Option<B::Addr> = None;
    let mut max_found: Option<B::Addr> = None;
    #[cfg(verus_only)]
    proof_decl! {
        let ghost mut processed: Set<B::Addr> = Set::empty();
    }
    #[cfg(verus_only)]
    proof! {
        assert(ax_memory_addr::verification::addr_laws::<B::Addr>());
        assert(ax_memory_addr::verification::addr_ordering_consistent::<B::Addr>());
        assert(ax_memory_addr::verification::addr_conversion_consistent::<B::Addr>());
        assert(vstd::laws_cmp::obeys_cmp::<B::Addr>());
        assert(vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>());
        assert(vstd::std_specs::btree::btree_map_inv(map));
        assert(vstd::std_specs::btree::btree_map_wf(map));
        assert(iter.obeys_prophetic_iter_laws());
        assert(iter.remaining().len() == map@.dom().len());
        assert(iter.remaining().no_duplicates());
        assert forall|i: int| 0 <= i && i < iter.remaining().len() implies (
            map@.dom().contains(*iter.remaining()[i].0)
                && map@[*iter.remaining()[i].0] == *iter.remaining()[i].1
        ) by {};
        assert forall|k: B::Addr| map@.dom().contains(k)
            implies crate::set::lookup::remaining_has_key_audit::<B>(iter.remaining(), k)
        by {
            assert(iter.remaining().contains((&k, &map@[k])));
        };
        assert(processed.subset_of(map@.dom()));
        assert(forall|k: B::Addr| processed.contains(k)
            ==> !crate::set::lookup::remaining_has_key_audit::<B>(iter.remaining(), k));
        assert(forall|k: B::Addr|
            map@.dom().contains(k) && !processed.contains(k)
                ==> crate::set::lookup::remaining_has_key_audit::<B>(iter.remaining(), k));
        assert(forall|k: B::Addr|
            processed.contains(k) && crate::set::lookup::key_candidate::<B>(kind, k, a, b)
                ==> false);
    }
    #[cfg_attr(
        verus_only,
        verus_spec(
            invariant
                iter.obeys_prophetic_iter_laws(),
                ax_memory_addr::verification::addr_laws::<B::Addr>(),
                ax_memory_addr::verification::addr_ordering_consistent::<B::Addr>(),
                ax_memory_addr::verification::addr_conversion_consistent::<B::Addr>(),
                ax_memory_addr::verification::into_usize_obeys::<B::Addr>(),
                vstd::laws_cmp::obeys_cmp::<B::Addr>(),
                vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
                vstd::std_specs::btree::btree_map_inv(map),
                kind <= 5,
                kind <= 3 ==> a is Some,
                kind == 4 ==> (a is Some && b is Some),
                processed.subset_of(map@.dom()),
                iter.remaining().no_duplicates(),
                forall|i: int| 0 <= i && i < iter.remaining().len() ==> (
                    map@.dom().contains(*iter.remaining()[i].0)
                        && map@[*iter.remaining()[i].0] == *iter.remaining()[i].1
                ),
                forall|k: B::Addr| processed.contains(k)
                    ==> !crate::set::lookup::remaining_has_key_audit::<B>(iter.remaining(), k),
                forall|k: B::Addr|
                    map@.dom().contains(k) && !processed.contains(k)
                        ==> crate::set::lookup::remaining_has_key_audit::<B>(iter.remaining(), k),
                match min_found {
                    Some(m) => {
                        &&& map@.dom().contains(m)
                        &&& crate::set::lookup::key_candidate::<B>(kind, m, a, b)
                        &&& forall|k: B::Addr|
                            processed.contains(k)
                                && crate::set::lookup::key_candidate::<B>(kind, k, a, b)
                            ==> ax_memory_addr::verification::addr_to_usize(m)
                                <= ax_memory_addr::verification::addr_to_usize(k)
                    },
                    None => forall|k: B::Addr|
                        processed.contains(k)
                            && crate::set::lookup::key_candidate::<B>(kind, k, a, b)
                        ==> false,
                },
                match max_found {
                    Some(m) => {
                        &&& map@.dom().contains(m)
                        &&& crate::set::lookup::key_candidate::<B>(kind, m, a, b)
                        &&& forall|k: B::Addr|
                            processed.contains(k)
                                && crate::set::lookup::key_candidate::<B>(kind, k, a, b)
                            ==> ax_memory_addr::verification::addr_to_usize(m)
                                >= ax_memory_addr::verification::addr_to_usize(k)
                    },
                    None => forall|k: B::Addr|
                        processed.contains(k)
                            && crate::set::lookup::key_candidate::<B>(kind, k, a, b)
                        ==> false,
                },
            ensures
                iter.remaining().len() == 0,
            decreases
                iter.remaining().len(),
        )
    )]
    loop {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost before_remaining = iter.remaining();
        }
        #[cfg(verus_only)]
        proof! {
            assert(before_remaining == iter.remaining());
            assert(before_remaining.no_duplicates());
            assert forall|k: B::Addr| processed.contains(k)
                implies !crate::set::lookup::remaining_has_key_audit::<B>(before_remaining, k)
            by {};
            assert forall|k: B::Addr|
                map@.dom().contains(k) && !processed.contains(k)
                implies crate::set::lookup::remaining_has_key_audit::<B>(before_remaining, k)
            by {};
        }
        let next = iter.next();
        match next {
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(before_remaining.len() == 0);
                    assert(iter.remaining().len() == 0);
                    assert forall|k: B::Addr| map@.dom().contains(k)
                        implies processed.contains(k)
                    by {
                        if map@.dom().contains(k) && !processed.contains(k) {
                            assert(crate::set::lookup::remaining_has_key_audit::<B>(
                                before_remaining,
                                k,
                            ));
                        }
                    };
                }
                break;
            }
            Some((key_ref, _area)) => {
                let key = *key_ref;
                #[cfg(verus_only)]
                proof! {
                    assert(before_remaining.len() > 0);
                    assert(iter.remaining() == before_remaining.drop_first());
                    assert(*key_ref == *before_remaining[0].0);
                    assert(map@.dom().contains(key));
                    assert(!processed.contains(key));
                    assert(iter.obeys_prophetic_iter_laws());
                }
                let key_value: usize = key.into();
                #[cfg(verus_only)]
                proof! {
                    assert(key_value as int == addr_to_usize(key));
                }
                let is_candidate = if kind == 0 {
                    #[cfg(verus_only)]
                    proof! { assert(a is Some); }
                    let a_bound = a.unwrap();
                    let a_value: usize = a_bound.into();
                    #[cfg(verus_only)]
                    proof! {
                        assert(a_value as int == addr_to_usize(a_bound));
                    }
                    key_value <= a_value
                } else if kind == 1 {
                    #[cfg(verus_only)]
                    proof! { assert(a is Some); }
                    let a_bound = a.unwrap();
                    let a_value: usize = a_bound.into();
                    #[cfg(verus_only)]
                    proof! {
                        assert(a_value as int == addr_to_usize(a_bound));
                    }
                    key_value < a_value
                } else if kind == 2 {
                    #[cfg(verus_only)]
                    proof! { assert(a is Some); }
                    let a_bound = a.unwrap();
                    let a_value: usize = a_bound.into();
                    #[cfg(verus_only)]
                    proof! {
                        assert(a_value as int == addr_to_usize(a_bound));
                    }
                    a_value <= key_value
                } else if kind == 3 {
                    #[cfg(verus_only)]
                    proof! { assert(a is Some); }
                    let a_bound = a.unwrap();
                    let a_value: usize = a_bound.into();
                    #[cfg(verus_only)]
                    proof! {
                        assert(a_value as int == addr_to_usize(a_bound));
                    }
                    a_value < key_value
                } else if kind == 4 {
                    #[cfg(verus_only)]
                    proof! { assert(a is Some && b is Some); }
                    let a_bound = a.unwrap();
                    let b_bound = b.unwrap();
                    let a_value: usize = a_bound.into();
                    let b_value: usize = b_bound.into();
                    #[cfg(verus_only)]
                    proof! {
                        assert(a_value as int == addr_to_usize(a_bound));
                        assert(b_value as int == addr_to_usize(b_bound));
                    }
                    a_value <= key_value && key_value < b_value
                } else {
                    kind == 5
                };
                #[cfg(verus_only)]
                proof! {
                    assert(kind == 0 || kind == 1 || kind == 2
                        || kind == 3 || kind == 4 || kind == 5);
                    assert(is_candidate
                        == crate::set::lookup::key_candidate::<B>(kind, key, a, b));
                }
                let mut new_min = min_found;
                let mut new_max = max_found;
                if is_candidate {
                    match min_found {
                        None => {
                            new_min = Some(key);
                        }
                        Some(current) => {
                            let current_value: usize = current.into();
                            #[cfg(verus_only)]
                            proof! {
                                assert(current_value as int == addr_to_usize(current));
                            }
                            if key_value < current_value {
                                new_min = Some(key);
                            }
                        }
                    }
                    match max_found {
                        None => {
                            new_max = Some(key);
                        }
                        Some(current) => {
                            let current_value: usize = current.into();
                            #[cfg(verus_only)]
                            proof! {
                                assert(current_value as int == addr_to_usize(current));
                            }
                            if current_value < key_value {
                                new_max = Some(key);
                            }
                        }
                    }
                }
                #[cfg(verus_only)]
                proof! {
                    let next_processed = processed.insert(key);
                    assert(next_processed.subset_of(map@.dom()));
                    assert forall|other: B::Addr|
                        next_processed.contains(other)
                        implies !crate::set::lookup::remaining_has_key_audit::<B>(
                            iter.remaining(),
                            other,
                        )
                    by {
                        if other == key {
                            assert forall|i: int|
                                0 <= i && i < iter.remaining().len()
                                implies *iter.remaining()[i].0 != key
                            by {
                                assert(iter.remaining()[i] == before_remaining[i + 1]);
                            };
                            assert(!crate::set::lookup::remaining_has_key_audit::<B>(
                                iter.remaining(),
                                other,
                            ));
                        } else {
                            assert(processed.contains(other));
                        }
                    };
                    assert forall|other: B::Addr|
                        map@.dom().contains(other) && !next_processed.contains(other)
                        implies crate::set::lookup::remaining_has_key_audit::<B>(
                            iter.remaining(),
                            other,
                        )
                    by {
                        if other == key {
                            assert(false);
                        } else {
                            assert(!processed.contains(other));
                            assert(crate::set::lookup::remaining_has_key_audit::<B>(
                                before_remaining,
                                other,
                            ));
                            let idx = choose|i: int|
                                0 <= i && i < before_remaining.len()
                                    && *before_remaining[i].0 == other;
                            assert(idx > 0);
                            assert(iter.remaining()[idx - 1] == before_remaining[idx]);
                        }
                    };
                    assert(crate::set::lookup::key_candidate::<B>(kind, key, a, b)
                        == is_candidate);
                    assert(is_candidate ==> match new_min {
                        Some(m) => {
                            &&& map@.dom().contains(m)
                            &&& crate::set::lookup::key_candidate::<B>(kind, m, a, b)
                            &&& forall|k: B::Addr|
                                next_processed.contains(k)
                                    && crate::set::lookup::key_candidate::<B>(kind, k, a, b)
                                ==> addr_to_usize(m) <= addr_to_usize(k)
                        },
                        None => forall|k: B::Addr|
                            next_processed.contains(k)
                                && crate::set::lookup::key_candidate::<B>(kind, k, a, b)
                            ==> false,
                    });
                    assert(!is_candidate ==> match new_min {
                        Some(m) => {
                            &&& map@.dom().contains(m)
                            &&& crate::set::lookup::key_candidate::<B>(kind, m, a, b)
                            &&& forall|k: B::Addr|
                                next_processed.contains(k)
                                    && crate::set::lookup::key_candidate::<B>(kind, k, a, b)
                                ==> addr_to_usize(m) <= addr_to_usize(k)
                        },
                        None => forall|k: B::Addr|
                            next_processed.contains(k)
                                && crate::set::lookup::key_candidate::<B>(kind, k, a, b)
                            ==> false,
                    });
                    assert(match new_min {
                        Some(m) => {
                            &&& map@.dom().contains(m)
                            &&& crate::set::lookup::key_candidate::<B>(kind, m, a, b)
                            &&& forall|k: B::Addr|
                                next_processed.contains(k)
                                    && crate::set::lookup::key_candidate::<B>(kind, k, a, b)
                                ==> addr_to_usize(m) <= addr_to_usize(k)
                        },
                        None => forall|k: B::Addr|
                            next_processed.contains(k)
                                && crate::set::lookup::key_candidate::<B>(kind, k, a, b)
                            ==> false,
                    });
                    assert(match new_max {
                        Some(m) => {
                            &&& map@.dom().contains(m)
                            &&& crate::set::lookup::key_candidate::<B>(kind, m, a, b)
                            &&& forall|k: B::Addr|
                                next_processed.contains(k)
                                    && crate::set::lookup::key_candidate::<B>(kind, k, a, b)
                                ==> addr_to_usize(m) >= addr_to_usize(k)
                        },
                        None => forall|k: B::Addr|
                            next_processed.contains(k)
                                && crate::set::lookup::key_candidate::<B>(kind, k, a, b)
                            ==> false,
                    });
                    processed = next_processed;
                }
                min_found = new_min;
                max_found = new_max;
            }
        }
    }
    #[cfg(verus_only)]
    proof! {
        assert(iter.remaining().len() == 0);
        assert forall|k: B::Addr| map@.dom().contains(k) implies processed.contains(k)
        by {
            if map@.dom().contains(k) && !processed.contains(k) {
                assert(crate::set::lookup::remaining_has_key_audit::<B>(iter.remaining(), k));
            }
        };
        assert(match min_found {
            Some(m) => {
                &&& map@.dom().contains(m)
                &&& crate::set::lookup::key_candidate::<B>(kind, m, a, b)
                &&& forall|other: B::Addr|
                    map@.dom().contains(other)
                        && crate::set::lookup::key_candidate::<B>(kind, other, a, b)
                    ==> addr_to_usize(m) <= addr_to_usize(other)
            },
            None => forall|other: B::Addr|
                map@.dom().contains(other)
                    && crate::set::lookup::key_candidate::<B>(kind, other, a, b)
                ==> false,
        });
        assert(match max_found {
            Some(m) => {
                &&& map@.dom().contains(m)
                &&& crate::set::lookup::key_candidate::<B>(kind, m, a, b)
                &&& forall|other: B::Addr|
                    map@.dom().contains(other)
                        && crate::set::lookup::key_candidate::<B>(kind, other, a, b)
                    ==> addr_to_usize(m) >= addr_to_usize(other)
            },
            None => forall|other: B::Addr|
                map@.dom().contains(other)
                    && crate::set::lookup::key_candidate::<B>(kind, other, a, b)
                ==> false,
        });
    }
    (min_found, max_found)
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            ax_memory_addr::verification::addr_laws::<B::Addr>(),
            vstd::laws_cmp::obeys_cmp::<B::Addr>(),
            vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
            vstd::std_specs::btree::btree_map_inv(map),
        ensures
            match ret {
                Some(found) => {
                    &&& map@.contains_key(found)
                    &&& ax_memory_addr::verification::addr_to_usize(found)
                        <= ax_memory_addr::verification::addr_to_usize(key)
                    &&& forall|other: B::Addr|
                        map@.contains_key(other)
                            && ax_memory_addr::verification::addr_to_usize(other)
                                <= ax_memory_addr::verification::addr_to_usize(key)
                        ==> ax_memory_addr::verification::addr_to_usize(other)
                            <= ax_memory_addr::verification::addr_to_usize(found)
                },
                None => forall|other: B::Addr|
                    map@.contains_key(other)
                    ==> ax_memory_addr::verification::addr_to_usize(other)
                        > ax_memory_addr::verification::addr_to_usize(key),
            },
    )
)]
pub(crate) fn predecessor_le_key_audit<B: MappingBackend>(
    map: &BTreeMap<B::Addr, MemoryArea<B>>,
    key: B::Addr,
) -> Option<B::Addr> {
    let result = scan_keys_audit(map, 0, Some(key), Some(key)).1;
    #[cfg(verus_only)]
    proof! {
        assert(vstd::std_specs::btree::btree_map_inv(map));
        match result {
            Some(found) => {
                assert(map@.dom().contains(found));
                assert(map@.contains_key(found));
                assert(crate::set::lookup::key_candidate::<B>(
                    0,
                    found,
                    Some(key),
                    Some(key),
                ));
                assert(ax_memory_addr::verification::addr_to_usize(found)
                    <= ax_memory_addr::verification::addr_to_usize(key));
                assert forall|other: B::Addr|
                    map@.contains_key(other)
                        && ax_memory_addr::verification::addr_to_usize(other)
                            <= ax_memory_addr::verification::addr_to_usize(key)
                    implies ax_memory_addr::verification::addr_to_usize(other)
                        <= ax_memory_addr::verification::addr_to_usize(found)
                by {
                    assert(map@.dom().contains(other));
                    assert(crate::set::lookup::key_candidate::<B>(
                        0,
                        other,
                        Some(key),
                        Some(key),
                    ));
                };
            },
            None => {
                assert forall|other: B::Addr| map@.contains_key(other)
                    implies ax_memory_addr::verification::addr_to_usize(other)
                        > ax_memory_addr::verification::addr_to_usize(key)
                by {
                    assert(map@.dom().contains(other));
                    if ax_memory_addr::verification::addr_to_usize(other)
                        <= ax_memory_addr::verification::addr_to_usize(key)
                    {
                        assert(crate::set::lookup::key_candidate::<B>(
                            0,
                            other,
                            Some(key),
                            Some(key),
                        ));
                        assert(false);
                    }
                };
            },
        }
    }
    result
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            ax_memory_addr::verification::addr_laws::<B::Addr>(),
            vstd::laws_cmp::obeys_cmp::<B::Addr>(),
            vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
            vstd::std_specs::btree::btree_map_inv(map),
        ensures
            match ret {
                Some(found) => {
                    &&& map@.contains_key(found)
                    &&& ax_memory_addr::verification::addr_to_usize(found)
                        < ax_memory_addr::verification::addr_to_usize(key)
                    &&& forall|other: B::Addr|
                        map@.contains_key(other)
                            && ax_memory_addr::verification::addr_to_usize(other)
                                < ax_memory_addr::verification::addr_to_usize(key)
                        ==> ax_memory_addr::verification::addr_to_usize(other)
                            <= ax_memory_addr::verification::addr_to_usize(found)
                },
                None => forall|other: B::Addr|
                    map@.contains_key(other)
                    ==> ax_memory_addr::verification::addr_to_usize(other)
                        >= ax_memory_addr::verification::addr_to_usize(key),
            },
    )
)]
pub(crate) fn predecessor_lt_key_audit<B: MappingBackend>(
    map: &BTreeMap<B::Addr, MemoryArea<B>>,
    key: B::Addr,
) -> Option<B::Addr> {
    let result = scan_keys_audit(map, 1, Some(key), Some(key)).1;
    #[cfg(verus_only)]
    proof! {
        assert(vstd::std_specs::btree::btree_map_inv(map));
        match result {
            Some(found) => {
                assert(map@.dom().contains(found));
                assert(map@.contains_key(found));
                assert(crate::set::lookup::key_candidate::<B>(
                    1,
                    found,
                    Some(key),
                    Some(key),
                ));
                assert(ax_memory_addr::verification::addr_to_usize(found)
                    < ax_memory_addr::verification::addr_to_usize(key));
                assert forall|other: B::Addr|
                    map@.contains_key(other)
                        && ax_memory_addr::verification::addr_to_usize(other)
                            < ax_memory_addr::verification::addr_to_usize(key)
                    implies ax_memory_addr::verification::addr_to_usize(other)
                        <= ax_memory_addr::verification::addr_to_usize(found)
                by {
                    assert(map@.dom().contains(other));
                    assert(crate::set::lookup::key_candidate::<B>(
                        1,
                        other,
                        Some(key),
                        Some(key),
                    ));
                };
            },
            None => {
                assert forall|other: B::Addr| map@.contains_key(other)
                    implies ax_memory_addr::verification::addr_to_usize(other)
                        >= ax_memory_addr::verification::addr_to_usize(key)
                by {
                    assert(map@.dom().contains(other));
                    if ax_memory_addr::verification::addr_to_usize(other)
                        < ax_memory_addr::verification::addr_to_usize(key)
                    {
                        assert(crate::set::lookup::key_candidate::<B>(
                            1,
                            other,
                            Some(key),
                            Some(key),
                        ));
                        assert(false);
                    }
                };
            },
        }
    }
    result
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            ax_memory_addr::verification::addr_laws::<B::Addr>(),
            vstd::laws_cmp::obeys_cmp::<B::Addr>(),
            vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
            vstd::std_specs::btree::btree_map_inv(map),
        ensures
            match ret {
                Some(found) => {
                    &&& map@.contains_key(found)
                    &&& ax_memory_addr::verification::addr_to_usize(key)
                        <= ax_memory_addr::verification::addr_to_usize(found)
                    &&& forall|other: B::Addr|
                        map@.contains_key(other)
                            && ax_memory_addr::verification::addr_to_usize(key)
                                <= ax_memory_addr::verification::addr_to_usize(other)
                        ==> ax_memory_addr::verification::addr_to_usize(found)
                            <= ax_memory_addr::verification::addr_to_usize(other)
                },
                None => forall|other: B::Addr|
                    map@.contains_key(other)
                    ==> ax_memory_addr::verification::addr_to_usize(other)
                        < ax_memory_addr::verification::addr_to_usize(key),
            },
    )
)]
pub(crate) fn successor_ge_key_audit<B: MappingBackend>(
    map: &BTreeMap<B::Addr, MemoryArea<B>>,
    key: B::Addr,
) -> Option<B::Addr> {
    let result = scan_keys_audit(map, 2, Some(key), Some(key)).0;
    #[cfg(verus_only)]
    proof! {
        assert(vstd::std_specs::btree::btree_map_inv(map));
        match result {
            Some(found) => {
                assert(map@.dom().contains(found));
                assert(map@.contains_key(found));
                assert(crate::set::lookup::key_candidate::<B>(
                    2,
                    found,
                    Some(key),
                    Some(key),
                ));
                assert(ax_memory_addr::verification::addr_to_usize(key)
                    <= ax_memory_addr::verification::addr_to_usize(found));
                assert forall|other: B::Addr|
                    map@.contains_key(other)
                        && ax_memory_addr::verification::addr_to_usize(key)
                            <= ax_memory_addr::verification::addr_to_usize(other)
                    implies ax_memory_addr::verification::addr_to_usize(found)
                        <= ax_memory_addr::verification::addr_to_usize(other)
                by {
                    assert(map@.dom().contains(other));
                    assert(crate::set::lookup::key_candidate::<B>(
                        2,
                        other,
                        Some(key),
                        Some(key),
                    ));
                };
            },
            None => {
                assert forall|other: B::Addr| map@.contains_key(other)
                    implies ax_memory_addr::verification::addr_to_usize(other)
                        < ax_memory_addr::verification::addr_to_usize(key)
                by {
                    assert(map@.dom().contains(other));
                    if ax_memory_addr::verification::addr_to_usize(key)
                        <= ax_memory_addr::verification::addr_to_usize(other)
                    {
                        assert(crate::set::lookup::key_candidate::<B>(
                            2,
                            other,
                            Some(key),
                            Some(key),
                        ));
                        assert(false);
                    }
                };
            },
        }
    }
    result
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            ax_memory_addr::verification::addr_laws::<B::Addr>(),
            vstd::laws_cmp::obeys_cmp::<B::Addr>(),
            vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
            vstd::std_specs::btree::btree_map_inv(map),
        ensures
            match ret {
                Some(found) => {
                    &&& map@.contains_key(found)
                    &&& ax_memory_addr::verification::addr_to_usize(key)
                        < ax_memory_addr::verification::addr_to_usize(found)
                    &&& forall|other: B::Addr|
                        map@.contains_key(other)
                            && ax_memory_addr::verification::addr_to_usize(key)
                                < ax_memory_addr::verification::addr_to_usize(other)
                        ==> ax_memory_addr::verification::addr_to_usize(found)
                            <= ax_memory_addr::verification::addr_to_usize(other)
                },
                None => forall|other: B::Addr|
                    map@.contains_key(other)
                    ==> ax_memory_addr::verification::addr_to_usize(other)
                        <= ax_memory_addr::verification::addr_to_usize(key),
            },
    )
)]
pub(crate) fn successor_gt_key_audit<B: MappingBackend>(
    map: &BTreeMap<B::Addr, MemoryArea<B>>,
    key: B::Addr,
) -> Option<B::Addr> {
    let result = scan_keys_audit(map, 3, Some(key), Some(key)).0;
    #[cfg(verus_only)]
    proof! {
        assert(vstd::std_specs::btree::btree_map_inv(map));
        match result {
            Some(found) => {
                assert(map@.dom().contains(found));
                assert(map@.contains_key(found));
                assert(crate::set::lookup::key_candidate::<B>(
                    3,
                    found,
                    Some(key),
                    Some(key),
                ));
                assert(ax_memory_addr::verification::addr_to_usize(key)
                    < ax_memory_addr::verification::addr_to_usize(found));
                assert forall|other: B::Addr|
                    map@.contains_key(other)
                        && ax_memory_addr::verification::addr_to_usize(key)
                            < ax_memory_addr::verification::addr_to_usize(other)
                    implies ax_memory_addr::verification::addr_to_usize(found)
                        <= ax_memory_addr::verification::addr_to_usize(other)
                by {
                    assert(map@.dom().contains(other));
                    assert(crate::set::lookup::key_candidate::<B>(
                        3,
                        other,
                        Some(key),
                        Some(key),
                    ));
                };
            },
            None => {
                assert forall|other: B::Addr| map@.contains_key(other)
                    implies ax_memory_addr::verification::addr_to_usize(other)
                        <= ax_memory_addr::verification::addr_to_usize(key)
                by {
                    assert(map@.dom().contains(other));
                    if ax_memory_addr::verification::addr_to_usize(key)
                        < ax_memory_addr::verification::addr_to_usize(other)
                    {
                        assert(crate::set::lookup::key_candidate::<B>(
                            3,
                            other,
                            Some(key),
                            Some(key),
                        ));
                        assert(false);
                    }
                };
            },
        }
    }
    result
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            ax_memory_addr::verification::addr_laws::<B::Addr>(),
            vstd::laws_cmp::obeys_cmp::<B::Addr>(),
            vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
            vstd::std_specs::btree::btree_map_inv(map),
            ax_memory_addr::verification::addr_to_usize(start)
                <= ax_memory_addr::verification::addr_to_usize(end),
        ensures
            match ret {
                Some(found) => {
                    &&& map@.contains_key(found)
                    &&& ax_memory_addr::verification::addr_to_usize(start)
                        <= ax_memory_addr::verification::addr_to_usize(found)
                    &&& ax_memory_addr::verification::addr_to_usize(found)
                        < ax_memory_addr::verification::addr_to_usize(end)
                    &&& forall|other: B::Addr|
                        map@.contains_key(other)
                            && ax_memory_addr::verification::addr_to_usize(start)
                                <= ax_memory_addr::verification::addr_to_usize(other)
                            && ax_memory_addr::verification::addr_to_usize(other)
                                < ax_memory_addr::verification::addr_to_usize(end)
                        ==> ax_memory_addr::verification::addr_to_usize(found)
                            <= ax_memory_addr::verification::addr_to_usize(other)
                },
                None => forall|other: B::Addr|
                    map@.contains_key(other)
                    ==> !(ax_memory_addr::verification::addr_to_usize(start)
                        <= ax_memory_addr::verification::addr_to_usize(other)
                        && ax_memory_addr::verification::addr_to_usize(other)
                            < ax_memory_addr::verification::addr_to_usize(end)),
            },
    )
)]
pub(crate) fn first_in_range_key_audit<B: MappingBackend>(
    map: &BTreeMap<B::Addr, MemoryArea<B>>,
    start: B::Addr,
    end: B::Addr,
) -> Option<B::Addr> {
    let result = scan_keys_audit(map, 4, Some(start), Some(end)).0;
    #[cfg(verus_only)]
    proof! {
        assert(vstd::std_specs::btree::btree_map_inv(map));
        match result {
            Some(found) => {
                assert(map@.dom().contains(found));
                assert(map@.contains_key(found));
                assert(crate::set::lookup::key_candidate::<B>(
                    4,
                    found,
                    Some(start),
                    Some(end),
                ));
                assert(ax_memory_addr::verification::addr_to_usize(start)
                    <= ax_memory_addr::verification::addr_to_usize(found));
                assert(ax_memory_addr::verification::addr_to_usize(found)
                    < ax_memory_addr::verification::addr_to_usize(end));
                assert forall|other: B::Addr|
                    map@.contains_key(other)
                        && ax_memory_addr::verification::addr_to_usize(start)
                            <= ax_memory_addr::verification::addr_to_usize(other)
                        && ax_memory_addr::verification::addr_to_usize(other)
                            < ax_memory_addr::verification::addr_to_usize(end)
                    implies ax_memory_addr::verification::addr_to_usize(found)
                        <= ax_memory_addr::verification::addr_to_usize(other)
                by {
                    assert(map@.dom().contains(other));
                    assert(crate::set::lookup::key_candidate::<B>(
                        4,
                        other,
                        Some(start),
                        Some(end),
                    ));
                };
            },
            None => {
                assert forall|other: B::Addr| map@.contains_key(other)
                    implies !(
                        ax_memory_addr::verification::addr_to_usize(start)
                            <= ax_memory_addr::verification::addr_to_usize(other)
                            && ax_memory_addr::verification::addr_to_usize(other)
                                < ax_memory_addr::verification::addr_to_usize(end)
                    )
                by {
                    assert(map@.dom().contains(other));
                    if ax_memory_addr::verification::addr_to_usize(start)
                        <= ax_memory_addr::verification::addr_to_usize(other)
                        && ax_memory_addr::verification::addr_to_usize(other)
                            < ax_memory_addr::verification::addr_to_usize(end)
                    {
                        assert(crate::set::lookup::key_candidate::<B>(
                            4,
                            other,
                            Some(start),
                            Some(end),
                        ));
                        assert(false);
                    }
                };
            },
        }
    }
    result
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            ax_memory_addr::verification::addr_laws::<B::Addr>(),
            vstd::laws_cmp::obeys_cmp::<B::Addr>(),
            vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
            vstd::std_specs::btree::btree_map_inv(map),
        ensures
            match ret {
                Some(found) => {
                    &&& map@.contains_key(found)
                    &&& forall|other: B::Addr|
                        map@.contains_key(other)
                        ==> ax_memory_addr::verification::addr_to_usize(found)
                            <= ax_memory_addr::verification::addr_to_usize(other)
                },
                None => forall|other: B::Addr|
                    map@.contains_key(other) ==> false,
            },
    )
)]
pub(crate) fn first_key_audit<B: MappingBackend>(
    map: &BTreeMap<B::Addr, MemoryArea<B>>,
) -> Option<B::Addr> {
    let result = scan_keys_audit(map, 5, None, None).0;
    #[cfg(verus_only)]
    proof! {
        assert(vstd::std_specs::btree::btree_map_inv(map));
        match result {
            Some(found) => {
                assert(map@.dom().contains(found));
                assert(map@.contains_key(found));
                assert(crate::set::lookup::key_candidate::<B>(5, found, None, None));
                assert forall|other: B::Addr| map@.contains_key(other)
                    implies ax_memory_addr::verification::addr_to_usize(found)
                        <= ax_memory_addr::verification::addr_to_usize(other)
                by {
                    assert(map@.dom().contains(other));
                    assert(crate::set::lookup::key_candidate::<B>(5, other, None, None));
                };
            },
            None => {
                assert forall|other: B::Addr| map@.contains_key(other)
                    implies false
                by {
                    assert(map@.dom().contains(other));
                    assert(crate::set::lookup::key_candidate::<B>(5, other, None, None));
                };
            },
        }
    }
    result
}

#[cfg_attr(
    feature = "verus",
    verus_spec(
        ret => requires
            ax_memory_addr::verification::addr_laws::<B::Addr>(),
            vstd::laws_cmp::obeys_cmp::<B::Addr>(),
            vstd::std_specs::btree::key_obeys_cmp_spec::<B::Addr>(),
            vstd::std_specs::btree::btree_map_inv(areas),
            vstd::pervasive::obeys_clone_eq::<B::Addr>(),
            vstd::pervasive::obeys_clone_eq::<MemoryArea<B>>(),
        ensures
            ret@ == areas@,
            vstd::std_specs::btree::btree_map_inv(&ret),
    )
)]
pub(crate) fn clone_areas_audit<B: MappingBackend>(
    areas: &BTreeMap<B::Addr, MemoryArea<B>>,
) -> BTreeMap<B::Addr, MemoryArea<B>> {
    let result = areas.clone();
    #[cfg(verus_only)]
    proof! {
        assert(vstd::std_specs::btree::btree_map_wf(areas));
        assert(vstd::pervasive::obeys_clone_eq::<B::Addr>());
        assert(result@.dom() == areas@.dom());
        assert forall|k: B::Addr| areas@.dom().contains(k) implies result@[k] == areas@[k] by {
            assert(vstd::pervasive::cloned(areas@[k], result@[k]));
            assert(areas@[k] == result@[k]);
        };
        assert(result@ == areas@);
        assert(vstd::std_specs::btree::btree_map_wf(&result));
        assert(vstd::std_specs::btree::btree_map_inv(&result)) by {
            assert forall|k1: B::Addr, k2: B::Addr|
                result@.contains_key(k1) && result@.contains_key(k2) && k1 != k2
                implies !(k1.cmp_spec(&k2) == core::cmp::Ordering::Equal)
            by {
                assert(areas@.contains_key(k1));
                assert(areas@.contains_key(k2));
            };
        };
    }
    result
}
