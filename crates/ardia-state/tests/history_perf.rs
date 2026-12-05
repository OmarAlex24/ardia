use ardia_state::actions::Action;
use ardia_state::history::{History, HistoryEntry, MAX_ENTRIES, MAX_VISIT_TIMES};
use ardia_state::ids::{IdGen, ProfileId};
use ardia_state::model::Millis;
use ardia_state::omnibox::suggest::page_key;
use ardia_state::persistence::session::{LoadOptions, SessionData};
use ardia_state::state::BrowserState;
use ardia_state::store::BrowserStore;
use indexmap::IndexMap;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct CountingAllocator;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

const NOW: Millis = 1_795_656_501_578;

#[derive(Clone, Default)]
struct IndexHistory {
    entries: IndexMap<String, HistoryEntry>,
}

impl IndexHistory {
    fn from_entries(entries: impl IntoIterator<Item = HistoryEntry>) -> Self {
        let mut history = IndexHistory::default();
        for entry in entries {
            history.entries.insert(page_key(&entry.url), entry);
        }
        history.trim();
        history
    }

    fn record_visit(&mut self, url: &str, title: &str, favicon: Option<&str>, at: Millis) {
        if url.is_empty() || ardia_state::omnibox::url::is_javascript_url(url) {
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
        if let Some(icon) = favicon {
            entry.favicon = Some(icon.to_owned());
        }
        entry.visits = entry.visits.saturating_add(1);
        entry.last_visit = entry.last_visit.max(at);
        entry.visit_times.push(at);
        let over = entry.visit_times.len().saturating_sub(MAX_VISIT_TIMES);
        entry.visit_times.drain(..over);
        self.trim();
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

    fn trim(&mut self) {
        if self.entries.len() <= MAX_ENTRIES {
            return;
        }
        self.entries
            .sort_by(|_, a, _, b| b.last_visit.cmp(&a.last_visit));
        self.entries.truncate(MAX_ENTRIES);
    }
}

fn entries(count: usize) -> Vec<HistoryEntry> {
    (0..count)
        .map(|index| HistoryEntry {
            url: format!("https://example.com/{index}/a-page-title"),
            title: format!("Example page {index}"),
            favicon: None,
            visits: 1,
            last_visit: NOW - count as i64 + index as i64,
            visit_times: vec![NOW - count as i64 + index as i64],
        })
        .collect()
}

fn live_bytes() -> usize {
    LIVE_BYTES.load(Ordering::Relaxed)
}

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort_unstable();
    samples[samples.len() / 2]
}

fn micros(at: Duration) -> f64 {
    at.as_secs_f64() * 1_000_000.0
}

fn measure<F>(mut measure: F) -> Duration
where
    F: FnMut() -> Duration,
{
    measure()
}

fn measure_record_existing() -> (Duration, Duration) {
    let target = format!("https://example.com/{}/a-page-title", MAX_ENTRIES - 1);
    let mut index_current = Arc::new(IndexHistory::from_entries(entries(MAX_ENTRIES)));
    let mut overlay_current = Arc::new(History::from_entries(entries(MAX_ENTRIES)));
    let index_held = Arc::clone(&index_current);
    let overlay_held = Arc::clone(&overlay_current);
    for step in 0..8 {
        let index_held_now = Arc::clone(&index_current);
        Arc::make_mut(&mut index_current).record_visit(&target, "Example", None, NOW + step + 1);
        drop(index_held_now);
        let overlay_held_now = Arc::clone(&overlay_current);
        Arc::make_mut(&mut overlay_current).record_visit(&target, "Example", None, NOW + step + 1);
        drop(overlay_held_now);
    }
    let mut index_samples = Vec::new();
    let mut overlay_samples = Vec::new();
    for step in 8..72 {
        let index_sample = {
            let held_now = Arc::clone(&index_current);
            let sample = measure(|| {
                let started = Instant::now();
                Arc::make_mut(&mut index_current).record_visit(
                    &target,
                    "Example",
                    None,
                    NOW + step + 1,
                );
                started.elapsed()
            });
            drop(held_now);
            sample
        };
        let overlay_sample = {
            let held_now = Arc::clone(&overlay_current);
            let sample = measure(|| {
                let started = Instant::now();
                Arc::make_mut(&mut overlay_current).record_visit(
                    &target,
                    "Example",
                    None,
                    NOW + step + 1,
                );
                started.elapsed()
            });
            drop(held_now);
            sample
        };
        index_samples.push(index_sample);
        overlay_samples.push(overlay_sample);
    }
    drop(index_held);
    drop(overlay_held);
    (median(index_samples), median(overlay_samples))
}

fn measure_record_new_at_cap() -> (Duration, Duration) {
    let mut index_current = Arc::new(IndexHistory::from_entries(entries(MAX_ENTRIES)));
    let mut overlay_current = Arc::new(History::from_entries(entries(MAX_ENTRIES)));
    let index_held = Arc::clone(&index_current);
    let overlay_held = Arc::clone(&overlay_current);
    let mut index_samples = Vec::new();
    let mut overlay_samples = Vec::new();
    for step in 0..16 {
        let url = format!("https://new.example/{step}/a-page-title");
        let at = NOW + step + 1;
        let index_sample = {
            let held_now = Arc::clone(&index_current);
            let sample = measure(|| {
                let started = Instant::now();
                Arc::make_mut(&mut index_current).record_visit(&url, "New", None, at);
                started.elapsed()
            });
            drop(held_now);
            sample
        };
        let overlay_sample = {
            let held_now = Arc::clone(&overlay_current);
            let sample = measure(|| {
                let started = Instant::now();
                Arc::make_mut(&mut overlay_current).record_visit(&url, "New", None, at);
                started.elapsed()
            });
            drop(held_now);
            sample
        };
        index_samples.push(index_sample);
        overlay_samples.push(overlay_sample);
    }
    drop(index_held);
    drop(overlay_held);
    (median(index_samples), median(overlay_samples))
}

fn measure_remove_pages() -> (Duration, Duration) {
    let urls: Vec<String> = (0..100)
        .map(|index| format!("https://example.com/{index}/a-page-title"))
        .collect();
    let mut index_samples = Vec::new();
    let mut overlay_samples = Vec::new();
    for _ in 0..7 {
        let mut index_current = Arc::new(IndexHistory::from_entries(entries(MAX_ENTRIES)));
        let mut overlay_current = Arc::new(History::from_entries(entries(MAX_ENTRIES)));
        let index_held = Arc::clone(&index_current);
        let overlay_held = Arc::clone(&overlay_current);
        let index_sample = measure(|| {
            let started = Instant::now();
            for url in &urls {
                Arc::make_mut(&mut index_current).remove(url);
            }
            started.elapsed()
        });
        let overlay_sample = measure(|| {
            let started = Instant::now();
            Arc::make_mut(&mut overlay_current).remove_many(urls.iter().map(String::as_str));
            started.elapsed()
        });
        index_samples.push(index_sample);
        overlay_samples.push(overlay_sample);
        drop(index_held);
        drop(overlay_held);
    }
    (median(index_samples), median(overlay_samples))
}

fn store_with(history: History) -> BrowserStore {
    let mut state = BrowserState::from_session(SessionData::fresh(LoadOptions::default()), NOW);
    let mut histories = IndexMap::new();
    histories.insert(String::new(), Arc::new(history));
    state.history = Arc::new(histories);
    BrowserStore::in_memory(state, IdGen::with_launch("history-perf"))
}

fn measure_remove_pages_dispatch() -> Duration {
    let profile = ProfileId::default_profile();
    let urls: Vec<String> = (0..100)
        .map(|index| format!("https://example.com/{index}/a-page-title"))
        .collect();
    let mut samples = Vec::new();
    for _ in 0..7 {
        let store = store_with(History::from_entries(entries(MAX_ENTRIES)));
        let held = store.snapshot();
        let sample = measure(|| {
            let started = Instant::now();
            store
                .dispatch_at(
                    Action::RemoveHistoryPages {
                        profile: profile.clone(),
                        urls: urls.clone(),
                    },
                    NOW,
                )
                .unwrap();
            started.elapsed()
        });
        samples.push(sample);
        drop(held);
    }
    median(samples)
}

fn measure_remove_between() -> (Duration, Duration) {
    let from = NOW - MAX_ENTRIES as i64 + 20_000;
    let to = NOW - MAX_ENTRIES as i64 + 80_000;
    let mut index_samples = Vec::new();
    let mut overlay_samples = Vec::new();
    for _ in 0..7 {
        let mut index_current = Arc::new(IndexHistory::from_entries(entries(MAX_ENTRIES)));
        let mut overlay_current = Arc::new(History::from_entries(entries(MAX_ENTRIES)));
        let index_held = Arc::clone(&index_current);
        let overlay_held = Arc::clone(&overlay_current);
        let index_sample = measure(|| {
            let started = Instant::now();
            Arc::make_mut(&mut index_current).remove_between(from, to);
            started.elapsed()
        });
        let overlay_sample = measure(|| {
            let started = Instant::now();
            Arc::make_mut(&mut overlay_current).remove_between(from, to);
            started.elapsed()
        });
        index_samples.push(index_sample);
        overlay_samples.push(overlay_sample);
        drop(index_held);
        drop(overlay_held);
    }
    (median(index_samples), median(overlay_samples))
}

fn measure_from_entries() -> (Duration, Duration) {
    let mut index_samples = Vec::new();
    let mut overlay_samples = Vec::new();
    for _ in 0..7 {
        let index_input = entries(MAX_ENTRIES);
        let overlay_input = entries(MAX_ENTRIES);
        let started = Instant::now();
        drop(IndexHistory::from_entries(index_input));
        let index_sample = started.elapsed();
        let started = Instant::now();
        drop(History::from_entries(overlay_input));
        let overlay_sample = started.elapsed();
        index_samples.push(index_sample);
        overlay_samples.push(overlay_sample);
    }
    (median(index_samples), median(overlay_samples))
}

fn measure_steady_state() -> (usize, usize) {
    let before = live_bytes();
    let index = IndexHistory::from_entries(entries(MAX_ENTRIES));
    let index_bytes = live_bytes() - before;
    drop(index);
    let before = live_bytes();
    let overlay = History::from_entries(entries(MAX_ENTRIES));
    let overlay_bytes = live_bytes() - before;
    drop(overlay);
    (index_bytes, overlay_bytes)
}

#[test]
fn history_performance_measurements() {
    let (index_memory, overlay_memory) = measure_steady_state();
    println!(
        "steady_state_mib indexmap={:.2} overlay={:.2}",
        index_memory as f64 / 1024.0 / 1024.0,
        overlay_memory as f64 / 1024.0 / 1024.0
    );
    let (index_existing, overlay_existing) = measure_record_existing();
    println!(
        "record_existing_us indexmap={:.1} overlay={:.1}",
        micros(index_existing),
        micros(overlay_existing)
    );
    let (index_new_cap, overlay_new_cap) = measure_record_new_at_cap();
    println!(
        "record_new_at_cap_us indexmap={:.1} overlay={:.1}",
        micros(index_new_cap),
        micros(overlay_new_cap)
    );
    let (index_remove, overlay_remove) = measure_remove_pages();
    println!(
        "remove_pages_100_us indexmap={:.1} overlay={:.1}",
        micros(index_remove),
        micros(overlay_remove)
    );
    println!(
        "remove_pages_100_dispatch_us overlay={:.1}",
        micros(measure_remove_pages_dispatch())
    );
    let (index_between, overlay_between) = measure_remove_between();
    println!(
        "remove_between_us indexmap={:.1} overlay={:.1}",
        micros(index_between),
        micros(overlay_between)
    );
    let (index_from, overlay_from) = measure_from_entries();
    println!(
        "from_entries_100k_us indexmap={:.1} overlay={:.1}",
        micros(index_from),
        micros(overlay_from)
    );
    assert!(overlay_memory <= index_memory);
    assert!(overlay_existing < Duration::from_millis(1));
    assert!(overlay_new_cap < index_new_cap);
    assert!(overlay_new_cap < Duration::from_millis(13));
    assert!(overlay_remove < Duration::from_millis(5));
    assert!(overlay_between < index_between);
    assert!(overlay_between < Duration::from_millis(3));
    assert!(overlay_from < index_from);
    assert!(overlay_from < Duration::from_millis(35));
}
