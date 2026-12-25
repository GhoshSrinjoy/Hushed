//! Exception groups. `except*` hands each clause the members it asks for, and in the end it raises the ones
//! that are left. Both times it makes a new group, as `split()` does, and nobody sees that one being
//! raised. But it has the traceback of the group that it is a part of, and its members are as deep in it as
//! they were in that one. Python can put it where an earlier group was, and new errors in it where earlier ones
//! were, so the errors and groups in it that are being followed have to be the same as well.
//!
//! A group and its parts are a family. A member counts in one of them at a time: the last one that something
//! happened to. So when all of it was raised again, there is nothing left in the handler, and otherwise what is
//! left tells which clause has it. A part that is gone stays as long as another one can still be raised or shown,
//! and the parts that ended up in the same place are counted as one.
//!
//! `except*` also catches a single error. It hands it on in a new group, which is then what is in the handler.

use super::{address, cause, context, handled, oldest_entry, traceback};
use super::{Exception, Fate, Key, Monitor, Pending, State, SwallowKey, Tally};
use indexmap::IndexSet;
use pyo3::exceptions::{PyBaseException, PyBaseExceptionGroup};
use pyo3::intern;
use pyo3::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

/// An exception in a group, or in a group in it, that isn't a group itself.
#[derive(Clone, Copy)]
pub(super) struct Member {
    pub(super) address: usize,
    class: Key,
    pub(super) logged: bool, // by itself, or with the group
}

pub(super) fn is_group(exc: &Exception<'_>) -> bool {
    exc.is_instance_of::<PyBaseExceptionGroup>()
}

/// Has Python made this group? Then it has no message.
pub(super) fn is_made_by_python(exc: &Exception<'_>) -> bool {
    let message = || exc.getattr(intern!(exc.py(), "message"))?.is_truthy();
    is_group(exc) && !message().unwrap_or(true)
}

/// The exceptions in a group and in the groups in it, and how deep in there each one is.
fn inside<'py>(exc: &Exception<'py>) -> Vec<(Exception<'py>, usize)> {
    let mut found = Vec::new();
    let mut groups = Vec::from_iter(is_group(exc).then(|| (exc.clone(), 0)));
    while let Some((group, depth)) = groups.pop() {
        let members = group.getattr(intern!(group.py(), "exceptions"));
        for member in members.and_then(|m| m.try_iter()).into_iter().flatten().flatten() {
            if let Ok(member) = member.cast_into::<PyBaseException>() {
                groups.extend(is_group(&member).then(|| (member.clone(), depth + 1)));
                found.push((member, depth + 1));
            }
        }
    }
    found
}

pub(super) fn addresses_in(exc: &Exception<'_>) -> Vec<usize> {
    inside(exc).iter().map(|(exc, _)| address(exc)).collect()
}

/// The exceptions that led to this one: its context, its cause, and those in a group.
pub(super) fn led_to<'py>(exc: &Exception<'py>) -> Vec<Exception<'py>> {
    let mut found = Vec::from_iter(context(exc));
    found.extend(cause(exc).filter(|cause| !found.iter().any(|context| context.is(cause))));
    found.extend(inside(exc).into_iter().map(|(exc, _)| exc));
    found
}

/// The addresses and the classes of a group's members.
pub(super) fn members<'py>(exc: &Exception<'py>) -> Vec<(usize, Bound<'py, PyAny>)> {
    let members = inside(exc).into_iter().filter(|(e, _)| !is_group(e));
    let mut found: Vec<_> = members.map(|(m, _)| (address(&m), m.get_type().into_any())).collect();
    found.sort_unstable_by_key(|(address, _)| *address);
    found.dedup_by_key(|(address, _)| *address);
    found
}

/// The address of each member of a group, and how deep it is in there. When Python makes a part of a group, it
/// keeps the depth. When it puts a group in a new one, all is deeper in that one.
#[derive(Clone, Default, PartialEq)]
pub(super) struct MadeOf(Vec<(usize, usize)>);

impl MadeOf {
    pub(super) fn new(exc: &Exception<'_>) -> Self {
        let members = inside(exc).into_iter().filter(|(e, _)| !is_group(e));
        let mut found: Vec<_> = members.map(|(m, depth)| (address(&m), depth)).collect();
        found.sort_unstable();
        found.dedup();
        MadeOf(found)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The same exception can be in there more than once.
    fn count(&self) -> usize {
        self.0.chunk_by(|a, b| a.0 == b.0).count()
    }

    fn has(&self, member: usize) -> bool {
        self.0.binary_search_by_key(&member, |(address, _)| *address).is_ok()
    }

    fn is_part_of(&self, whole: &MadeOf) -> bool {
        self.0.iter().all(|member| whole.0.binary_search(member).is_ok())
    }
}

impl Monitor {
    /// The errors in this group that are being followed.
    fn errors_in(&self, exc: &Exception<'_>) -> Vec<(usize, u64)> {
        let errors = inside(exc).into_iter().filter(|(e, _)| !is_group(e));
        let mut found: Vec<_> = errors.filter_map(|(e, _)| self.find(&e, false)).collect();
        found.sort_unstable();
        found.dedup();
        found
    }

    /// The families of the groups directly in this one.
    fn families_in(&self, exc: &Exception<'_>) -> Vec<u64> {
        let groups = inside(exc).into_iter().filter(|(e, depth)| *depth == 1 && is_group(e));
        let found: Vec<_> = groups.filter_map(|(e, _)| self.find(&e, false)).collect();
        let st = self.state();
        found.into_iter().filter_map(|this| st.family_of(this)).collect()
    }

    /// Someone gets to see this exception, but no traceback. If nobody has raised it, it never had one, and that
    /// is all there is to see. Then it isn't being followed, but the group that is being handled now can have it.
    pub(super) fn logged_without_traceback(&self, exc: &Exception<'_>) {
        let group = handled(exc.py()).and_then(|group| group.cast_into::<PyBaseException>().ok());
        let Some(group) = group.filter(|group| inside(group).iter().any(|(e, _)| e.is(exc))) else {
            return;
        };
        let was_raised = traceback(exc).is_some() || self.find(exc, false).is_some();
        if let Some(group) = self.find(&group, false).filter(|_| !was_raised) {
            let addresses = Vec::from_iter(addresses_in(exc).into_iter().chain([address(exc)]));
            let parts = self.state().log_in_parts(group, false, &addresses);
            self.write_news(exc.py(), &parts);
        }
    }

    /// Is this group being followed, or is it a part of one that is? A part is followed by itself from now on,
    /// and has its members. With `gather`, so does the whole one: it takes them back.
    /// `traceback` is the one that it had when something happened to it last. Only a group that Python has made can
    /// have been raised without one.
    pub(super) fn find_group(
        &self,
        exc: &Exception<'_>,
        traceback: Option<&Bound<'_, PyAny>>,
        gather: bool,
    ) -> Option<(usize, u64)> {
        let by_python = is_made_by_python(exc);
        if traceback.is_none() && !by_python {
            return None;
        }
        let newest = traceback.map_or(0, address);
        let oldest = traceback.map_or(0, |tb| address(&oldest_entry(tb)));
        // Trio takes the newest entries off: `e.with_traceback(e.__traceback__.tb_next)`
        let has_it = |p: &Pending| p.newest == newest || oldest != 0 && p.oldest == oldest;
        let (key, made_of, exc_type) = (address(exc), MadeOf::new(exc), exc.get_type().into_any());
        // nobody has seen it when Python has made it: it can have the address of an earlier one, and so can the
        // errors in it
        let known_in = by_python.then(|| (self.errors_in(exc), self.families_in(exc)));
        let seq = {
            let mut st = self.state();
            let has_the_same = |p: &Pending| {
                known_in.as_ref().is_none_or(|(errors, families)| {
                    let has = |family| p.behind.iter().any(|this| st.family_of(*this) == Some(family));
                    p.errors_among(&made_of) == *errors && families.iter().all(|family| has(*family))
                })
            };
            let this = st.pending.get(&key).map(|p| (key, p.seq));
            let is_inside = |p: &Pending| this.is_some_and(|this| p.behind.contains(&this));
            let candidates = st
                .pending
                .values()
                .filter(|p| has_it(p) && made_of.is_part_of(&p.made_of) && !is_inside(p) && has_the_same(p));
            // an earlier group can have had a traceback at the same address
            let family = candidates.max_by_key(|p| p.moved)?.family;
            let known = st
                .pending
                .get(&key)
                .filter(|p| p.family == family && has_it(p) && p.made_of == made_of);
            if let Some(p) = known.filter(|p| !gather || p.is_whole()) {
                return Some((key, p.seq));
            }
            let known = known.map(|p| p.seq);
            if known.is_none() {
                st.settle(key); // an earlier exception that had the same address
            }
            let exc_type = st.keep(&exc_type);
            let (taken, from) = st.take_members(family, |k| k != key, &made_of);
            if let Some(seq) = known {
                st.give_members(key, taken);
                return Some((key, seq));
            }
            let mut part = from?;
            if let Fate::Caught { as_type, .. } = &mut part.fate {
                *as_type = if *as_type == part.exc_type { exc_type } else { *as_type };
            }
            (part.exc_type, part.newest, part.oldest) = (exc_type, newest, oldest);
            part.made_of = made_of;
            st.follow(key, part);
            st.give_members(key, taken);
            st.seq
        };
        let behind = self.behind(exc);
        let needs_message = {
            let mut st = self.state();
            if let Some(p) = st.pending.get_mut(&key) {
                p.behind = behind;
            }
            st.needs_message(key)
        };
        if needs_message {
            self.read_message(exc);
        }
        Some((key, seq))
    }
}

impl State {
    /// The family of this group. A part can be gone, see `settle_group`.
    fn family_of(&self, (address, seq): (usize, u64)) -> Option<u64> {
        let same = |key| self.pending.get(&key).filter(|p| p.seq == seq);
        let group = same(address).or_else(|| same(gone(seq)))?;
        group.is_group().then_some(group.family)
    }

    /// Python has made this group around `errors`: those that the clauses of an `except*` raised, and the newest
    /// of them says where it was raised. Or a single one that it caught: then that error is where the group is.
    pub(super) fn takes_over(&mut self, key: usize, errors: &[usize]) {
        let Some(group) = self.pending.get(&key) else { return };
        let (this, fate) = ((key, group.seq), group.hands_on());
        let (behind, mut newest) = (group.behind.clone(), None);
        for (k, seq) in behind.into_iter().filter(|(k, _)| errors.contains(k)) {
            if let Some(p) = self.pending.get_mut(&k).filter(|p| p.seq == seq) {
                newest = newest.max(Some((p.family, p.raised)));
                if errors.len() == 1 {
                    (p.fate, p.taken_by) = (fate, Some(this));
                    // what is in the handler of that error is the group, unless it was in another one before
                    if !p.within.contains(&(k, seq)) {
                        p.within.push(this);
                    }
                }
            }
        }
        if let (Some(p), Some((_, raised))) = (self.pending.get_mut(&key), newest) {
            p.raised = raised;
        }
    }

    /// This group is gone. But while others of its family are still there, they can be raised again or be shown,
    /// and its members with them. So it stays until the last one is gone.
    pub(super) fn settle_group(&mut self, group: Pending) {
        let is_relative = |p: &Pending| p.family == group.family;
        if self.pending.iter().any(|(k, p)| k % 2 == 0 && is_relative(p)) {
            self.pending.insert(gone(group.seq), group);
            return;
        }
        let relatives = self.pending.iter().filter(|(_, p)| is_relative(p));
        let relatives: Vec<usize> = relatives.map(|(k, _)| *k).collect();
        let mut parts: Vec<Pending> = relatives.iter().filter_map(|k| self.pending.remove(k)).collect();
        parts.push(group);
        count_parts(&parts.iter().collect::<Vec<_>>(), &mut self.classes, &mut self.settled);
    }

    /// Count what has become of the exceptions that are still being followed.
    pub(super) fn count_pending(&mut self, settled: &mut FxHashMap<SwallowKey, Tally>) {
        let mut families: FxHashMap<u64, Vec<&Pending>> = FxHashMap::default();
        for p in self.pending.values() {
            if p.is_group() {
                families.entry(p.family).or_default().push(p);
            } else {
                p.count_in(settled);
            }
        }
        for parts in families.values() {
            count_parts(parts, &mut self.classes, settled);
        }
    }

    /// This whole group has moved. So have its parts, but not the ones in handlers that are still running.
    pub(super) fn gather(&mut self, key: usize, handled: &FxHashSet<usize>) {
        let Some(p) = self.pending.get(&key).filter(|p| !p.is_whole()) else {
            return;
        };
        let (family, made_of) = (p.family, p.made_of.clone());
        let (taken, _) = self.take_members(family, |k| !handled.contains(&k), &made_of);
        self.give_members(key, taken);
    }

    /// Take these members out of some of the groups of a family. Returns them, and what the newest of these
    /// groups would be without any.
    fn take_members(
        &mut self,
        family: u64,
        out_of: impl Fn(usize) -> bool,
        made_of: &MadeOf,
    ) -> (Vec<Member>, Option<Pending>) {
        let wanted = |m: &Member| made_of.has(m.address);
        let (mut taken, mut from) = (Vec::new(), None::<Pending>);
        for (_, p) in self
            .pending
            .iter_mut()
            .filter(|(k, p)| p.family == family && out_of(**k))
        {
            let before = taken.len();
            taken.extend(p.members.iter().copied().filter(wanted));
            if taken.len() == before {
                continue;
            }
            p.members.retain(|m| !wanted(m));
            p.count_members(&mut self.classes);
            if from.as_ref().is_none_or(|from| from.seq < p.seq) {
                from = Some(p.without_members());
            }
        }
        (taken, from)
    }

    fn give_members(&mut self, key: usize, members: Vec<Member>) {
        if let Some(p) = self.pending.get_mut(&key) {
            p.members.extend(members);
            p.count_members(&mut self.classes);
        }
    }

    /// The members of a new group, and the number of their classes. These exceptions led to it.
    pub(super) fn keep_members(
        &mut self,
        members: &[(usize, Bound<'_, PyAny>)],
        behind: &[(usize, u64)],
    ) -> (Vec<Member>, usize) {
        let member = |(address, class): &(usize, Bound<'_, PyAny>)| Member {
            address: *address,
            class: self.keep(class),
            logged: self
                .pending
                .get(address)
                .is_some_and(|p| p.logged && behind.contains(&(*address, p.seq))),
        };
        let members: Vec<Member> = members.iter().map(member).collect();
        let classes = number_of(&members, &mut self.classes);
        (members, classes)
    }

    /// The members of a group that are at these addresses were logged. Note that in each part that has one of
    /// them now, but not in the group itself if it was logged as a `whole`. Returns the parts in which all
    /// members were.
    pub(super) fn log_in_parts(&mut self, group: (usize, u64), whole: bool, addresses: &[usize]) -> Vec<usize> {
        let mut parts = Vec::new();
        let family = self.family_of(group);
        for (key, p) in self
            .pending
            .iter_mut()
            .filter(|(_, p)| Some(p.family) == family && !(whole && p.seq == group.1))
        {
            for member in &mut p.members {
                member.logged |= addresses.contains(&member.address);
            }
            p.count_members(&mut self.classes);
            parts.extend(p.logged.then_some(*key));
        }
        parts
    }

    /// These exceptions were logged: so was a group, once this is true for all its members.
    pub(super) fn log_members(&mut self, seen: &mut Vec<(usize, u64)>) {
        if self.classes.is_empty() {
            return; // there was no group yet
        }
        let mut groups = Vec::new();
        for (key, p) in self.pending.iter_mut().filter(|(_, p)| p.is_group()) {
            let by_itself = |address| seen.iter().any(|this| this.0 == address && p.behind.contains(this));
            let mut changed = false;
            for member in p.members.iter_mut().filter(|m| !m.logged) {
                member.logged = p.logged || by_itself(member.address);
                changed |= member.logged;
            }
            if changed {
                let already = p.logged;
                p.count_members(&mut self.classes);
                groups.extend((p.logged && !already).then_some((*key, p.seq)));
            }
        }
        seen.extend(groups);
    }

    pub(super) fn classes_of(&self, py: Python<'_>, number: usize) -> Vec<Py<PyAny>> {
        let classes = number.checked_sub(1).and_then(|i| self.classes.get_index(i));
        classes
            .into_iter()
            .flatten()
            .map(|class| self.object(py, *class))
            .collect()
    }
}

/// Count the parts of a group. The ones that have ended up in the same place are one group there.
fn count_parts(parts: &[&Pending], classes: &mut IndexSet<Vec<Key>>, settled: &mut FxHashMap<SwallowKey, Tally>) {
    let mut places: FxHashMap<SwallowKey, Vec<&Pending>> = FxHashMap::default();
    for part in parts {
        if let Some((exc_type, raised, stop, at, as_type, _)) = part.outcome() {
            let place = (exc_type, raised, stop, at, as_type, 0);
            places.entry(place).or_default().push(part);
        }
    }
    for ((exc_type, raised, stop, at, as_type, _), parts) in places {
        let members: Vec<Member> = parts.iter().flat_map(|p| &p.members).copied().collect();
        let key = (exc_type, raised, stop, at, as_type, number_of(&members, classes));
        if let Some(first) = parts.iter().min_by_key(|p| p.seq) {
            first.count_as(key, parts.iter().all(|p| p.logged), settled);
        }
    }
}

/// Where a group stays that is gone: no exception has such an address.
fn gone(seq: u64) -> usize {
    2 * seq as usize + 1
}

impl Pending {
    /// Does it have all its members?
    fn is_whole(&self) -> bool {
        self.members.len() == self.made_of.count()
    }

    /// The followed errors that led to it and are among these members.
    fn errors_among(&self, members: &MadeOf) -> Vec<(usize, u64)> {
        let mut errors = self.behind.clone();
        errors.retain(|(address, _)| members.has(*address));
        errors.sort_unstable();
        errors
    }

    /// The members have changed.
    fn count_members(&mut self, classes: &mut IndexSet<Vec<Key>>) {
        self.logged = !self.members.is_empty() && self.members.iter().all(|m| m.logged);
        self.classes = number_of(&self.members, classes);
    }

    /// A new group with none of the members yet.
    fn without_members(&self) -> Pending {
        Pending {
            sent: None,
            behind: Vec::new(),
            within: self.within.clone(),
            made_of: MadeOf::default(),
            members: Vec::new(),
            message: None,
            test: self.test.clone(),
            ..*self
        }
    }
}

/// The number of the classes of these members, or 0 if there are none. Which class one that was logged has
/// only matters when all of them were.
fn number_of(members: &[Member], classes: &mut IndexSet<Vec<Key>>) -> usize {
    if members.is_empty() {
        return 0;
    }
    let all_logged = members.iter().all(|m| m.logged);
    let which = members.iter().filter(|m| all_logged || !m.logged);
    let mut found: Vec<Key> = which.map(|m| m.class).collect();
    found.sort_unstable();
    found.dedup();
    classes.insert_full(found).0 + 1
}
