use super::{item_stack_request, map_bedrock_slot_to_screen_handler, record_update};
use crate::entity::player::Player;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_inventory::{player::player_inventory::PlayerInventory, screen_handler::ScreenHandler};
use pumpkin_protocol::bedrock::{
    network_item::{ContainerName, FullContainerName, NetworkItemDescriptor},
    server::inventory_transaction::{
        InventoryAction, InventoryActionSource, WINDOW_ID_ARMOUR, WINDOW_ID_INVENTORY,
        WINDOW_ID_OFF_HAND,
    },
};
use pumpkin_util::GameMode;

pub(super) struct NormalChanges {
    pub(super) updates: Vec<item_stack_request::SlotUpdate>,
    pub(super) drops: Vec<ItemStack>,
    pub(super) equipment: Vec<(usize, ItemStack)>,
}

struct NormalSlot {
    screen_slot: usize,
    container: FullContainerName,
    slot_id: u8,
}

fn descriptor_has_same_item(left: &NetworkItemDescriptor, right: &NetworkItemDescriptor) -> bool {
    left.id == right.id
        && left.aux_value == right.aux_value
        && left.block_runtime_id == right.block_runtime_id
        && left.nbt_data == right.nbt_data
        && left.place_on_blocks == right.place_on_blocks
        && left.destroy_blocks == right.destroy_blocks
        && left.shield_blocking_tick == right.shield_blocking_tick
}

fn descriptor_matches(stack: &ItemStack, descriptor: &NetworkItemDescriptor) -> bool {
    let expected = NetworkItemDescriptor::from(stack);
    let stack_id = if stack.is_empty() { 0 } else { stack.uid.get() };
    descriptor.net_id.is_none_or(|id| id.0 == stack_id)
        && expected.stack_size == descriptor.stack_size
        && descriptor_has_same_item(&expected, descriptor)
}

fn normal_slot(handler: &dyn ScreenHandler, action: &InventoryAction) -> Option<NormalSlot> {
    let window_id = action.window_id?;
    let slot_id = u8::try_from(action.inventory_slot).ok()?;
    let container_name = match window_id {
        WINDOW_ID_INVENTORY => ContainerName::Inventory,
        WINDOW_ID_ARMOUR => ContainerName::Armor,
        WINDOW_ID_OFF_HAND => ContainerName::Offhand,
        id if handler.window_type().is_some() && id == i32::from(handler.sync_id()) => {
            let container_slots = handler
                .get_behaviour()
                .slots
                .len()
                .checked_sub(PlayerInventory::MAIN_SIZE)?;
            return (usize::from(slot_id) < container_slots).then_some(NormalSlot {
                screen_slot: usize::from(slot_id),
                container: FullContainerName {
                    container_name: ContainerName::LevelEntity,
                    dynamic_id: None,
                },
                slot_id,
            });
        }
        _ => return None,
    };
    let screen_slot =
        item_stack_request::map_bedrock_container_slot(handler, container_name, slot_id)?;
    (screen_slot < handler.get_behaviour().slots.len()).then_some(NormalSlot {
        screen_slot,
        container: FullContainerName {
            container_name,
            dynamic_id: None,
        },
        slot_id,
    })
}

// Each output is derived from an authoritative input group, never from client NBT.
fn plan_normal_changes(
    inputs: &[ItemStack],
    outputs: &[&NetworkItemDescriptor],
) -> Option<Vec<ItemStack>> {
    let mut groups: Vec<(ItemStack, u32)> = Vec::new();
    for stack in inputs.iter().filter(|stack| !stack.is_empty()) {
        if let Some((_, count)) = groups
            .iter_mut()
            .find(|(other, _)| other.are_items_and_components_equal(stack))
        {
            *count += u32::from(stack.item_count);
        } else {
            groups.push((stack.clone(), u32::from(stack.item_count)));
        }
    }
    let mut planned = Vec::with_capacity(outputs.len());
    for (old, descriptor) in inputs.iter().zip(outputs) {
        if descriptor.id.0 == 0 || descriptor.stack_size == 0 {
            if descriptor.stack_size != 0
                || !descriptor_has_same_item(&NetworkItemDescriptor::default(), descriptor)
            {
                return None;
            }
            planned.push(ItemStack::EMPTY.clone());
            continue;
        }
        let count = u8::try_from(descriptor.stack_size).ok()?;
        let current_group = groups.iter().position(|(stack, _)| {
            !old.is_empty()
                && old.are_items_and_components_equal(stack)
                && descriptor_has_same_item(&NetworkItemDescriptor::from(old), descriptor)
        });
        let group = if let Some(index) = current_group {
            index
        } else {
            let mut candidates = groups.iter().enumerate().filter(|(_, (stack, remaining))| {
                *remaining > 0
                    && descriptor_has_same_item(&NetworkItemDescriptor::from(stack), descriptor)
            });
            let (index, _) = candidates.next()?;
            // Wire-identical but component-distinct stacks cannot be merged or guessed.
            if candidates.next().is_some() {
                return None;
            }
            index
        };
        let (stack, remaining) = &mut groups[group];
        if count > stack.get_max_stack_size() || u32::from(count) > *remaining {
            return None;
        }
        *remaining -= u32::from(count);
        let next = if old.are_items_and_components_equal(stack) {
            let mut next = old.clone();
            next.item_count = count;
            next
        } else {
            stack.copy_with_count(count)
        };
        planned.push(next);
    }
    groups
        .iter()
        .all(|(_, count)| *count == 0)
        .then_some(planned)
}

pub(super) fn apply_normal_actions(
    handler: &dyn ScreenHandler,
    player: &Player,
    actions: &[InventoryAction],
) -> Option<NormalChanges> {
    if player.gamemode.load() == GameMode::Spectator {
        return None;
    }
    let mut targets = Vec::with_capacity(actions.len());
    let mut inputs = Vec::with_capacity(actions.len());
    let mut outputs = Vec::with_capacity(actions.len());
    for action in actions {
        let target = match InventoryActionSource::from(action.source_type) {
            InventoryActionSource::Container => Some(normal_slot(handler, action)?),
            InventoryActionSource::World if action.window_id.is_none() => None,
            _ => return None,
        };
        let old = if let Some(target) = &target {
            if targets
                .iter()
                .flatten()
                .any(|prior: &NormalSlot| prior.screen_slot == target.screen_slot)
            {
                return None;
            }
            let slot = &handler.get_behaviour().slots[target.screen_slot];
            let old = slot.get_cloned_stack();
            if !slot.can_take_items(player) || (!old.is_empty() && !slot.can_insert(&old)) {
                return None;
            }
            old
        } else {
            ItemStack::EMPTY.clone()
        };
        if !descriptor_matches(&old, &action.old_item) {
            return None;
        }
        inputs.push(old);
        outputs.push(&action.new_item);
        targets.push(target);
    }
    let planned = plan_normal_changes(&inputs, &outputs)?;
    for (target, stack) in targets.iter().zip(&planned) {
        if let Some(target) = target {
            let slot = &handler.get_behaviour().slots[target.screen_slot];
            if !stack.is_empty()
                && (!slot.can_insert(stack)
                    || stack.item_count > slot.get_max_item_count_for_stack(stack))
            {
                return None;
            }
        }
    }
    let mut updates = Vec::new();
    let mut drops = Vec::new();
    let mut equipment = Vec::new();
    for ((target, stack), action) in targets.into_iter().zip(planned).zip(actions) {
        if let Some(target) = target {
            if let Some(screen_slot) = action
                .window_id
                .and_then(|id| map_bedrock_slot_to_screen_handler(id, action.inventory_slot))
            {
                equipment.push((screen_slot, stack.clone()));
            }
            handler.get_behaviour().slots[target.screen_slot].set_stack(stack.clone());
            record_update(&mut updates, target.container, target.slot_id, &stack);
        } else if !stack.is_empty() {
            drops.push(stack);
        }
    }
    Some(NormalChanges {
        updates,
        drops,
        equipment,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::{
        data_component::DataComponent,
        data_component_impl::{DataComponentImpl, UnbreakableImpl},
        item::Item,
    };

    #[test]
    fn normal_changes_conserve_counts_and_validate_the_wire_snapshot() {
        let inputs = [
            ItemStack::new(5, &Item::STONE),
            ItemStack::new(3, &Item::STONE),
        ];
        let mut outputs = inputs.each_ref().map(NetworkItemDescriptor::from);
        assert!(descriptor_matches(&inputs[1], &outputs[1]));
        outputs[1].net_id = Some(pumpkin_protocol::codec::var_int::VarInt(
            inputs[1].uid.get(),
        ));
        assert!(descriptor_matches(&inputs[1], &outputs[1]));
        outputs[1].net_id = Some(pumpkin_protocol::codec::var_int::VarInt(
            inputs[1].uid.get() + 1,
        ));
        assert!(!descriptor_matches(&inputs[1], &outputs[1]));
        outputs[1].net_id = None;
        outputs[0].stack_size = 4;
        outputs[1].stack_size = 4;
        let planned = plan_normal_changes(&inputs, &outputs.each_ref()).expect("conserving move");
        assert_eq!([planned[0].item_count, planned[1].item_count], [4, 4]);
        assert!(!descriptor_matches(&inputs[1], &outputs[1]));
        outputs[0].stack_size = 64;
        assert!(plan_normal_changes(&inputs, &outputs.each_ref()).is_none());
        outputs[0].stack_size = 256;
        assert!(plan_normal_changes(&inputs, &outputs.each_ref()).is_none());
        assert_eq!([inputs[0].item_count, inputs[1].item_count], [5, 3]);
    }

    #[test]
    fn normal_move_keeps_components_and_rejects_an_ambiguous_merge() {
        let mut custom = ItemStack::new(1, &Item::STONE);
        custom
            .patch
            .push((DataComponent::Unbreakable, Some(UnbreakableImpl.to_dyn())));
        let inputs = [custom.clone(), ItemStack::EMPTY.clone()];
        let outputs = [
            NetworkItemDescriptor::default(),
            NetworkItemDescriptor::from(&custom),
        ];
        let planned = plan_normal_changes(&inputs, &outputs.each_ref()).expect("component move");
        assert!(planned[0].is_empty());
        assert!(planned[1].are_equal(&custom));
        let inputs = [
            custom.clone(),
            ItemStack::new(1, &Item::STONE),
            ItemStack::EMPTY.clone(),
        ];
        let mut merged = NetworkItemDescriptor::from(&custom);
        merged.stack_size = 2;
        let outputs = [
            NetworkItemDescriptor::default(),
            NetworkItemDescriptor::default(),
            merged,
        ];
        assert!(plan_normal_changes(&inputs, &outputs.each_ref()).is_none());
    }
}
