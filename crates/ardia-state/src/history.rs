use crate::json;
use crate::model::Millis;
use crate::omnibox::suggest::{PageRow, document_key, route_of};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::BuildHasher;
use std::sync::Arc;

pub const MAX_ENTRIES: usize = 100_000;
pub const MAX_VISIT_TIMES: usize = 50;
pub const MAX_STORED_DATA_FAVICON_BYTES: usize = 4096;
const DAY_MS: i64 = 86_400_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    pub url: String,
    #[serde(default, deserialize_with = "json::lenient")]
    pub title: String,
    #[serde(default, deserialize_with = "kept_favicon")]
    pub favicon: Option<String>,
    #[serde(default, deserialize_with = "json::lenient")]
    pub visits: u32,
    #[serde(default, deserialize_with = "json::millis")]
    pub last_visit: Millis,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "json::lenient"
    )]
    pub visit_times: Vec<Millis>,
}

fn kept_favicon<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let favicon: Option<String> = json::lenient_option(deserializer)?;
    Ok(favicon.filter(|icon| favicon_worth_keeping(icon)))
}

pub fn favicon_worth_keeping(favicon: &str) -> bool {
    !favicon
        .get(..5)
        .is_some_and(|head| head.eq_ignore_ascii_case("data:"))
        || favicon.len() <= MAX_STORED_DATA_FAVICON_BYTES
}

impl HistoryEntry {
    pub fn frecency(&self, now: Millis) -> f64 {
        let weight = |at: Millis| match (now - at) / DAY_MS {
            0..=3 => 100.0,
            4..=13 => 70.0,
            14..=30 => 50.0,
            31..=89 => 30.0,
            _ => 10.0,
        };
        let (sum, count) = if self.visit_times.is_empty() {
            (weight(self.last_visit), 1.0)
        } else {
            (
                self.visit_times.iter().map(|&at| weight(at)).sum::<f64>(),
                self.visit_times.len() as f64,
            )
        };
        let mean = sum / count;
        mean * f64::from(self.visits.max(1))
    }

    pub fn row(&self) -> PageRow<'_> {
        PageRow {
            url: &self.url,
            title: &self.title,
            favicon: self.favicon.as_deref(),
            visits: self.visits,
            last_visit: self.last_visit,
        }
    }
}

const COMPACT_AFTER: usize = 256;
const EMPTY_INDEX: u32 = u32::MAX;
const ORDER_GAP: u128 = 1_u128 << 64;

fn borrowed_page_key(url: &str) -> Cow<'_, str> {
    let document = document_key(url);
    let route = route_of(url);
    if route.is_empty() {
        return Cow::Borrowed(document);
    }
    let mut key = String::with_capacity(document.len() + route.len());
    key.push_str(document);
    key.push_str(route);
    Cow::Owned(key)
}

fn base_order_key(position: usize) -> u128 {
    (position as u128 + 1) * ORDER_GAP
}

fn comes_before(
    left_last_visit: Millis,
    left_order: u128,
    right_last_visit: Millis,
    right_order: u128,
) -> bool {
    left_last_visit > right_last_visit
        || (left_last_visit == right_last_visit && left_order < right_order)
}

struct KeyIndex {
    random: RandomState,
    slots: Box<[u32]>,
    mask: usize,
    len: usize,
}

impl KeyIndex {
    fn table_capacity(entries: usize) -> usize {
        entries.saturating_mul(2).max(2).next_power_of_two()
    }

    fn with_capacity(entries: usize, random: RandomState) -> Self {
        let capacity = Self::table_capacity(entries);
        Self {
            random,
            slots: vec![EMPTY_INDEX; capacity].into_boxed_slice(),
            mask: capacity - 1,
            len: 0,
        }
    }

    fn hash(&self, key: &str) -> u64 {
        self.random.hash_one(key)
    }

    fn position(index: usize) -> u32 {
        u32::try_from(index).expect("history positions fit in u32")
    }

    fn insert_unique(&mut self, hash: u64, index: usize) {
        let mut slot = hash as usize & self.mask;
        while self.slots[slot] != EMPTY_INDEX {
            slot = (slot + 1) & self.mask;
        }
        self.slots[slot] = Self::position(index);
    }

    fn rebuild(&mut self, capacity: usize, hashes: &[u64]) {
        self.slots = vec![EMPTY_INDEX; capacity].into_boxed_slice();
        self.mask = capacity - 1;
        for (index, &hash) in hashes.iter().enumerate() {
            self.insert_unique(hash, index);
        }
    }

    fn insert_key(
        &mut self,
        key: &str,
        hash: u64,
        index: usize,
        hashes: &[u64],
        entries: &[Arc<HistoryEntry>],
    ) -> Option<usize> {
        if (self.len + 1) * 2 > self.slots.len() {
            self.rebuild(self.slots.len() * 2, hashes);
        }
        let mut slot = hash as usize & self.mask;
        loop {
            let stored = self.slots[slot];
            if stored == EMPTY_INDEX {
                self.slots[slot] = Self::position(index);
                self.len += 1;
                return None;
            }
            let existing = stored as usize;
            if hashes[existing] == hash && borrowed_page_key(&entries[existing].url).as_ref() == key
            {
                return Some(existing);
            }
            slot = (slot + 1) & self.mask;
        }
    }

    fn get(&self, key: &str, hashes: &[u64], entries: &[Arc<HistoryEntry>]) -> Option<usize> {
        let hash = self.hash(key);
        let mut slot = hash as usize & self.mask;
        loop {
            let stored = self.slots[slot];
            if stored == EMPTY_INDEX {
                return None;
            }
            let existing = stored as usize;
            if hashes[existing] == hash && borrowed_page_key(&entries[existing].url).as_ref() == key
            {
                return Some(existing);
            }
            slot = (slot + 1) & self.mask;
        }
    }
}

struct HistoryBase {
    entries: Vec<Arc<HistoryEntry>>,
    hashes: Vec<u64>,
    last_visits: Vec<Millis>,
    sorted: bool,
    index: KeyIndex,
}

impl HistoryBase {
    fn new(hashed_entries: Vec<(u64, Millis, Arc<HistoryEntry>)>, random: RandomState) -> Self {
        let mut hashes = Vec::with_capacity(hashed_entries.len());
        let mut last_visits = Vec::with_capacity(hashed_entries.len());
        let mut entries = Vec::with_capacity(hashed_entries.len());
        for (hash, last_visit, entry) in hashed_entries {
            hashes.push(hash);
            last_visits.push(last_visit);
            entries.push(entry);
        }
        let sorted = last_visits.windows(2).all(|pair| pair[0] >= pair[1]);
        let mut index = KeyIndex::with_capacity(entries.len(), random);
        for (position, &hash) in hashes.iter().enumerate() {
            index.insert_unique(hash, position);
            index.len += 1;
        }
        Self {
            entries,
            hashes,
            last_visits,
            sorted,
            index,
        }
    }
}

impl Default for HistoryBase {
    fn default() -> Self {
        Self::new(Vec::new(), RandomState::new())
    }
}

#[derive(Clone)]
enum BaseDelta {
    Updated(Arc<HistoryEntry>),
    Removed,
    Ordered { position: usize },
}

#[derive(Clone)]
struct OrderedEntry {
    key: Arc<str>,
    hash: u64,
    order_key: u128,
    entry: Arc<HistoryEntry>,
    base_position: Option<usize>,
}

#[derive(Clone, Default)]
struct HistoryDelta {
    base: HashMap<usize, BaseDelta>,
    ordered: Vec<OrderedEntry>,
    ordered_index: HashMap<Arc<str>, usize>,
    mutations: usize,
    hidden_base: usize,
}

#[derive(Clone)]
pub struct History {
    base: Arc<HistoryBase>,
    delta: HistoryDelta,
    next_order_key: u128,
}

impl Default for History {
    fn default() -> Self {
        Self {
            base: Arc::new(HistoryBase::default()),
            delta: HistoryDelta::default(),
            next_order_key: ORDER_GAP,
        }
    }
}

#[derive(Clone, Copy)]
enum EntryPlace {
    Missing {
        base_position: Option<usize>,
    },
    Base {
        position: usize,
    },
    Ordered {
        position: usize,
        base_position: Option<usize>,
    },
}

impl fmt::Debug for History {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = f.debug_map();
        for entry in self.entries() {
            let key = borrowed_page_key(&entry.url);
            map.entry(&key.as_ref(), entry);
        }
        map.finish()
    }
}

impl PartialEq for History {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self
                .entries()
                .all(|entry| other.get(&entry.url).is_some_and(|seen| seen == entry))
    }
}

struct TrimItem {
    key: Arc<str>,
    hash: u64,
    order_key: u128,
    entry: Arc<HistoryEntry>,
    base_position: Option<usize>,
    was_ordered: bool,
    insertion: usize,
    final_index: usize,
}

impl History {
    fn entries_with_meta(&self) -> impl Iterator<Item = (u64, Millis, u128, &Arc<HistoryEntry>)> {
        let delta = &self.delta;
        let mut base = self
            .base
            .entries
            .iter()
            .zip(self.base.hashes.iter())
            .zip(self.base.last_visits.iter())
            .enumerate()
            .filter_map(move |(position, ((entry, &hash), &last_visit))| {
                match delta.base.get(&position) {
                    None => Some((hash, last_visit, base_order_key(position), entry)),
                    Some(BaseDelta::Updated(updated)) => {
                        Some((hash, updated.last_visit, base_order_key(position), updated))
                    }
                    Some(BaseDelta::Removed) | Some(BaseDelta::Ordered { .. }) => None,
                }
            })
            .peekable();
        let mut ordered = self
            .delta
            .ordered
            .iter()
            .map(|ordered| {
                (
                    ordered.hash,
                    ordered.entry.last_visit,
                    ordered.order_key,
                    &ordered.entry,
                )
            })
            .peekable();
        std::iter::from_fn(move || {
            let take_ordered = match (base.peek(), ordered.peek()) {
                (Some(base), Some(ordered)) => ordered.2 < base.2,
                (None, Some(_)) => true,
                _ => false,
            };
            if take_ordered {
                ordered.next()
            } else {
                base.next()
            }
        })
    }

    fn entries_with_arcs(&self) -> impl Iterator<Item = &Arc<HistoryEntry>> {
        self.entries_with_meta().map(|(_, _, _, entry)| entry)
    }

    fn locate(&self, key: &str) -> (Option<Arc<HistoryEntry>>, EntryPlace) {
        if let Some(base_position) = self
            .base
            .index
            .get(key, &self.base.hashes, &self.base.entries)
        {
            return match self.delta.base.get(&base_position) {
                None => (
                    Some(Arc::clone(&self.base.entries[base_position])),
                    EntryPlace::Base {
                        position: base_position,
                    },
                ),
                Some(BaseDelta::Updated(entry)) => (
                    Some(Arc::clone(entry)),
                    EntryPlace::Base {
                        position: base_position,
                    },
                ),
                Some(BaseDelta::Removed) => (
                    None,
                    EntryPlace::Missing {
                        base_position: Some(base_position),
                    },
                ),
                Some(BaseDelta::Ordered { position }) => (
                    Some(Arc::clone(&self.delta.ordered[*position].entry)),
                    EntryPlace::Ordered {
                        position: *position,
                        base_position: Some(base_position),
                    },
                ),
            };
        }
        if let Some(&position) = self.delta.ordered_index.get(key) {
            return (
                Some(Arc::clone(&self.delta.ordered[position].entry)),
                EntryPlace::Ordered {
                    position,
                    base_position: None,
                },
            );
        }
        (
            None,
            EntryPlace::Missing {
                base_position: None,
            },
        )
    }

    fn get_key(&self, key: &str) -> Option<&HistoryEntry> {
        if let Some(base_position) = self
            .base
            .index
            .get(key, &self.base.hashes, &self.base.entries)
        {
            return match self.delta.base.get(&base_position) {
                None => Some(self.base.entries[base_position].as_ref()),
                Some(BaseDelta::Updated(entry)) => Some(entry.as_ref()),
                Some(BaseDelta::Removed) => None,
                Some(BaseDelta::Ordered { position }) => {
                    Some(self.delta.ordered[*position].entry.as_ref())
                }
            };
        }
        self.delta
            .ordered_index
            .get(key)
            .map(|&position| self.delta.ordered[position].entry.as_ref())
    }

    fn install_entries(&mut self, entries: Vec<(u64, Millis, Arc<HistoryEntry>)>) {
        let random = self.base.index.random.clone();
        self.next_order_key = (entries.len() as u128 + 1) * ORDER_GAP;
        self.base = Arc::new(HistoryBase::new(entries, random));
        self.delta = HistoryDelta::default();
    }

    fn cloned_entries(&self) -> Vec<(u64, Millis, Arc<HistoryEntry>)> {
        self.entries_with_meta()
            .map(|(hash, last_visit, _, entry)| (hash, last_visit, Arc::clone(entry)))
            .collect()
    }

    fn compact(&mut self) {
        if self.delta.mutations == 0 {
            return;
        }
        let entries = self.cloned_entries();
        self.install_entries(entries);
    }

    fn compact_if_needed(&mut self) {
        self.compact_if_needed_after(COMPACT_AFTER);
    }

    fn compact_if_needed_after(&mut self, compact_after: usize) {
        if self.delta.mutations >= compact_after {
            self.compact();
        }
    }

    fn note_mutation(&mut self) {
        self.delta.mutations += 1;
    }

    fn insert_ordered_entry(&mut self, entry: OrderedEntry) -> usize {
        let position = self
            .delta
            .ordered
            .partition_point(|ordered| ordered.order_key < entry.order_key);
        for position_in_order in self.delta.ordered_index.values_mut() {
            if *position_in_order >= position {
                *position_in_order += 1;
            }
        }
        for base in self.delta.base.values_mut() {
            if let BaseDelta::Ordered {
                position: position_in_order,
            } = base
                && *position_in_order >= position
            {
                *position_in_order += 1;
            }
        }
        self.delta
            .ordered_index
            .insert(Arc::clone(&entry.key), position);
        self.delta.ordered.insert(position, entry);
        position
    }

    fn clean_position_at(&self, excluded: &[usize], clean_index: usize) -> usize {
        let mut low = 0;
        let mut high = self.base.entries.len();
        while low < high {
            let middle = (low + high) / 2;
            let excluded_before = excluded.partition_point(|&position| position < middle);
            let clean_before = middle - excluded_before;
            if clean_before < clean_index {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        let mut position = low;
        while excluded.binary_search(&position).is_ok() {
            position += 1;
        }
        position
    }

    fn clean_insertion(
        &self,
        excluded: &[usize],
        clean_count: usize,
        last_visit: Millis,
        order_key: u128,
    ) -> usize {
        let mut low = 0;
        let mut high = clean_count;
        while low < high {
            let middle = (low + high) / 2;
            let position = self.clean_position_at(excluded, middle);
            let clean_last_visit = self.base.last_visits[position];
            let clean_order_key = base_order_key(position);
            if comes_before(clean_last_visit, clean_order_key, last_visit, order_key) {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    }

    fn clean_order_key_at(&self, excluded: &[usize], clean_index: usize) -> u128 {
        base_order_key(self.clean_position_at(excluded, clean_index))
    }

    fn fast_trim(&mut self, cap: usize) -> bool {
        let mut excluded: Vec<usize> = self.delta.base.keys().copied().collect();
        excluded.sort_unstable();
        let clean_count = self.base.entries.len() - excluded.len();
        let mut items = Vec::with_capacity(self.delta.ordered.len() + self.delta.base.len());
        for ordered in &self.delta.ordered {
            items.push(TrimItem {
                key: Arc::clone(&ordered.key),
                hash: ordered.hash,
                order_key: ordered.order_key,
                entry: Arc::clone(&ordered.entry),
                base_position: ordered.base_position,
                was_ordered: true,
                insertion: 0,
                final_index: 0,
            });
        }
        for (&position, base) in &self.delta.base {
            if let BaseDelta::Updated(entry) = base {
                items.push(TrimItem {
                    key: Arc::from(borrowed_page_key(&entry.url).as_ref()),
                    hash: self.base.hashes[position],
                    order_key: base_order_key(position),
                    entry: Arc::clone(entry),
                    base_position: Some(position),
                    was_ordered: false,
                    insertion: 0,
                    final_index: 0,
                });
            }
        }
        items.sort_unstable_by(|a, b| {
            b.entry
                .last_visit
                .cmp(&a.entry.last_visit)
                .then_with(|| a.order_key.cmp(&b.order_key))
        });
        for (sort_index, item) in items.iter_mut().enumerate() {
            item.insertion = self.clean_insertion(
                &excluded,
                clean_count,
                item.entry.last_visit,
                item.order_key,
            );
            item.final_index = item.insertion + sort_index;
        }
        let dropped_ordered = items.iter().position(|item| item.final_index == cap);
        let dropped_clean = if dropped_ordered.is_none() {
            let clean_index = cap - items.len();
            Some(self.clean_position_at(&excluded, clean_index))
        } else {
            None
        };
        let mut item_index = 0;
        while item_index < items.len() {
            let insertion = items[item_index].insertion;
            let mut group_end = item_index + 1;
            while group_end < items.len() && items[group_end].insertion == insertion {
                group_end += 1;
            }
            let group_len = group_end - item_index;
            let previous_key = if insertion == 0 {
                0
            } else {
                self.clean_order_key_at(&excluded, insertion - 1)
            };
            let next_key = if insertion < clean_count {
                self.clean_order_key_at(&excluded, insertion)
            } else {
                previous_key + ORDER_GAP * (group_len as u128 + 1)
            };
            let step = (next_key - previous_key) / (group_len as u128 + 1);
            if step == 0 {
                return false;
            }
            for offset in 0..group_len {
                items[item_index + offset].order_key = previous_key + step * (offset as u128 + 1);
            }
            item_index = group_end;
        }
        let mut base_delta = self.delta.base.clone();
        let mut hidden_base = self.delta.hidden_base;
        if let Some(position) = dropped_clean {
            base_delta.insert(position, BaseDelta::Removed);
            hidden_base += 1;
        }
        let mut survivors = Vec::with_capacity(items.len());
        for item in items {
            if item.final_index == cap {
                if let Some(position) = item.base_position {
                    base_delta.insert(position, BaseDelta::Removed);
                    if !item.was_ordered {
                        hidden_base += 1;
                    }
                }
            } else {
                survivors.push(item);
            }
        }
        survivors.sort_unstable_by_key(|item| item.order_key);
        let mut ordered = Vec::with_capacity(survivors.len());
        let mut ordered_index = HashMap::with_capacity(survivors.len());
        for item in survivors {
            let position = ordered.len();
            if let Some(base_position) = item.base_position {
                base_delta.insert(base_position, BaseDelta::Ordered { position });
                if !item.was_ordered {
                    hidden_base += 1;
                }
            }
            ordered_index.insert(Arc::clone(&item.key), position);
            ordered.push(OrderedEntry {
                key: item.key,
                hash: item.hash,
                order_key: item.order_key,
                entry: item.entry,
                base_position: item.base_position,
            });
        }
        if let Some(last) = ordered.last() {
            self.next_order_key = self.next_order_key.max(last.order_key + ORDER_GAP);
        }
        self.delta.base = base_delta;
        self.delta.ordered = ordered;
        self.delta.ordered_index = ordered_index;
        self.delta.hidden_base = hidden_base;
        true
    }

    pub fn from_entries(entries: impl IntoIterator<Item = HistoryEntry>) -> Self {
        let input = entries.into_iter();
        let (lower, upper) = input.size_hint();
        let capacity = upper.unwrap_or(lower);
        let mut values = Vec::with_capacity(capacity);
        let mut hashes = Vec::with_capacity(capacity);
        let mut last_visits = Vec::with_capacity(capacity);
        let mut index = KeyIndex::with_capacity(capacity, RandomState::new());
        for entry in input {
            let mut entry = entry;
            entry.favicon = entry.favicon.filter(|icon| favicon_worth_keeping(icon));
            let key = borrowed_page_key(&entry.url);
            let hash = index.hash(key.as_ref());
            if let Some(position) =
                index.insert_key(key.as_ref(), hash, values.len(), &hashes, &values)
            {
                last_visits[position] = entry.last_visit;
                values[position] = Arc::new(entry);
            } else {
                hashes.push(hash);
                last_visits.push(entry.last_visit);
                drop(key);
                values.push(Arc::new(entry));
            }
        }
        let sorted = last_visits.windows(2).all(|pair| pair[0] >= pair[1]);
        let len = values.len();
        let mut history = History {
            base: Arc::new(HistoryBase {
                entries: values,
                hashes,
                last_visits,
                sorted,
                index,
            }),
            delta: HistoryDelta::default(),
            next_order_key: (len as u128 + 1) * ORDER_GAP,
        };
        history.trim();
        history
    }

    pub fn len(&self) -> usize {
        self.base.entries.len() - self.delta.hidden_base + self.delta.ordered.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, url: &str) -> Option<&HistoryEntry> {
        self.get_key(borrowed_page_key(url).as_ref())
    }

    pub fn record_visit(&mut self, url: &str, title: &str, favicon: Option<&str>, at: Millis) {
        self.record_visit_with_limits(url, title, favicon, at, MAX_ENTRIES, COMPACT_AFTER);
    }

    fn record_visit_with_limits(
        &mut self,
        url: &str,
        title: &str,
        favicon: Option<&str>,
        at: Millis,
        cap: usize,
        compact_after: usize,
    ) {
        if url.is_empty() || crate::omnibox::url::is_javascript_url(url) {
            return;
        }
        let key = borrowed_page_key(url);
        let hash = self.base.index.hash(key.as_ref());
        let (current, place) = self.locate(key.as_ref());
        let mut entry = current.map_or_else(
            || HistoryEntry {
                url: url.to_owned(),
                title: String::new(),
                favicon: None,
                visits: 0,
                last_visit: at,
                visit_times: Vec::new(),
            },
            |entry| entry.as_ref().clone(),
        );
        entry.url = url.to_owned();
        if !title.is_empty() {
            entry.title = title.to_owned();
        }
        if let Some(icon) = favicon.filter(|icon| favicon_worth_keeping(icon)) {
            entry.favicon = Some(icon.to_owned());
        }
        entry.visits = entry.visits.saturating_add(1);
        entry.last_visit = entry.last_visit.max(at);
        entry.visit_times.push(at);
        let over = entry.visit_times.len().saturating_sub(MAX_VISIT_TIMES);
        entry.visit_times.drain(..over);
        let entry = Arc::new(entry);
        match place {
            EntryPlace::Base { position, .. } => {
                self.delta.base.insert(position, BaseDelta::Updated(entry));
            }
            EntryPlace::Ordered { position, .. } => {
                self.delta.ordered[position].entry = entry;
            }
            EntryPlace::Missing { base_position } => {
                let order_key = self.next_order_key;
                self.next_order_key += ORDER_GAP;
                let key: Arc<str> = Arc::from(key.as_ref());
                let ordered = OrderedEntry {
                    key,
                    hash,
                    order_key,
                    entry,
                    base_position,
                };
                let position = self.insert_ordered_entry(ordered);
                if let Some(base_position) = base_position {
                    self.delta
                        .base
                        .insert(base_position, BaseDelta::Ordered { position });
                }
            }
        }
        self.note_mutation();
        self.trim_to_cap(cap);
        self.compact_if_needed_after(compact_after);
    }

    pub fn set_title(&mut self, url: &str, title: &str) -> bool {
        let key = borrowed_page_key(url);
        let (current, place) = self.locate(key.as_ref());
        let Some(current) = current else {
            return false;
        };
        if current.title == title {
            return false;
        }
        let mut entry = current.as_ref().clone();
        entry.title = title.to_owned();
        let entry = Arc::new(entry);
        match place {
            EntryPlace::Base { position, .. } => {
                self.delta.base.insert(position, BaseDelta::Updated(entry));
            }
            EntryPlace::Ordered { position, .. } => {
                self.delta.ordered[position].entry = entry;
            }
            EntryPlace::Missing { .. } => return false,
        }
        self.note_mutation();
        self.compact_if_needed();
        true
    }

    fn remove_key(&mut self, key: &str) -> bool {
        let (current, place) = self.locate(key);
        if current.is_none() {
            return false;
        }
        match place {
            EntryPlace::Base { position, .. } => {
                self.delta.base.insert(position, BaseDelta::Removed);
                self.delta.hidden_base += 1;
            }
            EntryPlace::Ordered {
                position,
                base_position,
                ..
            } => {
                let removed = self.delta.ordered.remove(position);
                self.delta.ordered_index.remove(removed.key.as_ref());
                if let Some(base_position) = base_position {
                    self.delta.base.insert(base_position, BaseDelta::Removed);
                }
                for position_in_order in self.delta.ordered_index.values_mut() {
                    if *position_in_order > position {
                        *position_in_order -= 1;
                    }
                }
                for base in self.delta.base.values_mut() {
                    if let BaseDelta::Ordered {
                        position: position_in_order,
                    } = base
                        && *position_in_order > position
                    {
                        *position_in_order -= 1;
                    }
                }
            }
            EntryPlace::Missing { .. } => return false,
        }
        self.note_mutation();
        true
    }

    pub fn remove(&mut self, url: &str) -> bool {
        let removed = self.remove_key(borrowed_page_key(url).as_ref());
        self.compact_if_needed();
        removed
    }

    pub fn remove_many<'a>(&mut self, urls: impl IntoIterator<Item = &'a str>) -> usize {
        let mut removed = 0;
        for url in urls {
            removed += usize::from(self.remove_key(borrowed_page_key(url).as_ref()));
            self.compact_if_needed();
        }
        removed
    }

    pub fn remove_between(&mut self, from: Millis, to: Millis) -> usize {
        let compact_delta = !self.delta.base.is_empty() || !self.delta.ordered.is_empty();
        let removed = if compact_delta {
            self.entries_with_meta()
                .filter(|(_, last_visit, _, _)| *last_visit >= from && *last_visit < to)
                .count()
        } else {
            self.base
                .last_visits
                .iter()
                .filter(|&&last_visit| last_visit >= from && last_visit < to)
                .count()
        };
        if removed == 0 {
            return 0;
        }
        let entries = if compact_delta {
            self.entries_with_meta()
                .filter(|(_, last_visit, _, _)| *last_visit < from || *last_visit >= to)
                .map(|(hash, last_visit, _, entry)| (hash, last_visit, Arc::clone(entry)))
                .collect()
        } else {
            self.base
                .entries
                .iter()
                .zip(self.base.hashes.iter())
                .zip(self.base.last_visits.iter())
                .filter(|&((_, _), &last_visit)| last_visit < from || last_visit >= to)
                .map(|((entry, &hash), &last_visit)| (hash, last_visit, Arc::clone(entry)))
                .collect()
        };
        self.install_entries(entries);
        removed
    }

    pub fn clear(&mut self) {
        let random = self.base.index.random.clone();
        self.base = Arc::new(HistoryBase::new(Vec::new(), random));
        self.delta = HistoryDelta::default();
        self.next_order_key = ORDER_GAP;
    }

    fn trim(&mut self) {
        self.trim_to_cap(MAX_ENTRIES);
    }

    fn trim_to_cap(&mut self, cap: usize) {
        if self.len() <= cap {
            return;
        }
        if self.len() == cap + 1 && self.base.sorted && self.fast_trim(cap) {
            return;
        }
        let mut sortable: Vec<(Millis, usize, u64, Arc<HistoryEntry>)> = self
            .entries_with_meta()
            .enumerate()
            .map(|(position, (hash, last_visit, _, entry))| {
                (last_visit, position, hash, Arc::clone(entry))
            })
            .collect();
        sortable.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        sortable.truncate(cap);
        self.install_entries(
            sortable
                .into_iter()
                .map(|(last_visit, _, hash, entry)| (hash, last_visit, entry))
                .collect(),
        );
    }

    pub fn entries(&self) -> impl Iterator<Item = &HistoryEntry> {
        self.entries_with_arcs().map(Arc::as_ref)
    }

    pub fn rows(&self) -> impl Iterator<Item = PageRow<'_>> {
        self.entries().map(HistoryEntry::row)
    }

    pub fn recent(&self, limit: usize) -> Vec<&HistoryEntry> {
        let mut list: Vec<&HistoryEntry> = self.entries().collect();
        list.sort_by_key(|e| std::cmp::Reverse(e.last_visit));
        list.truncate(limit);
        list
    }

    pub fn top_sites(&self, limit: usize, now: Millis) -> Vec<&HistoryEntry> {
        let mut list: Vec<&HistoryEntry> = self.entries().collect();
        list.sort_by(|a, b| b.frecency(now).total_cmp(&a.frecency(now)));
        list.truncate(limit);
        list
    }

    pub fn search(&self, text: &str, limit: usize) -> Vec<&HistoryEntry> {
        let needle = text.trim().to_lowercase();
        if needle.is_empty() {
            return self.recent(limit);
        }
        let mut found: Vec<&HistoryEntry> = self
            .entries()
            .filter(|e| {
                e.url.to_lowercase().contains(&needle) || e.title.to_lowercase().contains(&needle)
            })
            .collect();
        found.sort_by_key(|e| std::cmp::Reverse(e.last_visit));
        found.truncate(limit);
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Millis = 1_795_656_501_578;

    #[test]
    fn visits_accumulate_per_page_and_keep_recent_times() {
        let mut history = History::default();
        for i in 0..60 {
            history.record_visit("https://a.example/x#frag", "A", None, NOW - i);
        }
        history.record_visit(
            "https://a.example/x",
            "",
            Some("https://a.example/f.ico"),
            NOW + 1,
        );
        let entry = history.get("https://a.example/x").unwrap();
        assert_eq!(entry.visits, 61);
        assert_eq!(entry.title, "A");
        assert_eq!(entry.visit_times.len(), MAX_VISIT_TIMES);
        assert_eq!(entry.last_visit, NOW + 1);
        assert_eq!(history.len(), 1);
        history.record_visit("javascript:alert(1)", "x", None, NOW);
        history.record_visit("", "x", None, NOW);
        assert_eq!(history.len(), 1);
    }

    #[test]
    fn oversized_data_favicons_are_not_kept_in_history() {
        let mut history = History::default();
        let huge = format!(
            "data:image/png;base64,{}",
            "A".repeat(MAX_STORED_DATA_FAVICON_BYTES + 1)
        );
        history.record_visit("https://a.example/", "A", Some(&huge), NOW);
        assert_eq!(history.get("https://a.example/").unwrap().favicon, None);
        let small = format!("data:image/png;base64,{}", "A".repeat(128));
        history.record_visit("https://a.example/", "A", Some(&small), NOW + 1);
        assert_eq!(
            history
                .get("https://a.example/")
                .unwrap()
                .favicon
                .as_deref(),
            Some(small.as_str())
        );
        let saved: HistoryEntry = serde_json::from_value(serde_json::json!({
            "url": "https://a.example/",
            "title": "A",
            "favicon": huge,
            "visits": 1,
            "lastVisit": NOW
        }))
        .unwrap();
        assert_eq!(saved.favicon, None);
    }

    #[test]
    fn valid_favicons_survive_later_missing_or_oversized_icons() {
        let mut history = History::default();
        let kept = "https://a.example/favicon.ico";
        let huge = format!(
            "data:image/png;base64,{}",
            "A".repeat(MAX_STORED_DATA_FAVICON_BYTES + 1)
        );
        history.record_visit("https://a.example/", "A", Some(kept), NOW);
        history.record_visit("https://a.example/", "A", Some(&huge), NOW + 1);
        assert_eq!(
            history
                .get("https://a.example/")
                .unwrap()
                .favicon
                .as_deref(),
            Some(kept)
        );
        history.record_visit("https://a.example/", "A", None, NOW + 2);
        assert_eq!(
            history
                .get("https://a.example/")
                .unwrap()
                .favicon
                .as_deref(),
            Some(kept)
        );
    }

    #[test]
    fn from_entries_drops_oversized_data_favicons() {
        let huge = format!(
            "data:image/png;base64,{}",
            "A".repeat(MAX_STORED_DATA_FAVICON_BYTES + 1)
        );
        let history = History::from_entries([HistoryEntry {
            url: "https://a.example/".into(),
            title: "A".into(),
            favicon: Some(huge),
            visits: 1,
            last_visit: NOW,
            visit_times: vec![NOW],
        }]);
        assert_eq!(history.get("https://a.example/").unwrap().favicon, None);
    }

    use crate::omnibox::suggest::page_key;
    use indexmap::IndexMap;
    use proptest::prelude::*;

    #[derive(Clone, Debug, Default, PartialEq)]
    struct ReferenceHistory {
        entries: IndexMap<String, HistoryEntry>,
    }

    impl ReferenceHistory {
        fn from_entries(entries: impl IntoIterator<Item = HistoryEntry>) -> Self {
            let mut history = ReferenceHistory::default();
            for entry in entries {
                let mut entry = entry;
                entry.favicon = entry.favicon.filter(|icon| favicon_worth_keeping(icon));
                history.entries.insert(page_key(&entry.url), entry);
            }
            history.trim();
            history
        }

        fn record_visit(&mut self, url: &str, title: &str, favicon: Option<&str>, at: Millis) {
            if url.is_empty() || crate::omnibox::url::is_javascript_url(url) {
                return;
            }
            let key = page_key(url);
            let entry = self.entries.entry(key).or_insert_with(|| HistoryEntry {
                url: url.to_owned(),
                title: String::new(),
                favicon: None,
                visits: 0,
                last_visit: at,
                visit_times: Vec::new(),
            });
            entry.url = url.to_owned();
            if !title.is_empty() {
                entry.title = title.to_owned();
            }
            if let Some(icon) = favicon.filter(|icon| favicon_worth_keeping(icon)) {
                entry.favicon = Some(icon.to_owned());
            }
            entry.visits = entry.visits.saturating_add(1);
            entry.last_visit = entry.last_visit.max(at);
            entry.visit_times.push(at);
            let over = entry.visit_times.len().saturating_sub(MAX_VISIT_TIMES);
            entry.visit_times.drain(..over);
            self.trim();
        }

        fn set_title(&mut self, url: &str, title: &str) -> bool {
            match self.entries.get_mut(&page_key(url)) {
                Some(entry) if entry.title != title => {
                    entry.title = title.to_owned();
                    true
                }
                _ => false,
            }
        }

        fn remove(&mut self, url: &str) -> bool {
            self.entries.shift_remove(&page_key(url)).is_some()
        }

        fn remove_between(&mut self, from: Millis, to: Millis) -> usize {
            let before = self.entries.len();
            self.entries
                .retain(|_, entry| entry.last_visit < from || entry.last_visit >= to);
            before - self.entries.len()
        }

        fn clear(&mut self) {
            self.entries.clear();
        }

        fn trim(&mut self) {
            self.trim_to_cap(MAX_ENTRIES);
        }

        fn trim_to_cap(&mut self, cap: usize) {
            if self.entries.len() <= cap {
                return;
            }
            self.entries
                .sort_by(|_, a, _, b| b.last_visit.cmp(&a.last_visit));
            self.entries.truncate(cap);
        }
    }

    fn assert_same(actual: &History, reference: &ReferenceHistory) {
        assert_eq!(actual.len(), reference.entries.len());
        assert_eq!(actual.is_empty(), reference.entries.is_empty());
        let actual_entries: Vec<HistoryEntry> = actual.entries().cloned().collect();
        let reference_entries: Vec<HistoryEntry> = reference.entries.values().cloned().collect();
        assert_eq!(actual_entries, reference_entries);
        for entry in reference.entries.values() {
            assert_eq!(actual.get(&entry.url), Some(entry));
        }
        assert_eq!(
            serde_json::to_value(&actual_entries).unwrap(),
            serde_json::to_value(&reference_entries).unwrap()
        );
        assert_eq!(format!("{actual:?}"), format!("{:?}", reference.entries));
        let rebuilt = History::from_entries(reference.entries.values().cloned());
        assert!(actual.eq(&rebuilt));
        assert!(rebuilt.eq(actual));
    }

    fn generated_url(id: u8, variant: u8) -> String {
        if id == 63 && variant == 5 {
            return "javascript:alert(1)".into();
        }
        if id == 63 && variant == 6 {
            return String::new();
        }
        let base = format!("https://host{}.example/page{}", id % 11, id / 11);
        match variant % 7 {
            0 => base,
            1 => format!("{base}#fragment"),
            2 => format!("{base}/"),
            3 => format!("{base}#/route"),
            4 => format!("{base}?query=1#fragment"),
            5 => format!("{base}#!/hash-route"),
            _ => base,
        }
    }

    fn generated_entry(id: u8, variant: u8, clock: i64) -> HistoryEntry {
        HistoryEntry {
            url: generated_url(id, variant),
            title: format!("Title {id}"),
            favicon: variant
                .is_multiple_of(5)
                .then(|| format!("https://host{}.example/favicon.ico", id % 11)),
            visits: 1,
            last_visit: clock,
            visit_times: vec![clock],
        }
    }

    fn apply_generated_op(
        actual: &mut History,
        reference: &mut ReferenceHistory,
        op: (u8, u8, u8, u16, u8),
    ) {
        let (kind, id, variant, time, extra) = op;
        let url = generated_url(id, variant);
        let at = NOW + i64::from(time) - 1_000;
        match kind % 11 {
            0..=3 => {
                let title = if variant % 4 == 0 {
                    format!("Title {id}")
                } else {
                    String::new()
                };
                let favicon =
                    (extra % 7 == 0).then(|| format!("https://host{}.example/icon.ico", id % 11));
                actual.record_visit(&url, &title, favicon.as_deref(), at);
                reference.record_visit(&url, &title, favicon.as_deref(), at);
            }
            4 => {
                let title = format!("Renamed {id}");
                assert_eq!(
                    actual.set_title(&url, &title),
                    reference.set_title(&url, &title)
                );
            }
            5 => {
                assert_eq!(actual.remove(&url), reference.remove(&url));
            }
            6 => {
                let urls: Vec<String> = (0..4)
                    .map(|offset| generated_url(id.wrapping_add(offset), variant))
                    .collect();
                let actual_removed = actual.remove_many(urls.iter().map(String::as_str));
                let reference_removed = urls
                    .iter()
                    .map(|url| usize::from(reference.remove(url)))
                    .sum::<usize>();
                assert_eq!(actual_removed, reference_removed);
            }
            7 => {
                let width = i64::from(extra) + 1;
                let (from, to) = if variant % 2 == 0 {
                    (at, at + width)
                } else {
                    (at + width, at)
                };
                assert_eq!(
                    actual.remove_between(from, to),
                    reference.remove_between(from, to)
                );
            }
            8 => {
                actual.clear();
                reference.clear();
            }
            9 => {
                let count = usize::from(extra % 24) + 1;
                let entries = (0..count).map(|offset| {
                    let entry_id = id.wrapping_add(offset as u8 * 3);
                    let entry_variant = variant.wrapping_add(offset as u8);
                    generated_entry(
                        entry_id,
                        entry_variant,
                        at + offset as i64 - i64::from(extra % 11),
                    )
                });
                *actual = History::from_entries(entries.clone());
                *reference = ReferenceHistory::from_entries(entries);
            }
            _ => {}
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(300))]
        #[test]
        fn random_sequences_match_indexmap(
            ops in proptest::collection::vec(
                (0u8..11, 0u8..64, 0u8..7, 0u16..2_000, 0u8..90),
                1..240
            )
        ) {
            let mut actual = History::default();
            let mut reference = ReferenceHistory::default();
            let mut snapshots = Vec::new();
            for (step, op) in ops.iter().copied().enumerate() {
                apply_generated_op(&mut actual, &mut reference, op);
                assert_same(&actual, &reference);
                if op.4 % 5 == 0 && snapshots.len() < 5 {
                    snapshots.push((actual.clone(), reference.clone()));
                }
                prop_assert!(step < 240);
            }
            for (actual, reference) in snapshots {
                assert_same(&actual, &reference);
            }
        }
    }

    fn assert_large_same(actual: &History, reference: &ReferenceHistory) {
        assert_eq!(actual.len(), reference.entries.len());
        assert!(actual.entries().eq(reference.entries.values()));
    }

    #[test]
    fn small_cap_fast_trimming_matches_indexmap_repeatedly() {
        const CAP: usize = 9;
        const STEPS: usize = 180;
        let entries: Vec<HistoryEntry> = (0..CAP)
            .map(|index| {
                let at = NOW + (CAP - index) as i64;
                HistoryEntry {
                    url: format!("https://small-cap.example/{index}"),
                    title: format!("Small cap {index}"),
                    favicon: None,
                    visits: 1,
                    last_visit: at,
                    visit_times: vec![at],
                }
            })
            .collect();
        let mut actual = History::from_entries(entries.clone());
        let mut reference = ReferenceHistory::from_entries(entries);
        let mut snapshots = vec![(actual.clone(), reference.clone())];
        let mut fast_trims = 0;
        for step in 0..STEPS {
            let at = NOW + CAP as i64 + step as i64 + 1;
            let url = format!("https://small-cap-new.example/{step}");
            let base_before = Arc::as_ptr(&actual.base);
            actual.record_visit_with_limits(&url, "Small cap new", None, at, CAP, usize::MAX);
            reference.record_visit(&url, "Small cap new", None, at);
            reference.trim_to_cap(CAP);
            fast_trims += usize::from(Arc::as_ptr(&actual.base) == base_before);
            if step % 29 == 0 {
                snapshots.push((actual.clone(), reference.clone()));
            }
            assert_same(&actual, &reference);
        }
        assert_eq!(fast_trims, STEPS);
        for (actual, reference) in snapshots {
            assert_same(&actual, &reference);
        }
    }

    #[test]
    fn cap_insert_keeps_base_shared_and_delta_bounded() {
        let entries: Vec<HistoryEntry> = (0..MAX_ENTRIES)
            .map(|index| HistoryEntry {
                url: format!("https://base-{index}.example/"),
                title: format!("Base {index}"),
                favicon: None,
                visits: 1,
                last_visit: NOW + index as i64,
                visit_times: vec![NOW + index as i64],
            })
            .collect();
        let mut actual = History::from_entries(entries);
        actual.record_visit("https://first-new.example/", "first", None, NOW + 1);
        let base_before = Arc::as_ptr(&actual.base);
        let snapshot = actual.clone();
        actual.record_visit("https://second-new.example/", "second", None, NOW + 2);
        assert_eq!(Arc::as_ptr(&actual.base), base_before);
        assert!(Arc::ptr_eq(&actual.base, &snapshot.base));
        assert!(actual.delta.mutations < COMPACT_AFTER);
        assert_eq!(actual.len(), MAX_ENTRIES);
        assert_eq!(snapshot.len(), MAX_ENTRIES);
    }

    #[test]
    fn cap_trimming_matches_indexmap_with_held_snapshots() {
        let entries: Vec<HistoryEntry> = (0..MAX_ENTRIES + 32)
            .map(|index| {
                let at = NOW - ((index as i64 * 7_919) % 5_000);
                HistoryEntry {
                    url: format!("https://cap.example/{index}"),
                    title: format!("Cap {index}"),
                    favicon: None,
                    visits: 1,
                    last_visit: at,
                    visit_times: vec![at],
                }
            })
            .collect();
        let mut actual = History::from_entries(entries.clone());
        let mut reference = ReferenceHistory::from_entries(entries);
        assert_eq!(actual.len(), MAX_ENTRIES);
        assert_large_same(&actual, &reference);
        let first_snapshot = (actual.clone(), reference.clone());
        let mut snapshots = vec![first_snapshot];
        for step in 0..48 {
            let at = NOW + step + 1;
            match step % 6 {
                0 => {
                    let url = format!("https://new-cap.example/{step}");
                    actual.record_visit(&url, "New cap", None, at);
                    reference.record_visit(&url, "New cap", None, at);
                }
                1 => {
                    let url = format!("https://cap.example/{}", (step as usize * 1_979) % 97_000);
                    actual.record_visit(&url, "Cap update", None, at - (step % 5));
                    reference.record_visit(&url, "Cap update", None, at - (step % 5));
                }
                2 => {
                    let url = format!("https://cap.example/{}", (step as usize * 2_131) % 97_000);
                    assert_eq!(actual.remove(&url), reference.remove(&url));
                }
                3 => {
                    let url = format!("https://cap.example/{}", (step as usize * 2_131) % 97_000);
                    actual.record_visit(&url, "Reinserted", None, at);
                    reference.record_visit(&url, "Reinserted", None, at);
                }
                4 => {
                    let url = format!("https://cap.example/{}", (step as usize * 1_979) % 97_000);
                    let title = format!("Retitled {step}");
                    assert_eq!(
                        actual.set_title(&url, &title),
                        reference.set_title(&url, &title)
                    );
                }
                _ => {
                    let from = at - 100;
                    assert_eq!(
                        actual.remove_between(from, at + 1),
                        reference.remove_between(from, at + 1)
                    );
                }
            }
            if step % 11 == 0 {
                snapshots.push((actual.clone(), reference.clone()));
            }
            assert_large_same(&actual, &reference);
        }
        assert_large_same(&actual, &reference);
        for (actual, reference) in snapshots {
            assert_large_same(&actual, &reference);
        }
    }

    #[test]
    fn replacements_and_removals_keep_insertion_order() {
        let entry = |url: &str, title: &str| HistoryEntry {
            url: url.into(),
            title: title.into(),
            favicon: None,
            visits: 1,
            last_visit: NOW,
            visit_times: vec![NOW],
        };
        let mut history = History::from_entries([
            entry("https://a.example/", "One"),
            entry("https://b.example/", "B"),
            entry("https://a.example/", "Two"),
        ]);
        let titles = |history: &History| {
            history
                .entries()
                .map(|entry| entry.title.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(titles(&history), ["Two", "B"]);
        history.record_visit("https://b.example/", "B", None, NOW + 1);
        assert_eq!(titles(&history), ["Two", "B"]);
        assert!(history.remove("https://a.example/"));
        assert_eq!(titles(&history), ["B"]);
        history.record_visit("https://a.example/", "Two", None, NOW + 2);
        assert_eq!(titles(&history), ["B", "Two"]);
    }

    #[test]
    fn equality_ignores_entry_order_but_not_entry_contents() {
        let entry = |url: &str, title: &str, at: Millis| HistoryEntry {
            url: url.into(),
            title: title.into(),
            favicon: None,
            visits: 1,
            last_visit: at,
            visit_times: vec![at],
        };
        let first = History::from_entries([
            entry("https://a.example/", "A", NOW),
            entry("https://b.example/", "B", NOW),
        ]);
        let reordered = History::from_entries([
            entry("https://b.example/", "B", NOW),
            entry("https://a.example/", "A", NOW),
        ]);
        let changed = History::from_entries([
            entry("https://b.example/", "B", NOW),
            entry("https://a.example/", "A", NOW + 1),
        ]);
        assert_eq!(first, reordered);
        assert_ne!(first, changed);
    }

    #[test]
    fn updates_share_the_base_and_untouched_entries_while_a_snapshot_is_held() {
        let entries = (0..1_000).map(|index| HistoryEntry {
            url: format!("https://example.com/{index}"),
            title: "Example".into(),
            favicon: None,
            visits: 1,
            last_visit: NOW,
            visit_times: vec![NOW],
        });
        let mut history = History::from_entries(entries);
        let snapshot = history.clone();
        let before: Vec<Arc<HistoryEntry>> = snapshot.entries_with_arcs().map(Arc::clone).collect();
        history.record_visit("https://example.com/999", "Example", None, NOW + 1);
        assert!(Arc::ptr_eq(&snapshot.base, &history.base));
        let shared = before
            .iter()
            .zip(history.entries_with_arcs())
            .enumerate()
            .filter(|(index, (before, after))| *index != 999 && Arc::ptr_eq(before, after))
            .count();
        assert_eq!(shared, 999);
        assert!(history.delta.base.len() <= COMPACT_AFTER);
    }

    #[test]
    fn frecency_prefers_recent_frequent_pages() {
        let fresh = HistoryEntry {
            url: "a".into(),
            title: String::new(),
            favicon: None,
            visits: 5,
            last_visit: NOW,
            visit_times: vec![NOW],
        };
        let stale = HistoryEntry {
            last_visit: NOW - 200 * DAY_MS,
            visit_times: vec![NOW - 200 * DAY_MS],
            ..fresh.clone()
        };
        assert!(fresh.frecency(NOW) > stale.frecency(NOW));
        let mut history = History::from_entries([
            stale,
            HistoryEntry {
                url: "b".into(),
                ..fresh
            },
        ]);
        assert_eq!(history.top_sites(1, NOW)[0].url, "b");
        assert_eq!(history.search("B", 5).len(), 1);
        assert_eq!(
            history.remove_between(NOW - 300 * DAY_MS, NOW - 100 * DAY_MS),
            1
        );
        assert!(history.remove("b"));
        assert!(history.is_empty());
    }
}
