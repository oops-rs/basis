//! Two distinct kinds of ordering (ADR-0056). A context serializes the
//! choice of predecessor. A principal counts starts that are not yet in
//! the durable task map. No synchronous lock is held over a host call.

use std::{
    collections::{HashMap, HashSet},
    io,
    sync::Arc,
};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use super::{Index, Key, Principal, Record};

#[derive(Default)]
pub(super) struct Entries {
    pub(super) tasks: HashMap<String, Record>,
    contexts: HashMap<(String, String), Head>,
    starting: HashMap<String, usize>,
    /// Task ids per principal whose `finished_ms` is still `None`, so
    /// [`Index::reserve`] inspects only unsettled tasks instead of scanning
    /// every historical record.
    unsettled: HashMap<String, HashSet<String>>,
}

struct Head {
    id: String,
    serial: Arc<AsyncMutex<()>>,
}

impl Entries {
    /// Rebuilding from unordered directory entries and publishing a new
    /// record use the same order. Legacy records have sequence zero.
    pub(super) fn add(&mut self, record: Record) {
        let key = (record.principal.clone(), record.context_id.clone());
        self.contexts
            .entry(key)
            .and_modify(|head| {
                if record.order() > self.tasks[&head.id].order() {
                    head.id.clone_from(&record.id);
                }
            })
            .or_insert_with(|| Head {
                id: record.id.clone(),
                serial: Arc::default(),
            });
        if record.finished_ms.is_none() {
            self.unsettled
                .entry(record.principal.clone())
                .or_default()
                .insert(record.id.clone());
        } else {
            self.mark_settled(&record.principal, &record.id);
        }
        self.tasks.insert(record.id.clone(), record);
    }

    /// Replaces an existing task record after an in-place update (`reached`,
    /// `finish`, `withdraw`), keeping the `unsettled` index in sync.
    pub(super) fn update(&mut self, record: Record) {
        if record.finished_ms.is_some() {
            self.mark_settled(&record.principal, &record.id);
        }
        self.tasks.insert(record.id.clone(), record);
    }

    fn mark_settled(&mut self, principal: &str, id: &str) {
        if let Some(live) = self.unsettled.get_mut(principal) {
            live.remove(id);
            if live.is_empty() {
                self.unsettled.remove(principal);
            }
        }
    }
}

impl Record {
    fn order(&self) -> (u64, u64, &str) {
        (self.sequence, self.created_ms, &self.id)
    }
}

/// Held until the successor becomes visible. A new, server-minted context
/// cannot have a predecessor or a waiter before its first publication.
pub(crate) struct Predecessor {
    pub(crate) key: Key,
    pub(crate) sequence: u64,
    _order: OwnedMutexGuard<()>,
}

impl Index {
    pub(crate) async fn predecessor(
        &self,
        caller: &Principal,
        context: &str,
    ) -> Option<Predecessor> {
        let key = (caller.name().to_owned(), context.to_owned());
        let serial = Arc::clone(&self.entries().contexts.get(&key)?.serial);
        let order = serial.lock_owned().await;
        let entries = self.entries();
        let latest = entries.tasks.get(&entries.contexts.get(&key)?.id)?;
        if !caller.owns(&latest.principal) || latest.context_id != context {
            return None;
        }
        Some(Predecessor {
            key: latest.key.clone(),
            sequence: latest.sequence,
            _order: order,
        })
    }

    /// At this instant every previously admitted start is counted once:
    /// either as a reservation or as a visible task. The caller may check
    /// whether any of the visible candidates have already settled.
    pub(crate) fn reserve<'a>(&'a self, caller: &'a Principal) -> Reservation<'a> {
        let mut entries = self.entries();
        let count = entries
            .starting
            .entry(caller.name().to_owned())
            .or_default();
        let earlier = *count;
        *count += 1;
        let unsettled = entries
            .unsettled
            .get(caller.name())
            .into_iter()
            .flat_map(|ids| ids.iter())
            .filter_map(|id| entries.tasks.get(id))
            .filter(|task| task.finished_ms.is_none() && caller.owns(&task.principal))
            .map(|task| task.key.clone())
            .collect();
        Reservation {
            index: self,
            owner: Some(caller.name()),
            earlier,
            unsettled,
        }
    }
}

pub(crate) struct Reservation<'a> {
    index: &'a Index,
    owner: Option<&'a str>,
    pub(crate) earlier: usize,
    pub(crate) unsettled: Vec<Key>,
}

impl Reservation<'_> {
    /// Persists `record` and makes it visible, releasing the principal's
    /// admission reservation only on success. On error the reservation remains
    /// held until this guard is dropped, so callers can complete host-side
    /// abort cleanup before admitting the next request.
    pub(crate) fn publish(&mut self, record: &Record) -> io::Result<()> {
        self.index.persist(record, true)?;
        let record = record.clone();
        let mut entries = self.index.entries();
        entries.add(record);
        self.release(&mut entries);
        Ok(())
    }

    fn release(&mut self, entries: &mut Entries) {
        if let Some(owner) = self.owner.take() {
            let count = entries.starting.get_mut(owner).expect("reserved principal");
            *count -= 1;
            if *count == 0 {
                entries.starting.remove(owner);
            }
        }
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.owner.is_some() {
            self.release(&mut self.index.entries());
        }
    }
}
