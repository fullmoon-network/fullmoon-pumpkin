use std::cell::RefCell;

use pumpkin_util::math::vector3::Vector3;
use rustc_hash::FxHashMap;

use crate::entity::ai::pathfinder::node::PathType;

const CACHE_SIZE: usize = 4096;
const CACHE_MASK: usize = CACHE_SIZE - 1;
const POOL_MAX_BUFFERS: usize = 4;

#[derive(Debug, Clone, Copy)]
struct CacheEntry {
    key: i64,
    generation: u32,
    path_type: PathType,
}

impl CacheEntry {
    const EMPTY: Self = Self {
        key: 0,
        generation: 0,
        path_type: PathType::Blocked,
    };
}

thread_local! {
    static PATH_TYPE_CACHE_POOL: RefCell<Vec<(Vec<CacheEntry>, u32)>> = const { RefCell::new(Vec::new()) };
}

#[derive(Debug, Clone)]
pub struct PathTypeCache {
    entries: Vec<CacheEntry>,
    generation: u32,
    overflow_cache: FxHashMap<Vector3<i32>, PathType>,
}

impl Drop for PathTypeCache {
    fn drop(&mut self) {
        if self.entries.len() == CACHE_SIZE {
            let entries = std::mem::take(&mut self.entries);
            let generation = self.generation;
            let _ = PATH_TYPE_CACHE_POOL.try_with(|pool| {
                if let Ok(mut pool) = pool.try_borrow_mut()
                    && pool.len() < POOL_MAX_BUFFERS
                {
                    pool.push((entries, generation));
                }
            });
        }
    }
}

impl PathTypeCache {
    #[must_use]
    pub fn new() -> Self {
        let pooled = PATH_TYPE_CACHE_POOL
            .try_with(|pool| pool.try_borrow_mut().ok().and_then(|mut p| p.pop()))
            .ok()
            .flatten();

        let (entries, generation) = if let Some((mut entries, prev_gen)) = pooled {
            if prev_gen < u32::MAX {
                (entries, prev_gen + 1)
            } else {
                for e in &mut entries {
                    e.generation = 0;
                }
                (entries, 1)
            }
        } else {
            (vec![CacheEntry::EMPTY; CACHE_SIZE], 1)
        };

        Self {
            entries,
            generation,
            overflow_cache: FxHashMap::default(),
        }
    }

    pub fn get_or_compute<F>(&mut self, pos: Vector3<i32>, compute_fn: F) -> PathType
    where
        F: FnOnce() -> PathType,
    {
        let key = Self::position_to_key(pos);
        let index = Self::key_to_index(key);

        if let Some(cached_type) = self.get_from_array(index, key) {
            return cached_type;
        }

        if !self.overflow_cache.is_empty()
            && let Some(&cached_type) = self.overflow_cache.get(&pos)
        {
            return cached_type;
        }

        let path_type = compute_fn();
        self.insert_internal(pos, key, index, path_type);
        path_type
    }

    #[inline]
    #[must_use]
    pub fn get(&self, pos: Vector3<i32>) -> Option<PathType> {
        let key = Self::position_to_key(pos);
        let index = Self::key_to_index(key);

        if let Some(cached_type) = self.get_from_array(index, key) {
            return Some(cached_type);
        }

        if self.overflow_cache.is_empty() {
            return None;
        }
        self.overflow_cache.get(&pos).copied()
    }

    #[inline]
    pub fn insert(&mut self, pos: Vector3<i32>, path_type: PathType) {
        let key = Self::position_to_key(pos);
        let index = Self::key_to_index(key);
        self.insert_internal(pos, key, index, path_type);
    }

    #[inline]
    fn insert_internal(&mut self, pos: Vector3<i32>, key: i64, index: usize, path_type: PathType) {
        let entry = &mut self.entries[index];
        if entry.generation != self.generation || entry.key != key {
            entry.key = key;
            entry.generation = self.generation;
            entry.path_type = path_type;
        } else {
            self.overflow_cache.insert(pos, path_type);
        }
    }

    #[inline]
    fn get_from_array(&self, index: usize, key: i64) -> Option<PathType> {
        let entry = self.entries[index];
        if entry.generation == self.generation && entry.key == key {
            Some(entry.path_type)
        } else {
            None
        }
    }

    pub fn invalidate(&mut self, pos: Vector3<i32>) {
        let key = Self::position_to_key(pos);
        let index = Self::key_to_index(key);

        let entry = &mut self.entries[index];
        if entry.generation == self.generation && entry.key == key {
            entry.generation = 0;
        }

        if !self.overflow_cache.is_empty() {
            self.overflow_cache.remove(&pos);
        }
    }

    pub fn clear(&mut self) {
        if self.generation < u32::MAX {
            self.generation += 1;
        } else {
            for e in &mut self.entries {
                e.generation = 0;
            }
            self.generation = 1;
        }
        if !self.overflow_cache.is_empty() {
            self.overflow_cache.clear();
        }
    }

    #[inline]
    const fn position_to_key(pos: Vector3<i32>) -> i64 {
        (((pos.x as i64) & 0x03FF_FFFF) << 38)
            | (((pos.z as i64) & 0x03FF_FFFF) << 12)
            | ((pos.y as i64) & 0xFFF)
    }

    #[inline]
    const fn key_to_index(key: i64) -> usize {
        let hash = Self::hash_long(key);
        (hash as usize) & CACHE_MASK
    }

    #[inline]
    const fn hash_long(mut x: i64) -> i64 {
        x ^= x >> 32;
        x = x.wrapping_mul(0xd6e8_feb8_6659_fd93u64 as i64);
        x ^= x >> 32;
        x = x.wrapping_mul(0xd6e8_feb8_6659_fd93u64 as i64);
        x ^= x >> 32;
        x
    }
}

impl Default for PathTypeCache {
    fn default() -> Self {
        Self::new()
    }
}
