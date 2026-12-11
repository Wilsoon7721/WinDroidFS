use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

pub const BLOCK: u64 = 256 * 1024;
const CAPACITY: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Key {
    path: String,
    size: u64,
    stamp: u64,
    index: u64,
}

enum Slot {
    Loading,
    Ready { data: Arc<Vec<u8>>, used: u64 },
}

#[derive(Default)]
struct State {
    slots: HashMap<Key, Slot>,
    clock: u64,
    generation: u64,
}

#[derive(Default)]
pub struct ReadCache {
    state: Mutex<State>,
    loaded: Condvar,
}

struct Loading<'a> {
    cache: &'a ReadCache,
    key: &'a Key,
    generation: u64,
    data: Option<Arc<Vec<u8>>>,
}

impl Drop for Loading<'_> {
    fn drop(&mut self) {
        let mut state = self.cache.lock();
        let still_loading = matches!(state.slots.get(self.key), Some(Slot::Loading));
        match self.data.take() {
            Some(data) if still_loading && state.generation == self.generation => {
                state.clock += 1;
                let used = state.clock;
                state
                    .slots
                    .insert(self.key.clone(), Slot::Ready { data, used });
                evict(&mut state);
            }
            _ if still_loading => {
                state.slots.remove(self.key);
            }
            _ => {}
        }
        drop(state);
        self.cache.loaded.notify_all();
    }
}

fn evict(state: &mut State) {
    while state
        .slots
        .values()
        .filter(|s| matches!(s, Slot::Ready { .. }))
        .count()
        > CAPACITY
    {
        let oldest = state
            .slots
            .iter()
            .filter_map(|(key, slot)| match slot {
                Slot::Ready { used, .. } => Some((*used, key.clone())),
                Slot::Loading => None,
            })
            .min_by_key(|(used, _)| *used)
            .map(|(_, key)| key);
        match oldest {
            Some(key) => {
                state.slots.remove(&key);
            }
            None => return,
        }
    }
}

impl ReadCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn read<E>(
        &self,
        path: &str,
        size: u64,
        stamp: u64,
        offset: u64,
        buf: &mut [u8],
        fetch: impl Fn(u64, u32) -> Result<Vec<u8>, E>,
    ) -> Result<usize, E> {
        let end = size.min(offset.saturating_add(buf.len() as u64));
        let mut filled = 0usize;
        let mut at = offset;
        while at < end {
            let index = at / BLOCK;
            let start = index * BLOCK;
            let key = Key {
                path: path.to_string(),
                size,
                stamp,
                index,
            };
            let want = (size - start).min(BLOCK) as u32;
            let block = self.block(&key, || fetch(start, want))?;
            let within = (at - start) as usize;
            if within >= block.len() {
                break;
            }
            let n = (block.len() - within).min((end - at) as usize);
            buf[filled..filled + n].copy_from_slice(&block[within..within + n]);
            filled += n;
            at += n as u64;
            if block.len() < want as usize {
                break;
            }
        }
        Ok(filled)
    }

    fn block<E>(
        &self,
        key: &Key,
        fetch: impl FnOnce() -> Result<Vec<u8>, E>,
    ) -> Result<Arc<Vec<u8>>, E> {
        let mut state = self.lock();
        loop {
            state.clock += 1;
            let now = state.clock;
            let loading = match state.slots.get_mut(key) {
                Some(Slot::Ready { data, used }) => {
                    *used = now;
                    return Ok(data.clone());
                }
                Some(Slot::Loading) => true,
                None => false,
            };
            if !loading {
                break;
            }
            state = self.loaded.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.slots.insert(key.clone(), Slot::Loading);
        let mut loading = Loading {
            cache: self,
            key,
            generation: state.generation,
            data: None,
        };
        drop(state);
        let data = Arc::new(fetch()?);
        loading.data = Some(data.clone());
        Ok(data)
    }

    pub fn forget(&self, path: &str) {
        let mut state = self.lock();
        state.generation += 1;
        state.slots.retain(|key, _| key.path != path);
        drop(state);
        self.loaded.notify_all();
    }

    pub fn clear(&self) {
        let mut state = self.lock();
        state.generation += 1;
        state.slots.clear();
        drop(state);
        self.loaded.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn file(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    fn fetcher<'a>(
        data: &'a [u8],
        calls: &'a AtomicUsize,
    ) -> impl Fn(u64, u32) -> Result<Vec<u8>, ()> + 'a {
        move |offset, len| {
            calls.fetch_add(1, Ordering::SeqCst);
            let start = (offset as usize).min(data.len());
            let end = (start + len as usize).min(data.len());
            Ok(data[start..end].to_vec())
        }
    }

    #[test]
    fn small_reads_share_one_block_fetch() {
        let data = file(600_000);
        let calls = AtomicUsize::new(0);
        let cache = ReadCache::new();
        let mut buf = [0u8; 4096];
        for i in 0..60 {
            let offset = i * 4096;
            let n = cache
                .read(
                    "/f",
                    data.len() as u64,
                    1,
                    offset,
                    &mut buf,
                    fetcher(&data, &calls),
                )
                .unwrap();
            assert_eq!(n, 4096);
            assert_eq!(&buf[..], &data[offset as usize..offset as usize + 4096]);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn reads_across_blocks_and_stop_at_the_end() {
        let data = file(BLOCK as usize + 1000);
        let calls = AtomicUsize::new(0);
        let cache = ReadCache::new();
        let mut buf = vec![0u8; 8192];
        let offset = BLOCK - 4096;
        let n = cache
            .read(
                "/f",
                data.len() as u64,
                1,
                offset,
                &mut buf,
                fetcher(&data, &calls),
            )
            .unwrap();
        assert_eq!(n, 4096 + 1000);
        assert_eq!(&buf[..n], &data[offset as usize..]);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_short_block_ends_the_read() {
        let data = file(1000);
        let calls = AtomicUsize::new(0);
        let cache = ReadCache::new();
        let mut buf = vec![0u8; 4096];
        let n = cache
            .read("/f", 5000, 1, 0, &mut buf, fetcher(&data, &calls))
            .unwrap();
        assert_eq!(n, 1000);
    }

    #[test]
    fn a_changed_file_or_forget_fetches_again() {
        let data = file(10_000);
        let calls = AtomicUsize::new(0);
        let cache = ReadCache::new();
        let mut buf = [0u8; 100];
        let size = data.len() as u64;
        cache
            .read("/f", size, 1, 0, &mut buf, fetcher(&data, &calls))
            .unwrap();
        cache
            .read("/f", size, 2, 0, &mut buf, fetcher(&data, &calls))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        cache.forget("/f");
        cache
            .read("/f", size, 2, 0, &mut buf, fetcher(&data, &calls))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        cache.clear();
        cache
            .read("/f", size, 2, 0, &mut buf, fetcher(&data, &calls))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn errors_are_not_kept() {
        let cache = ReadCache::new();
        let mut buf = [0u8; 10];
        let failed = cache.read("/f", 100, 1, 0, &mut buf, |_, _| Err::<Vec<u8>, _>("down"));
        assert_eq!(failed, Err("down"));
        let n = cache
            .read("/f", 100, 1, 0, &mut buf, |_, len| {
                Ok::<_, &str>(vec![7u8; len as usize])
            })
            .unwrap();
        assert_eq!(n, 10);
    }

    #[test]
    fn old_blocks_are_evicted() {
        let data = file((CAPACITY + 10) * BLOCK as usize);
        let calls = AtomicUsize::new(0);
        let cache = ReadCache::new();
        let mut buf = [0u8; 1];
        let size = data.len() as u64;
        for i in 0..(CAPACITY as u64 + 10) {
            cache
                .read("/f", size, 1, i * BLOCK, &mut buf, fetcher(&data, &calls))
                .unwrap();
        }
        let ready = cache.lock().slots.len();
        assert_eq!(ready, CAPACITY);
        cache
            .read("/f", size, 1, 0, &mut buf, fetcher(&data, &calls))
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), CAPACITY + 11);
    }

    #[test]
    fn concurrent_readers_wait_for_one_fetch() {
        let data = file(BLOCK as usize);
        let calls = AtomicUsize::new(0);
        let cache = ReadCache::new();
        std::thread::scope(|s| {
            for t in 0..16u64 {
                let (cache, data, calls) = (&cache, &data, &calls);
                s.spawn(move || {
                    let mut buf = [0u8; 4096];
                    let n = cache
                        .read(
                            "/f",
                            data.len() as u64,
                            1,
                            t * 4096,
                            &mut buf,
                            |offset, len| {
                                calls.fetch_add(1, Ordering::SeqCst);
                                std::thread::sleep(Duration::from_millis(100));
                                let start = offset as usize;
                                Ok::<_, ()>(data[start..start + len as usize].to_vec())
                            },
                        )
                        .unwrap();
                    assert_eq!(
                        &buf[..n],
                        &data[(t * 4096) as usize..(t * 4096) as usize + 4096]
                    );
                });
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
