use pumpkin_data::{
    BlockState,
    tag::{self, Taggable},
};
use pumpkin_util::math::{
    boundingbox::BoundingBox, position::BlockPos, vector2::Vector2, vector3::Vector3,
};
use pumpkin_world::chunk::palette::BlockPalette;

use crate::{
    entity::ai::pathfinder::{
        node::{Coordinate, PathComputationType, PathType},
        path_type_cache::PathTypeCache,
    },
    world::World,
};

use rustc_hash::FxHashMap;
use std::sync::Arc;

pub struct PathfindingContext {
    path_type_cache: Option<PathTypeCache>,
    mob_position: Vector3<i32>,
    world: Arc<World>,
    collision_cache: FxHashMap<[u64; 6], bool>,
}

impl PathfindingContext {
    #[must_use]
    pub fn new(mob_position: Vector3<i32>, world: Arc<World>) -> Self {
        Self {
            path_type_cache: Some(PathTypeCache::new()),
            mob_position,
            world,
            collision_cache: FxHashMap::default(),
        }
    }

    #[must_use]
    pub fn with_cache(mob_position: Vector3<i32>, world: Arc<World>, cache: PathTypeCache) -> Self {
        Self {
            path_type_cache: Some(cache),
            mob_position,
            world,
            collision_cache: FxHashMap::default(),
        }
    }

    #[must_use]
    pub const fn mob_position(&self) -> Vector3<i32> {
        self.mob_position
    }

    #[must_use]
    pub const fn world(&self) -> &Arc<World> {
        &self.world
    }

    #[must_use]
    pub fn min_y(&self) -> i32 {
        self.world.get_bottom_y()
    }

    #[must_use]
    pub fn sea_level(&self) -> i32 {
        self.world.sea_level
    }

    #[inline]
    pub fn get_path_type_from_state(&mut self, pos: Vector3<i32>) -> PathType {
        if let Some(ref cache) = self.path_type_cache
            && let Some(pt) = cache.get(pos)
        {
            return pt;
        }

        let pt = self.compute_path_type_from_state(pos);

        if let Some(ref mut cache) = self.path_type_cache {
            cache.insert(pos, pt);
        }

        pt
    }

    #[inline]
    #[must_use]
    pub fn compute_path_type_from_state(&self, pos: Vector3<i32>) -> PathType {
        let state_id = self.world.get_block_state_id(&pos.as_blockpos());
        self.world.block_registry.get_path_type_for_state(state_id)
    }

    #[inline]
    fn resolve_below_type(below_type: PathType) -> Option<PathType> {
        match below_type {
            PathType::Open | PathType::Water | PathType::Lava | PathType::Walkable => {
                Some(PathType::Open)
            }
            PathType::DamageFire => Some(PathType::DamageFire),
            PathType::DamageOther => Some(PathType::DamageOther),
            PathType::StickyHoney => Some(PathType::StickyHoney),
            PathType::PowderSnow => Some(PathType::DangerPowderSnow),
            PathType::DamageCautious => Some(PathType::DamageCautious),
            PathType::Trapdoor => Some(PathType::DangerTrapdoor),
            _ => None,
        }
    }

    #[inline]
    fn scan_chunk_neighbors(
        sections: &[BlockPalette],
        chunk_min_y: i32,
        min_y: i32,
        top_y: i32,
        pos_y: i32,
        nx_min: usize,
        nx_max: usize,
        nz_min: usize,
        nz_max: usize,
        skip_center: Option<(usize, usize)>,
        block_registry: &crate::block::registry::BlockRegistry,
    ) -> Option<PathType> {
        for dy in -1..=1i32 {
            let y = pos_y + dy;
            if y < min_y || y > top_y {
                continue;
            }
            let rel_y = y - chunk_min_y;
            if rel_y < 0 {
                continue;
            }
            let rel_y = rel_y as usize;
            let Some(section) = sections.get(rel_y >> 4) else {
                continue;
            };
            match section {
                BlockPalette::Homogeneous(state_id) => {
                    if let Some(danger) =
                        Self::danger_from_neighbor(block_registry.get_path_type_for_state(*state_id))
                    {
                        return Some(danger);
                    }
                }
                BlockPalette::Heterogeneous(_) => {
                    let in_y = rel_y & 15;
                    for nx in nx_min..=nx_max {
                        for nz in nz_min..=nz_max {
                            if skip_center == Some((nx, nz)) {
                                continue;
                            }
                            let state_id = section.get(nx, in_y, nz);
                            if let Some(danger) = Self::danger_from_neighbor(
                                block_registry.get_path_type_for_state(state_id),
                            ) {
                                return Some(danger);
                            }
                        }
                    }
                }
            }
        }
        None
    }

    #[inline]
    fn read_state_from_sections(
        sections: &[BlockPalette],
        chunk_min_y: i32,
        min_y: i32,
        top_y: i32,
        rel_x: usize,
        y: i32,
        rel_z: usize,
    ) -> pumpkin_data::block_state::BlockStateId {
        if y < min_y || y > top_y {
            return pumpkin_data::Block::AIR.default_state.id;
        }
        let rel_y = y - chunk_min_y;
        if rel_y < 0 {
            return pumpkin_data::Block::AIR.default_state.id;
        }
        let rel_y = rel_y as usize;
        sections
            .get(rel_y >> 4)
            .map_or(pumpkin_data::Block::AIR.default_state.id, |section| {
                section.get(rel_x, rel_y & 15, rel_z)
            })
    }

    pub fn get_land_node_type(&mut self, pos: Vector3<i32>) -> PathType {
        let min_y = self.min_y();
        let cached_raw = self.path_type_cache.as_ref().and_then(|c| c.get(pos));
        if let Some(raw_type) = cached_raw {
            if raw_type != PathType::Open || pos.y <= min_y {
                return raw_type;
            }
            let below_pos = Vector3::new(pos.x, pos.y - 1, pos.z);
            if let Some(below_type) = self.path_type_cache.as_ref().and_then(|c| c.get(below_pos)) {
                return Self::resolve_below_type(below_type)
                    .unwrap_or_else(|| self.get_node_type_from_neighbors(pos, PathType::Walkable));
            }
        }

        if World::is_valid_horizontally(pos.as_blockpos()) {
            let chunk_coord = Vector2::new(pos.x >> 4, pos.z >> 4);
            let rel_x = (pos.x & 15) as usize;
            let rel_z = (pos.z & 15) as usize;
            let top_y = self.world.get_top_y();
            let block_registry = &self.world.block_registry;
            let is_interior = (1..=14).contains(&rel_x) && (1..=14).contains(&rel_z);

            let chunk_result = self.world.level.read_chunk_sync(&chunk_coord, |chunk| {
                chunk.section.with_block_sections(|sections, chunk_min_y| {
                    let raw_type = cached_raw.unwrap_or_else(|| {
                        let st = Self::read_state_from_sections(
                            sections, chunk_min_y, min_y, top_y, rel_x, pos.y, rel_z,
                        );
                        block_registry.get_path_type_for_state(st)
                    });

                    if raw_type != PathType::Open || pos.y <= min_y {
                        return (raw_type, None, Some(raw_type));
                    }

                    let below_st = Self::read_state_from_sections(
                        sections, chunk_min_y, min_y, top_y, rel_x, pos.y - 1, rel_z,
                    );
                    let below_type = block_registry.get_path_type_for_state(below_st);

                    if let Some(resolved) = Self::resolve_below_type(below_type) {
                        return (raw_type, Some(below_type), Some(resolved));
                    }

                    let nx_min = rel_x.saturating_sub(1);
                    let nx_max = (rel_x + 1).min(15);
                    let nz_min = rel_z.saturating_sub(1);
                    let nz_max = (rel_z + 1).min(15);
                    if let Some(danger) = Self::scan_chunk_neighbors(
                        sections, chunk_min_y, min_y, top_y, pos.y,
                        nx_min, nx_max, nz_min, nz_max, Some((rel_x, rel_z)), block_registry,
                    ) {
                        return (raw_type, Some(below_type), Some(danger));
                    }

                    if is_interior {
                        (raw_type, Some(below_type), Some(PathType::Walkable))
                    } else {
                        (raw_type, Some(below_type), None)
                    }
                })
            });

            if let Some((raw_type, below_opt, resolved_opt)) = chunk_result {
                if let Some(ref mut cache) = self.path_type_cache {
                    if cached_raw.is_none() {
                        cache.insert(pos, raw_type);
                    }
                    if let Some(below_type) = below_opt {
                        cache.insert(Vector3::new(pos.x, pos.y - 1, pos.z), below_type);
                    }
                }
                if let Some(resolved) = resolved_opt {
                    return resolved;
                }
                return self.scan_adjacent_border_chunks(pos, chunk_coord, PathType::Walkable);
            }
        }

        let raw_type = self.get_path_type_from_state(pos);
        if raw_type == PathType::Open && pos.y > min_y {
            let below_type = self.get_path_type_from_state(Vector3::new(pos.x, pos.y - 1, pos.z));
            return Self::resolve_below_type(below_type)
                .unwrap_or_else(|| self.get_node_type_from_neighbors(pos, PathType::Walkable));
        }

        raw_type
    }

    const NEIGHBOR_DANGER_MASK: u32 = (1u32 << (PathType::DamageOther as u8))
        | (1u32 << (PathType::DamageFire as u8))
        | (1u32 << (PathType::Lava as u8))
        | (1u32 << (PathType::Water as u8))
        | (1u32 << (PathType::DamageCautious as u8));

    #[inline]
    fn danger_from_neighbor(neighbor_type: PathType) -> Option<PathType> {
        if (Self::NEIGHBOR_DANGER_MASK & (1u32 << (neighbor_type as u8))) == 0 {
            return None;
        }
        match neighbor_type {
            PathType::DamageOther => Some(PathType::DangerOther),
            PathType::DamageFire | PathType::Lava => Some(PathType::DangerFire),
            PathType::Water => Some(PathType::WaterBorder),
            PathType::DamageCautious => Some(PathType::DamageCautious),
            _ => None,
        }
    }

    fn scan_adjacent_border_chunks(
        &self,
        pos: Vector3<i32>,
        skip_chunk: Vector2<i32>,
        fallback: PathType,
    ) -> PathType {
        let min_cx = (pos.x - 1) >> 4;
        let max_cx = (pos.x + 1) >> 4;
        let min_cz = (pos.z - 1) >> 4;
        let max_cz = (pos.z + 1) >> 4;
        let min_y = self.world.get_bottom_y();
        let top_y = self.world.get_top_y();
        let block_registry = &self.world.block_registry;

        for cx in min_cx..=max_cx {
            let chunk_x0 = cx << 4;
            let nx_min = ((pos.x - 1).max(chunk_x0) - chunk_x0) as usize;
            let nx_max = ((pos.x + 1).min(chunk_x0 + 15) - chunk_x0) as usize;
            for cz in min_cz..=max_cz {
                let cc = Vector2::new(cx, cz);
                if cc == skip_chunk {
                    continue;
                }
                let chunk_z0 = cz << 4;
                let nz_min = ((pos.z - 1).max(chunk_z0) - chunk_z0) as usize;
                let nz_max = ((pos.z + 1).min(chunk_z0 + 15) - chunk_z0) as usize;
                if let Some(Some(danger)) = self.world.level.read_chunk_sync(&cc, |chunk| {
                    chunk.section.with_block_sections(|sections, chunk_min_y| {
                        Self::scan_chunk_neighbors(
                            sections, chunk_min_y, min_y, top_y, pos.y,
                            nx_min, nx_max, nz_min, nz_max, None, block_registry,
                        )
                    })
                }) {
                    return danger;
                }
            }
        }
        fallback
    }

    pub fn get_node_type_from_neighbors(
        &mut self,
        pos: Vector3<i32>,
        fallback: PathType,
    ) -> PathType {
        if World::is_valid_horizontally(pos.as_blockpos()) {
            let rel_x = (pos.x & 15) as usize;
            let rel_z = (pos.z & 15) as usize;
            let chunk_coord = Vector2::new(pos.x >> 4, pos.z >> 4);
            let min_y = self.world.get_bottom_y();
            let top_y = self.world.get_top_y();
            let block_registry = &self.world.block_registry;

            let nx_min = rel_x.saturating_sub(1);
            let nx_max = (rel_x + 1).min(15);
            let nz_min = rel_z.saturating_sub(1);
            let nz_max = (rel_z + 1).min(15);

            if let Some(Some(danger)) = self.world.level.read_chunk_sync(&chunk_coord, |chunk| {
                chunk.section.with_block_sections(|sections, chunk_min_y| {
                    Self::scan_chunk_neighbors(
                        sections, chunk_min_y, min_y, top_y, pos.y,
                        nx_min, nx_max, nz_min, nz_max, Some((rel_x, rel_z)), block_registry,
                    )
                })
            }) {
                return danger;
            }

            if (1..=14).contains(&rel_x) && (1..=14).contains(&rel_z) {
                return fallback;
            }

            return self.scan_adjacent_border_chunks(pos, chunk_coord, fallback);
        }

        for dy in -1..=1i32 {
            for dx in -1..=1i32 {
                for dz in -1..=1i32 {
                    if dx == 0 && dz == 0 {
                        continue;
                    }
                    let neighbor_type = self.get_path_type_from_state(Vector3::new(
                        pos.x + dx, pos.y + dy, pos.z + dz,
                    ));
                    if let Some(danger) = Self::danger_from_neighbor(neighbor_type) {
                        return danger;
                    }
                }
            }
        }

        fallback
    }

    #[must_use]
    pub fn get_floor_level(&self, pos: &BlockPos) -> f64 {
        let target = pos.down();
        let state = self.world.get_block_state(&target);
        let max_y = state
            .get_block_collision_shapes_at(&target)
            .map(|s| s.max.y)
            .fold(0.0f64, f64::max);
        f64::from(target.0.y) + max_y
    }

    pub fn has_collision(&mut self, bb: &BoundingBox) -> bool {
        let key = [
            bb.min.x.to_bits(),
            bb.min.y.to_bits(),
            bb.min.z.to_bits(),
            bb.max.x.to_bits(),
            bb.max.y.to_bits(),
            bb.max.z.to_bits(),
        ];

        if let Some(&cached) = self.collision_cache.get(&key) {
            return cached;
        }

        // Expand min Y downward so 1.5-block colliders (fences, walls) below min.y are tested.
        let min = BlockPos::floored_v(bb.min.add_raw(0.0, -0.50001, 0.0));
        let max = bb.max_block_pos();
        let mut collided = false;

        for pos in BlockPos::iterate(min, max) {
            let state = self.world.get_block_state(&pos);
            if state.is_air() {
                continue;
            }
            for shape in state.get_block_collision_shapes_at(&pos) {
                let world_shape = shape.at_pos(pos);
                if world_shape.intersects(bb) {
                    collided = true;
                    break;
                }
            }
            if collided {
                break;
            }
        }

        self.collision_cache.insert(key, collided);
        collided
    }

    #[must_use]
    pub fn is_water(&self, pos: &BlockPos) -> bool {
        self.world
            .get_fluid(pos)
            .has_tag(&tag::Fluid::MINECRAFT_WATER)
    }

    #[must_use]
    pub fn is_air(&self, pos: &BlockPos) -> bool {
        self.world.get_block_state(pos).is_air()
    }

    #[must_use]
    pub fn get_block_state(&self, pos: &BlockPos) -> &'static BlockState {
        self.world.get_block_state(pos)
    }

    #[must_use]
    pub fn is_pathfindable(&self, pos: &BlockPos, computation_type: PathComputationType) -> bool {
        let (block, state) = self.world.get_block_and_state(pos);
        self.world
            .block_registry
            .is_pathfindable(block, state, computation_type)
    }

    pub fn clear_caches(&mut self) {
        if let Some(ref mut cache) = self.path_type_cache {
            cache.clear();
        }
        self.collision_cache.clear();
    }
}
