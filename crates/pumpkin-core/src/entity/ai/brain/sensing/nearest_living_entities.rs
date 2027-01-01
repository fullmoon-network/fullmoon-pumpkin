use std::sync::Arc;

use pumpkin_data::attributes::Attributes;

use super::super::BrainTick;
use super::super::memory::{MemoryModuleId, NearestVisibleLivingEntities, types};
use super::{Sensor, is_living_alive};
use crate::entity::EntityBase;

const REQUIRES: [MemoryModuleId; 2] = [
    types::NEAREST_LIVING_ENTITIES.id(),
    types::NEAREST_VISIBLE_LIVING_ENTITIES.id(),
];

pub struct NearestLivingEntitySensor;

impl Sensor for NearestLivingEntitySensor {
    fn requires(&self) -> &'static [MemoryModuleId] {
        &REQUIRES
    }

    fn do_tick(&mut self, tick: &mut BrainTick<'_>) {
        let living = &tick.mob.get_mob_entity().living_entity;
        let body = &living.entity;
        let follow_range = living.get_attribute_value(&Attributes::FOLLOW_RANGE);
        let search = body
            .bounding_box
            .load()
            .expand(follow_range, follow_range, follow_range);
        let position = body.pos.load();
        let self_id = body.entity_id;
        let mut keyed: Vec<(f64, Arc<dyn EntityBase>)> = Vec::new();
        tick.world.for_each_all_at_box(&search, |entity| {
            let e = entity.get_entity();
            if e.entity_id != self_id && is_living_alive(entity.as_ref()) {
                let dist_sq = position.squared_distance_to_vec(&e.pos.load());
                keyed.push((dist_sq, Arc::clone(entity)));
            }
        });
        keyed.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        let nearby: Arc<[Arc<dyn EntityBase>]> =
            keyed.into_iter().map(|(_, entity)| entity).collect();
        tick.state
            .set(types::NEAREST_LIVING_ENTITIES, Arc::clone(&nearby));
        tick.state.set(
            types::NEAREST_VISIBLE_LIVING_ENTITIES,
            NearestVisibleLivingEntities::from_shared(nearby),
        );
    }
}
