use std::sync::{Arc, Mutex, RwLock, Weak};

use pumpkin_data::entity::EntityType;
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::vector3::Vector3;
use rustc_hash::{FxHashMap, FxHashSet};
use uuid::Uuid;

use crate::entity::EntityBase;
use crate::entity::mob::has_game_event_listener;
use crate::entity::player::Player;
use crossbeam::atomic::AtomicCell;

type Registry = Vec<Arc<dyn EntityBase>>;
type PlayerRegistry = Vec<Arc<Player>>;
type Cell = [i32; 3];

const CELL_SIZE: f64 = 4.0;
// This limits index allocation, not entity size or query coverage.
const MAX_ENTITY_CELLS: u64 = 64;
const STACK_BITSET_WORDS: usize = 64;
const STACK_BITSET_MAX_SLOTS: usize = STACK_BITSET_WORDS * 64;

#[derive(Clone, Copy, PartialEq, Eq)]
struct CellRange {
    min: Cell,
    max: Cell,
}

impl CellRange {
    fn of(area: &BoundingBox) -> Option<Self> {
        let min = [area.min.x, area.min.y, area.min.z];
        let max = [area.max.x, area.max.y, area.max.z];
        if min
            .iter()
            .zip(max)
            .any(|(min, max)| !min.is_finite() || !max.is_finite() || *min > max)
        {
            return None;
        }
        Some(Self {
            min: min.map(|n| (n / CELL_SIZE).floor() as i32),
            max: max.map(|n| (n / CELL_SIZE).floor() as i32),
        })
    }

    fn count(self) -> u64 {
        self.min
            .into_iter()
            .zip(self.max)
            .fold(1u64, |count, (min, max)| {
                count.saturating_mul((i64::from(max) - i64::from(min) + 1) as u64)
            })
    }

    fn cells(self) -> impl Iterator<Item = Cell> {
        (self.min[0]..=self.max[0]).flat_map(move |x| {
            (self.min[1]..=self.max[1])
                .flat_map(move |y| (self.min[2]..=self.max[2]).map(move |z| [x, y, z]))
        })
    }

    fn contains(self, cell: Cell) -> bool {
        (0..3).all(|axis| self.min[axis] <= cell[axis] && cell[axis] <= self.max[axis])
    }
}

#[derive(Default)]
struct Index {
    registry: Weak<Registry>,
    slots: FxHashMap<i32, usize>,
    uuids: FxHashMap<Uuid, usize>,
    ranges: Vec<Option<CellRange>>,
    /// Copy of each entity's bounds, so exact tests skip the entity itself.
    bounds: Vec<BoundingBox>,
    types: Vec<&'static EntityType>,
    /// Mobs with game event listeners, in list order.
    listeners: Vec<usize>,
    /// Entities that can return `is_collidable(..) == true` (boats, cushions, shulkers, happy ghasts), in list order.
    collidables: Vec<usize>,
    /// Item entities (`EntityType::ITEM`), in list order.
    items: Vec<usize>,
    cells: FxHashMap<Cell, Vec<usize>>,
    oversized: Vec<usize>,
}

impl Index {
    fn matches(&self, registry: &Arc<Registry>) -> bool {
        self.registry.as_ptr() == Arc::as_ptr(registry)
    }

    fn rebuild(&mut self, registry: &Arc<Registry>) {
        self.slots.clear();
        self.uuids.clear();
        self.ranges.clear();
        self.cells.clear();
        self.oversized.clear();
        self.types.clear();
        self.bounds.clear();
        self.listeners.clear();
        self.collidables.clear();
        self.items.clear();
        for (slot, registered) in registry.iter().enumerate() {
            let entity = registered.get_entity();
            self.slots.insert(entity.entity_id, slot);
            // The first in list order wins, like a linear search.
            self.uuids.entry(entity.entity_uuid).or_insert(slot);
            self.types.push(entity.entity_type);
            if registered.get_mob().is_some_and(has_game_event_listener) {
                self.listeners.push(slot);
            }
            if registered.is_collidable(None)
                || entity.entity_type.id == EntityType::SHULKER.id
                || entity.entity_type.id == EntityType::HAPPY_GHAST.id
            {
                self.collidables.push(slot);
            }
            if entity.entity_type.id == EntityType::ITEM.id {
                self.items.push(slot);
            }
            let bounds = entity.bounding_box.load();
            self.bounds.push(bounds);
            let range = Self::entity_range(&bounds);
            self.ranges.push(range);
            self.insert(slot, range);
        }
        self.registry = Arc::downgrade(registry);
    }

    fn entity_range(area: &BoundingBox) -> Option<CellRange> {
        CellRange::of(area).filter(|range| range.count() <= MAX_ENTITY_CELLS)
    }

    #[inline]
    fn insert_sorted(vec: &mut Vec<usize>, slot: usize) {
        if vec.last().is_none_or(|&last| last < slot) {
            vec.push(slot);
        } else if let Err(pos) = vec.binary_search(&slot) {
            vec.insert(pos, slot);
        }
    }

    fn insert(&mut self, slot: usize, range: Option<CellRange>) {
        if let Some(range) = range {
            for cell in range.cells() {
                Self::insert_sorted(self.cells.entry(cell).or_default(), slot);
            }
        } else {
            Self::insert_sorted(&mut self.oversized, slot);
        }
    }

    fn update(&mut self, entity_id: i32, area: &BoundingBox) {
        let Some(&slot) = self.slots.get(&entity_id) else {
            return;
        };
        self.bounds[slot] = *area;
        let next = Self::entity_range(area);
        let previous = self.ranges[slot];
        if previous == next {
            return;
        }
        if let Some(previous) = previous {
            for cell in previous.cells() {
                if let std::collections::hash_map::Entry::Occupied(mut entry) =
                    self.cells.entry(cell)
                {
                    entry.get_mut().retain(|member| *member != slot);
                    if entry.get().is_empty() {
                        entry.remove();
                    }
                }
            }
        } else {
            self.oversized.retain(|member| *member != slot);
        }
        self.ranges[slot] = next;
        self.insert(slot, next);
    }

    fn intersects(&self, slot: usize, area: &BoundingBox) -> bool {
        area.intersects(&self.bounds[slot])
    }

    /// Slots in registry order whose type passes `matches` and whose bounds intersect `area`.
    #[inline]
    fn query_slots_bitset<const W: usize>(
        &self,
        n: usize,
        range: CellRange,
        area: &BoundingBox,
        mut matches: impl FnMut(&'static EntityType) -> bool,
    ) -> Vec<usize> {
        let words = n.div_ceil(64);
        let mut visited = [0u64; W];
        let mut matched = [0u64; W];
        let mut count = 0usize;

        let mut visit = |slot: usize| {
            let w = slot >> 6;
            let mask = 1u64 << (slot & 63);
            if (visited[w] & mask) != 0 {
                return;
            }
            visited[w] |= mask;
            if matches(self.types[slot]) && self.intersects(slot, area) {
                matched[w] |= mask;
                count += 1;
            }
        };

        for &slot in &self.oversized {
            visit(slot);
        }
        if range.count() <= self.cells.len() as u64 {
            for cell in range.cells() {
                if let Some(members) = self.cells.get(&cell) {
                    for &slot in members {
                        visit(slot);
                    }
                }
            }
        } else {
            for (&cell, members) in &self.cells {
                if range.contains(cell) {
                    for &slot in members {
                        visit(slot);
                    }
                }
            }
        }

        if count == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(count);
        for (w, &bits) in matched[..words].iter().enumerate() {
            let mut bits = bits;
            let base = w << 6;
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                out.push(base + tz);
                bits &= bits - 1;
            }
        }
        out
    }

    #[inline]
    fn query_slots_bitset_into<const W: usize>(
        &self,
        n: usize,
        range: CellRange,
        area: &BoundingBox,
        mut matches: impl FnMut(&'static EntityType) -> bool,
        registry: &[Arc<dyn EntityBase>],
        out: &mut Vec<Arc<dyn EntityBase>>,
    ) {
        let words = n.div_ceil(64);
        let mut visited = [0u64; W];
        let mut matched = [0u64; W];
        let mut count = 0usize;

        let mut visit = |slot: usize| {
            let w = slot >> 6;
            let mask = 1u64 << (slot & 63);
            if (visited[w] & mask) != 0 {
                return;
            }
            visited[w] |= mask;
            if matches(self.types[slot]) && self.intersects(slot, area) {
                matched[w] |= mask;
                count += 1;
            }
        };

        for &slot in &self.oversized {
            visit(slot);
        }
        if range.count() <= self.cells.len() as u64 {
            for cell in range.cells() {
                if let Some(members) = self.cells.get(&cell) {
                    for &slot in members {
                        visit(slot);
                    }
                }
            }
        } else {
            for (&cell, members) in &self.cells {
                if range.contains(cell) {
                    for &slot in members {
                        visit(slot);
                    }
                }
            }
        }

        if count == 0 {
            return;
        }
        out.reserve(count);
        for (w, &bits) in matched[..words].iter().enumerate() {
            let mut bits = bits;
            let base = w << 6;
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                out.push(registry[base + tz].clone());
                bits &= bits - 1;
            }
        }
    }

    #[inline]
    fn for_each_bitset<const W: usize>(
        &self,
        n: usize,
        range: CellRange,
        area: &BoundingBox,
        registry: &[Arc<dyn EntityBase>],
        mut visit_entity: impl FnMut(&Arc<dyn EntityBase>),
    ) {
        let words = n.div_ceil(64);
        let mut visited = [0u64; W];
        let mut matched = [0u64; W];
        let mut count = 0usize;

        let mut visit = |slot: usize| {
            let w = slot >> 6;
            let mask = 1u64 << (slot & 63);
            if (visited[w] & mask) != 0 {
                return;
            }
            visited[w] |= mask;
            if self.intersects(slot, area) {
                matched[w] |= mask;
                count += 1;
            }
        };

        for &slot in &self.oversized {
            visit(slot);
        }
        if range.count() <= self.cells.len() as u64 {
            for cell in range.cells() {
                if let Some(members) = self.cells.get(&cell) {
                    for &slot in members {
                        visit(slot);
                    }
                }
            }
        } else {
            for (&cell, members) in &self.cells {
                if range.contains(cell) {
                    for &slot in members {
                        visit(slot);
                    }
                }
            }
        }

        if count == 0 {
            return;
        }
        for (w, &bits) in matched[..words].iter().enumerate() {
            let mut bits = bits;
            let base = w << 6;
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                visit_entity(&registry[base + tz]);
                bits &= bits - 1;
            }
        }
    }

    fn for_each_entity(
        &self,
        area: &BoundingBox,
        registry: &[Arc<dyn EntityBase>],
        mut visit_entity: impl FnMut(&Arc<dyn EntityBase>),
    ) {
        let n = self.types.len();
        if n == 0 {
            return;
        }
        let Some(range) = CellRange::of(area) else {
            for slot in 0..n {
                if self.intersects(slot, area) {
                    visit_entity(&registry[slot]);
                }
            }
            return;
        };
        if self.oversized.is_empty() && range.min == range.max {
            if let Some(members) = self.cells.get(&range.min) {
                for &slot in members {
                    if self.intersects(slot, area) {
                        visit_entity(&registry[slot]);
                    }
                }
            }
            return;
        }
        if n <= 1024 {
            self.for_each_bitset::<16>(n, range, area, registry, visit_entity);
            return;
        }
        if n <= STACK_BITSET_MAX_SLOTS {
            self.for_each_bitset::<STACK_BITSET_WORDS>(n, range, area, registry, visit_entity);
            return;
        }
        let slots = self.query_slots(area, |_| true);
        for slot in slots {
            visit_entity(&registry[slot]);
        }
    }

    fn query_into(
        &self,
        area: &BoundingBox,
        matches: impl Fn(&'static EntityType) -> bool,
        registry: &[Arc<dyn EntityBase>],
        out: &mut Vec<Arc<dyn EntityBase>>,
    ) {
        let n = self.types.len();
        if n == 0 {
            return;
        }
        let Some(range) = CellRange::of(area) else {
            for slot in 0..n {
                if matches(self.types[slot]) && self.intersects(slot, area) {
                    out.push(registry[slot].clone());
                }
            }
            return;
        };

        // Fast path: single-cell query with no oversized entities.
        // Cell member lists are unique and kept sorted in ascending registry order,
        // so we can skip visited/matched stack bitsets and the second pass entirely.
        if self.oversized.is_empty() && range.min == range.max {
            if let Some(members) = self.cells.get(&range.min) {
                for &slot in members {
                    if matches(self.types[slot]) && self.intersects(slot, area) {
                        out.push(registry[slot].clone());
                    }
                }
            }
            return;
        }

        if n <= 1024 {
            self.query_slots_bitset_into::<16>(n, range, area, matches, registry, out);
            return;
        }
        if n <= STACK_BITSET_MAX_SLOTS {
            self.query_slots_bitset_into::<STACK_BITSET_WORDS>(n, range, area, matches, registry, out);
            return;
        }

        let slots = self.query_slots(area, matches);
        out.reserve(slots.len());
        for slot in slots {
            out.push(registry[slot].clone());
        }
    }

    fn query_slots(
        &self,
        area: &BoundingBox,
        matches: impl Fn(&'static EntityType) -> bool,
    ) -> Vec<usize> {
        let n = self.types.len();
        let Some(range) = CellRange::of(area) else {
            return (0..n)
                .filter(|&slot| matches(self.types[slot]) && self.intersects(slot, area))
                .collect();
        };

        if n <= 1024 {
            return self.query_slots_bitset::<16>(n, range, area, matches);
        }
        if n <= STACK_BITSET_MAX_SLOTS {
            return self.query_slots_bitset::<STACK_BITSET_WORDS>(n, range, area, matches);
        }

        let mut slots: Vec<usize> = self
            .oversized
            .iter()
            .copied()
            .filter(|&slot| matches(self.types[slot]) && self.intersects(slot, area))
            .collect();
        if range.count() <= self.cells.len() as u64 {
            for cell in range.cells() {
                if let Some(members) = self.cells.get(&cell) {
                    slots.extend(
                        members
                            .iter()
                            .copied()
                            .filter(|&slot| matches(self.types[slot]) && self.intersects(slot, area)),
                    );
                }
            }
        } else {
            for (&cell, members) in &self.cells {
                if range.contains(cell) {
                    slots.extend(
                        members
                            .iter()
                            .copied()
                            .filter(|&slot| matches(self.types[slot]) && self.intersects(slot, area)),
                    );
                }
            }
        }
        if slots.len() > 1 {
            slots.sort_unstable();
            slots.dedup();
        }
        slots
    }
}

#[derive(Default)]
struct PlayerIndex {
    registry: Weak<PlayerRegistry>,
    slots: FxHashMap<i32, usize>,
    uuids: FxHashMap<Uuid, usize>,
    ranges: Vec<Option<CellRange>>,
    bounds: Vec<BoundingBox>,
    cells: FxHashMap<Cell, Vec<usize>>,
    oversized: Vec<usize>,
}

impl PlayerIndex {
    fn matches(&self, registry: &Arc<PlayerRegistry>) -> bool {
        self.registry.as_ptr() == Arc::as_ptr(registry)
    }

    fn rebuild(&mut self, registry: &Arc<PlayerRegistry>) {
        self.slots.clear();
        self.uuids.clear();
        self.ranges.clear();
        self.cells.clear();
        self.oversized.clear();
        self.bounds.clear();
        for (slot, player) in registry.iter().enumerate() {
            let entity = player.get_entity();
            self.slots.insert(entity.entity_id, slot);
            self.uuids.entry(player.gameprofile.id).or_insert(slot);
            let bounds = entity.bounding_box.load();
            self.bounds.push(bounds);
            let range = Index::entity_range(&bounds);
            self.ranges.push(range);
            self.insert(slot, range);
        }
        self.registry = Arc::downgrade(registry);
    }

    fn insert(&mut self, slot: usize, range: Option<CellRange>) {
        if let Some(range) = range {
            for cell in range.cells() {
                self.cells.entry(cell).or_default().push(slot);
            }
        } else {
            self.oversized.push(slot);
        }
    }

    fn update(&mut self, entity_id: i32, area: &BoundingBox) {
        let Some(&slot) = self.slots.get(&entity_id) else {
            return;
        };
        self.bounds[slot] = *area;
        let next = Index::entity_range(area);
        let previous = self.ranges[slot];
        if previous == next {
            return;
        }
        if let Some(previous) = previous {
            for cell in previous.cells() {
                if let std::collections::hash_map::Entry::Occupied(mut entry) =
                    self.cells.entry(cell)
                {
                    entry.get_mut().retain(|member| *member != slot);
                    if entry.get().is_empty() {
                        entry.remove();
                    }
                }
            }
        } else {
            self.oversized.retain(|member| *member != slot);
        }
        self.ranges[slot] = next;
        self.insert(slot, next);
    }

    fn intersects(&self, slot: usize, area: &BoundingBox) -> bool {
        area.intersects(&self.bounds[slot])
    }

    fn query_slots(&self, area: &BoundingBox) -> Vec<usize> {
        let n = self.bounds.len();
        if n == 0 {
            return Vec::new();
        }
        let Some(range) = CellRange::of(area) else {
            return (0..n)
                .filter(|&slot| self.intersects(slot, area))
                .collect();
        };
        if n <= STACK_BITSET_MAX_SLOTS {
            let words = n.div_ceil(64);
            let mut visited = [0u64; STACK_BITSET_WORDS];
            let mut matched = [0u64; STACK_BITSET_WORDS];
            let mut count = 0usize;
            let mut visit = |slot: usize| {
                let w = slot >> 6;
                let mask = 1u64 << (slot & 63);
                if (visited[w] & mask) != 0 {
                    return;
                }
                visited[w] |= mask;
                if self.intersects(slot, area) {
                    matched[w] |= mask;
                    count += 1;
                }
            };
            for &slot in &self.oversized {
                visit(slot);
            }
            if range.count() <= self.cells.len() as u64 {
                for cell in range.cells() {
                    if let Some(members) = self.cells.get(&cell) {
                        for &slot in members {
                            visit(slot);
                        }
                    }
                }
            } else {
                for (&cell, members) in &self.cells {
                    if range.contains(cell) {
                        for &slot in members {
                            visit(slot);
                        }
                    }
                }
            }
            if count == 0 {
                return Vec::new();
            }
            let mut out = Vec::with_capacity(count);
            for (w, &bits) in matched[..words].iter().enumerate() {
                let mut bits = bits;
                let base = w << 6;
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    out.push(base + tz);
                    bits &= bits - 1;
                }
            }
            return out;
        }
        let mut slots: Vec<usize> = self
            .oversized
            .iter()
            .copied()
            .filter(|&slot| self.intersects(slot, area))
            .collect();
        if range.count() <= self.cells.len() as u64 {
            for cell in range.cells() {
                if let Some(members) = self.cells.get(&cell) {
                    slots.extend(members.iter().copied().filter(|&slot| self.intersects(slot, area)));
                }
            }
        } else {
            for (&cell, members) in &self.cells {
                if range.contains(cell) {
                    slots.extend(members.iter().copied().filter(|&slot| self.intersects(slot, area)));
                }
            }
        }
        if slots.len() > 1 {
            slots.sort_unstable();
            slots.dedup();
        }
        slots
    }
}

/// Releases a reserved entity UUID when `World::add_entity_silent` finishes or unwinds.
pub struct PendingUuidGuard<'a> {
    pending_uuids: &'a Mutex<FxHashSet<Uuid>>,
    uuid: Uuid,
}

impl Drop for PendingUuidGuard<'_> {
    fn drop(&mut self) {
        self.pending_uuids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.uuid);
    }
}

/// Live broad phase for the world's non-player entity queries.
#[derive(Default)]
pub struct EntityIndex {
    inner: RwLock<Index>,
    players: RwLock<PlayerIndex>,
    pending_uuids: Mutex<FxHashSet<Uuid>>,
}

impl EntityIndex {
    /// Atomically reserves `uuid` if neither another pending registration nor `is_taken` owns it.
    pub fn try_claim_entity_uuid(
        &self,
        uuid: Uuid,
        is_taken: impl FnOnce() -> bool,
    ) -> Option<PendingUuidGuard<'_>> {
        let mut pending = self
            .pending_uuids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.contains(&uuid) || is_taken() {
            return None;
        }
        pending.insert(uuid);
        drop(pending);
        Some(PendingUuidGuard {
            pending_uuids: &self.pending_uuids,
            uuid,
        })
    }
    fn with_index<T>(&self, registry: &Arc<Registry>, query: impl FnOnce(&Index) -> T) -> T {
        let index = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if index.matches(registry) {
            return query(&index);
        }
        drop(index);
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !index.matches(registry) {
            index.rebuild(registry);
        }
        query(&index)
    }

    fn with_players<T>(
        &self,
        registry: &Arc<PlayerRegistry>,
        query: impl FnOnce(&PlayerIndex) -> T,
    ) -> T {
        let index = self
            .players
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if index.matches(registry) {
            return query(&index);
        }
        drop(index);
        let mut index = self
            .players
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !index.matches(registry) {
            index.rebuild(registry);
        }
        query(&index)
    }

    pub fn query(
        &self,
        registry: Arc<Registry>,
        area: BoundingBox,
    ) -> impl Iterator<Item = Arc<dyn EntityBase>> + use<> {
        self.query_types(registry, area, |_| true)
    }

    /// Like [`Self::query`], limited to entity types that pass `matches`.
    pub fn query_types<F: Fn(&'static EntityType) -> bool>(
        &self,
        registry: Arc<Registry>,
        area: BoundingBox,
        matches: F,
    ) -> impl Iterator<Item = Arc<dyn EntityBase>> + use<F> {
        let slots = self.with_index(&registry, |index| index.query_slots(&area, matches));
        slots.into_iter().map(move |slot| registry[slot].clone())
    }

    pub fn query_types_into<F: Fn(&'static EntityType) -> bool>(
        &self,
        registry: &Arc<Registry>,
        area: &BoundingBox,
        matches: F,
        out: &mut Vec<Arc<dyn EntityBase>>,
    ) {
        if registry.is_empty() {
            return;
        }
        self.with_index(registry, |index| {
            index.query_into(area, matches, registry, out);
        });
    }

    pub fn query_collidables_into(
        &self,
        registry: &Arc<Registry>,
        area: &BoundingBox,
        out: &mut Vec<Arc<dyn EntityBase>>,
    ) {
        if registry.is_empty() {
            return;
        }
        self.with_index(registry, |index| {
            if index.collidables.is_empty() {
                return;
            }
            for &slot in &index.collidables {
                if index.intersects(slot, area) {
                    out.push(registry[slot].clone());
                }
            }
        });
    }

    pub fn query_items_into(
        &self,
        registry: &Arc<Registry>,
        area: &BoundingBox,
        out: &mut Vec<Arc<dyn EntityBase>>,
    ) {
        if registry.is_empty() {
            return;
        }
        self.with_index(registry, |index| {
            if index.items.is_empty() {
                return;
            }
            if index.items.len() <= 64 {
                for &slot in &index.items {
                    if index.intersects(slot, area) {
                        out.push(registry[slot].clone());
                    }
                }
            } else {
                index.query_into(area, |t| t.id == EntityType::ITEM.id, registry, out);
            }
        });
    }

    pub fn for_each_entity_at_box(
        &self,
        registry: &Arc<Registry>,
        area: &BoundingBox,
        visit_entity: impl FnMut(&Arc<dyn EntityBase>),
    ) {
        if registry.is_empty() {
            return;
        }
        self.with_index(registry, |index| {
            index.for_each_entity(area, registry, visit_entity);
        });
    }

    pub fn query_players_as_entities_into(
        &self,
        registry: &Arc<PlayerRegistry>,
        area: &BoundingBox,
        out: &mut Vec<Arc<dyn EntityBase>>,
    ) {
        if registry.is_empty() {
            return;
        }
        let slots = self.with_players(registry, |index| index.query_slots(area));
        out.reserve(slots.len());
        for slot in slots {
            out.push(registry[slot].clone() as Arc<dyn EntityBase>);
        }
    }

    pub fn query_players(
        &self,
        registry: Arc<PlayerRegistry>,
        area: BoundingBox,
    ) -> impl Iterator<Item = Arc<Player>> + use<> {
        let slots = self.with_players(&registry, |index| index.query_slots(&area));
        slots.into_iter().map(move |slot| registry[slot].clone())
    }

    /// Mobs with game event listeners whose body overlaps `area`, in list order.
    pub fn listeners(
        &self,
        registry: Arc<Registry>,
        area: BoundingBox,
    ) -> impl Iterator<Item = Arc<dyn EntityBase>> + use<> {
        let slots: Vec<usize> = self.with_index(&registry, |index| {
            index
                .listeners
                .iter()
                .copied()
                .filter(|&slot| index.intersects(slot, &area))
                .collect()
        });
        slots.into_iter().map(move |slot| registry[slot].clone())
    }

    pub fn by_id(&self, registry: &Arc<Registry>, id: i32) -> Option<Arc<dyn EntityBase>> {
        let slot = self.with_index(registry, |index| index.slots.get(&id).copied())?;
        Some(registry[slot].clone())
    }

    /// The first entity with `uuid` in registry order, without a scan.
    pub fn by_uuid(&self, registry: &Arc<Registry>, uuid: Uuid) -> Option<Arc<dyn EntityBase>> {
        let slot = self.with_index(registry, |index| index.uuids.get(&uuid).copied())?;
        Some(registry[slot].clone())
    }

    pub fn player_by_id(&self, registry: &Arc<PlayerRegistry>, id: i32) -> Option<Arc<Player>> {
        let slot = self.with_players(registry, |index| index.slots.get(&id).copied())?;
        Some(registry[slot].clone())
    }

    pub fn player_by_uuid(
        &self,
        registry: &Arc<PlayerRegistry>,
        uuid: Uuid,
    ) -> Option<Arc<Player>> {
        let slot = self.with_players(registry, |index| index.uuids.get(&uuid).copied())?;
        Some(registry[slot].clone())
    }

    pub fn set_bounds(&self, entity_id: i32, bounds: &AtomicCell<BoundingBox>, area: BoundingBox) {
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        index.update(entity_id, &area);
        drop(index);
        bounds.store(area);
    }

    pub fn set_player_bounds(
        &self,
        entity_id: i32,
        bounds: &AtomicCell<BoundingBox>,
        area: BoundingBox,
    ) {
        let mut index = self
            .players
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        index.update(entity_id, &area);
        drop(index);
        bounds.store(area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{
        Entity, ai::test_support::world, interaction::InteractionEntity, passive::cow::CowEntity,
    };
    use pumpkin_data::entity::EntityType;
    use pumpkin_util::math::vector3::Vector3;

    fn ids(world: &super::super::World, area: &BoundingBox) -> Vec<i32> {
        world
            .get_entities_at_box(area)
            .iter()
            .map(|entity| entity.get_entity().entity_id)
            .collect()
    }

    #[tokio::test]
    async fn queries_follow_moves_resizes_and_registry_replacement()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let body = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(-4.7, 64.0, 0.0),
            &EntityType::COW,
        ));
        world.entities.store(Arc::new(vec![body.clone()]));
        let area = BoundingBox::new(
            Vector3::new(-4.2, 64.0, -0.1),
            Vector3::new(-4.1, 65.0, 0.1),
        );
        assert!(ids(&world, &area).is_empty());
        assert!(
            world
                .get_entity_by_uuid(body.get_entity().entity_uuid)
                .is_some()
        );
        // A bound change within the same grid cells still changes exact membership.
        body.get_entity().set_pos(Vector3::new(-4.6, 64.0, 0.0));
        assert_eq!(ids(&world, &area), [body.get_entity().entity_id]);
        body.get_entity().set_pos(Vector3::new(8.0, 64.0, 0.0));
        assert!(ids(&world, &area).is_empty());
        body.get_entity().bounding_box.store(BoundingBox::new(
            Vector3::new(-5.0, 64.0, -13.0),
            Vector3::new(21.0, 65.0, 13.0),
        ));
        assert_eq!(ids(&world, &area), [body.get_entity().entity_id]);
        body.get_entity()
            .set_pose(pumpkin_data::entity::EntityPose::Dying);
        assert!(ids(&world, &area).is_empty());
        let replacement = InteractionEntity::new(Entity::new(
            world.clone(),
            Vector3::new(-4.0, 64.0, 0.0),
            &EntityType::INTERACTION,
        ));
        world.entities.store(Arc::new(vec![replacement.clone()]));
        assert_eq!(ids(&world, &area), [replacement.entity.entity_id]);
        assert!(
            world
                .get_entity_by_id(body.get_entity().entity_id)
                .is_none()
        );
        assert!(
            world
                .get_entity_by_uuid(body.get_entity().entity_uuid)
                .is_none()
        );
        assert!(
            world
                .get_entity_by_uuid(replacement.entity.entity_uuid)
                .is_some()
        );
        world.entities.store(Arc::new(Vec::new()));
        let removed = Arc::downgrade(&replacement);
        assert!(ids(&world, &area).is_empty());
        drop(replacement);
        assert!(removed.upgrade().is_none());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn queries_keep_order_and_coverage_across_cells_and_oversized_bounds()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let near = InteractionEntity::new(Entity::new(
            world.clone(),
            Vector3::new(-0.1, 64.0, 0.0),
            &EntityType::INTERACTION,
        ));
        let wide = InteractionEntity::new(Entity::new(
            world.clone(),
            Vector3::new(100.0, 64.0, 0.0),
            &EntityType::INTERACTION,
        ));
        wide.set_width(220.0);
        world
            .entities
            .store(Arc::new(vec![wide.clone(), near.clone()]));
        let area = BoundingBox::new(Vector3::new(-1.0, 63.0, -1.0), Vector3::new(1.0, 66.0, 1.0));
        assert_eq!(
            ids(&world, &area),
            [wide.entity.entity_id, near.entity.entity_id]
        );
        let huge = BoundingBox::new(
            Vector3::new(-1e20, -1e20, -1e20),
            Vector3::new(1e20, 1e20, 1e20),
        );
        assert_eq!(
            ids(&world, &huge),
            [wide.entity.entity_id, near.entity.entity_id]
        );
        // Registry order can change independently of bounds, including island spawn ordering.
        world
            .entities
            .store(Arc::new(vec![near.clone(), wide.clone()]));
        assert_eq!(
            ids(&world, &area),
            [near.entity.entity_id, wide.entity.entity_id]
        );
        wide.set_width(1.0);
        assert_eq!(ids(&world, &area), [near.entity.entity_id]);
        let mut found = Vec::new();
        world.extend_entities_in_box_where(&mut found, usize::MAX, area, |_| true);
        assert_eq!(
            found
                .iter()
                .map(|entity| entity.get_entity().entity_id)
                .collect::<Vec<_>>(),
            [near.entity.entity_id]
        );
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn transferred_bounds_update_the_destination_index()
    -> Result<(), Box<dyn std::error::Error>> {
        let source_folder = tempfile::tempdir()?;
        let destination_folder = tempfile::tempdir()?;
        let source = world(&source_folder);
        let destination = world(&destination_folder);
        let body = CowEntity::new(Entity::new(
            source.clone(),
            Vector3::new(1.0, 64.0, 0.0),
            &EntityType::COW,
        ));
        let area = BoundingBox::new(Vector3::new(0.0, 63.0, -1.0), Vector3::new(2.0, 66.0, 1.0));
        source.entities.store(Arc::new(vec![body.clone()]));
        assert_eq!(ids(&source, &area), [body.get_entity().entity_id]);
        source.entities.store(Arc::new(Vec::new()));
        body.get_entity().set_world(destination.clone());
        destination.entities.store(Arc::new(vec![body.clone()]));
        assert_eq!(ids(&destination, &area), [body.get_entity().entity_id]);
        body.get_entity().set_pos(Vector3::new(20.0, 64.0, 0.0));
        assert!(ids(&source, &area).is_empty());
        assert!(ids(&destination, &area).is_empty());
        assert_eq!(
            ids(&destination, &area.expand(20.0, 0.0, 0.0)),
            [body.get_entity().entity_id]
        );
        source.level.shutdown().await;
        destination.level.shutdown().await;
        Ok(())
    }
}
