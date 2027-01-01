use super::normal_inventory::apply_normal_actions;
#[allow(clippy::wildcard_imports)]
use super::*;
use crate::item::registry::should_try_block_placement;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_protocol::bedrock::server::inventory_transaction::HandSlot;

impl BedrockClient {
    fn correct_rejected_food_use(&self, player: &Player) {
        // Holding use can repeat rejected transactions. Limit prediction corrections
        // to every 20 ticks, without indefinitely trusting a previously sent snapshot.
        const CORRECTION_INTERVAL_TICKS: i32 = 20;
        let tick = player.tick_counter.load(Ordering::Relaxed);
        let recently_corrected = self.last_food_rejection_tick.load().is_some_and(|last| {
            tick >= last && tick.saturating_sub(last) < CORRECTION_INTERVAL_TICKS
        });
        let has_active_use = player
            .living_entity
            .item_in_use
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        if recently_corrected && !has_active_use {
            return;
        }
        if player.has_client_loaded() {
            self.last_food_rejection_tick.store(Some(tick));
        }
        player.living_entity.clear_active_hand();
        player.send_health();
    }

    #[allow(clippy::too_many_lines, clippy::collapsible_if, clippy::unreachable)]
    pub fn handle_inventory_action(&self, player: &Arc<Player>, packet: SInventoryTransaction) {
        tracing::debug!("handle_inventory_action: packet={:?}", packet);
        let mut updates = Vec::new();
        let current_screen_handler = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let result = match &packet.transaction_data {
            TransactionData::Normal(_) => {
                let mut screen_handler = current_screen_handler
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(changes) =
                    apply_normal_actions(&*screen_handler, player.as_ref(), &packet.actions)
                {
                    updates = changes.updates;
                    screen_handler.send_content_updates();
                    drop(screen_handler);
                    for (slot, stack) in changes.equipment {
                        player.sync_screen_slot_equipment(slot, &stack);
                    }
                    player.update_bedrock_shield_sneaking();
                    for stack in changes.drops {
                        player.drop_item(stack);
                    }
                    0
                } else {
                    screen_handler.sync_state();
                    1
                }
            }
            TransactionData::Mismatch(_) => {
                current_screen_handler
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .sync_state();
                1
            }
            _ => {
                // Item-use actions are predictions. The use handlers below own consumption.
                if !packet.actions.is_empty() || !packet.legacy_set_item_slots.is_empty() {
                    current_screen_handler
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .sync_state();
                }
                0
            }
        };
        let inventory_updated = matches!(packet.transaction_data, TransactionData::Normal(_))
            && result == 0
            && !updates.is_empty();

        if inventory_updated {
            let slots = player
                .inventory()
                .main_inventory
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .map(NetworkItemStackDescriptor::from)
                .collect();
            self.try_enqueue_client_packet(&CInventoryContent {
                container_id: VarUInt(0),
                slots,
                full_container_name: FullContainerName {
                    container_name: ContainerName::Inventory,
                    dynamic_id: None,
                },
                storage_item: NetworkItemStackDescriptor::default(),
            });
        }

        match packet.transaction_data {
            TransactionData::Normal(_data) => {
                // The complete transaction was validated before applying any slots.
            }
            TransactionData::Mismatch(_data) => {
                // Mismatch requests only resynchronize authoritative state.
            }
            TransactionData::UseItem(data) => {
                let face = match data.block_face {
                    0 => BlockDirection::Down,
                    2 => BlockDirection::North,
                    3 => BlockDirection::South,
                    4 => BlockDirection::West,
                    5 => BlockDirection::East,
                    _ => BlockDirection::Up,
                };
                let world = player.world();
                let block = world.get_block(&data.block_position);
                let Some(server) = world.server.upgrade() else {
                    return;
                };

                if player.gamemode.load() == GameMode::Spectator {
                    if let Some(factory) = server.block_registry.get_screen_handler_factory(
                        block,
                        player,
                        &data.block_position,
                        &server,
                        &world,
                    ) {
                        player.open_handled_screen(factory.as_ref(), Some(data.block_position));
                    }
                    return;
                }

                if data.action_type.0 == 0 {
                    let hand = match data.hand {
                        HandSlot::Mainhand => Hand::Right,
                        HandSlot::Offhand => Hand::Left,
                    };
                    let equipment_slot = if matches!(hand, Hand::Right) {
                        EquipmentSlot::MAIN_HAND
                    } else {
                        EquipmentSlot::OFF_HAND
                    };
                    let inventory = player.inventory();
                    let slot_index = if matches!(hand, Hand::Right) {
                        inventory.get_selected_slot() as usize
                    } else {
                        PlayerInventory::OFF_HAND_SLOT
                    };
                    let mut held_item = inventory.get_stack_in_hand(hand);

                    let before_use = held_item.clone();
                    let result = server.block_registry.use_with_item(
                        block,
                        player,
                        &data.block_position,
                        &BlockHitResult {
                            face: &face,
                            cursor_pos: &data.click_position,
                        },
                        &mut held_item,
                        &equipment_slot,
                        &server,
                        &world,
                    );

                    if result.consumes_action() {
                        let inventory = player.inventory();
                        let used = || {
                            Player::used_hand_stack(
                                &inventory.get_stack(slot_index),
                                &before_use,
                                &held_item,
                            )
                        };
                        if let Some(used_stack) = used() {
                            if before_use.is_damageable() && used_stack.is_empty() {
                                player.increment_stat(
                                    pumpkin_data::statistic::StatisticCategory::Broken,
                                    i32::from(before_use.item.id),
                                    1,
                                );
                                player.world().send_entity_status(
                                    player.get_entity(),
                                    crate::entity::equipment_break_status(&equipment_slot),
                                    ActorEventID::None,
                                );
                            }
                            // the Broken statistic event may change the slot
                            if let Some(used_stack) = used() {
                                inventory.set_stack(slot_index, used_stack.clone());
                                player.sync_hand_slot(slot_index, used_stack);
                            }
                        }
                        return;
                    }

                    if matches!(result, BlockActionResult::PassToDefaultBlockAction) {
                        if !Arc::ptr_eq(&player.world(), &world) {
                            return;
                        }
                        let result = server.block_registry.on_use(
                            block,
                            player,
                            &data.block_position,
                            &BlockHitResult {
                                face: &face,
                                cursor_pos: &data.click_position,
                            },
                            &server,
                            &world,
                        );

                        if result.consumes_action() {
                            return;
                        }
                    }

                    let server_held = player.inventory().get_stack_in_hand(hand);
                    if !server_held.is_empty()
                        && server_held.item.has_tag(&tag::Item::MINECRAFT_BOATS)
                    {
                        // Bedrock sends ClickBlock (not ClickAir) when placing a boat on a block.
                        if Arc::ptr_eq(&world, &player.world()) {
                            server.item_registry.on_use(&server_held, player, hand);
                        }
                    } else {
                        let mut stack = held_item;
                        // TODO: vanilla ItemStack.useOn awards ITEM_USED after Item.useOn, only on a successful item interaction
                        if !stack.is_empty() {
                            player.increment_stat(
                                pumpkin_data::statistic::StatisticCategory::Used,
                                stack.item.id as i32,
                                1,
                            );
                            stack = player.inventory().get_stack_in_hand(hand);
                        }
                        // A statistic handler may have moved the player to another world.
                        if !stack.is_empty() && Arc::ptr_eq(&world, &player.world()) {
                            let item_id = stack.item.id;
                            let before = stack.clone();
                            let inventory = player.inventory();
                            let slot_index = if matches!(hand, Hand::Right) {
                                inventory.get_selected_slot() as usize
                            } else {
                                PlayerInventory::OFF_HAND_SLOT
                            };
                            // TODO: reject unloaded target (get_block_state_id_if_loaded), teleport may unload it
                            // block handlers may change it
                            let block = world.get_block(&data.block_position);
                            let item_result = server.item_registry.use_on_block(
                                &mut stack,
                                player,
                                data.block_position,
                                face,
                                data.click_position,
                                block,
                                &server,
                            );

                            if should_try_block_placement(&item_result)
                                && Arc::ptr_eq(&world, &player.world())
                            {
                                let item_id = stack.item.id;
                                if let Some(placed_block) =
                                    pumpkin_data::Block::from_item_id(item_id)
                                {
                                    let dummy_use_item_on =
                                        pumpkin_protocol::java::server::play::SUseItemOn {
                                            hand: VarInt(i32::from(!matches!(hand, Hand::Right))),
                                            position: data.block_position,
                                            face: VarInt(i32::from(data.block_face)),
                                            cursor_pos: data.click_position,
                                            inside_block: false,
                                            is_against_world_border: false,
                                            sequence: VarInt(0),
                                        };

                                    if let Ok(Some(_)) = server.block_registry.place_block(
                                        player,
                                        placed_block,
                                        &server,
                                        &dummy_use_item_on,
                                        data.block_position,
                                        face,
                                        &stack,
                                    ) && player.gamemode.load() != GameMode::Creative
                                    {
                                        stack.decrement(1);
                                    }
                                }
                            }
                            let inventory = player.inventory();
                            let used = || {
                                Player::used_hand_stack(
                                    &inventory.get_stack(slot_index),
                                    &before,
                                    &stack,
                                )
                            };
                            if let Some(used_stack) = used() {
                                if before.is_damageable() && used_stack.is_empty() {
                                    player.increment_stat(
                                        pumpkin_data::statistic::StatisticCategory::Broken,
                                        item_id as i32,
                                        1,
                                    );
                                    player.world().send_entity_status(
                                        player.get_entity(),
                                        crate::entity::equipment_break_status(&equipment_slot),
                                        ActorEventID::None,
                                    );
                                }
                                // the Broken statistic event may change the slot
                                if let Some(used_stack) = used() {
                                    inventory.set_stack(slot_index, used_stack);
                                }
                            }
                        }
                    }
                } else if data.action_type.0 == 1 {
                    let hand = match data.hand {
                        HandSlot::Mainhand => Hand::Right,
                        HandSlot::Offhand => Hand::Left,
                    };
                    let mut held = player.inventory().get_stack_in_hand(hand);
                    if !held.is_empty() {
                        player.increment_stat(
                            pumpkin_data::statistic::StatisticCategory::Used,
                            held.item.id as i32,
                            1,
                        );
                    }

                    let event = PlayerInteractEvent::new(
                        player,
                        InteractAction::RightClickAir,
                        &pumpkin_data::Block::AIR,
                        None,
                        None,
                        hand,
                    );

                    let stack_for_use = held.clone();

                    {
                        let mut cooldown_active = false;
                        if let Some(cooldown) = held.get_use_cooldown() {
                            let group = cooldown
                                .cooldown_group
                                .clone()
                                .unwrap_or_else(|| held.item.registry_key.to_string());
                            if player.is_on_cooldown(&group) {
                                cooldown_active = true;
                            }
                        }

                        if !cooldown_active {
                            // Bedrock can repeat click-air while using an item. Do not
                            // restart its server-side use timer on these timed inputs.
                            let already_using =
                                player.living_entity.item_use_time.load(Ordering::Relaxed) > 0
                                    && player
                                        .living_entity
                                        .item_in_use
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .as_ref()
                                        .is_some_and(|item| {
                                            item.are_items_and_components_equal(&held)
                                        });
                            if !already_using
                                && held.get_data_component::<ConsumableImpl>().is_some()
                            {
                                if held
                                    .get_data_component::<FoodImpl>()
                                    .is_none_or(|food| player.can_eat(food.can_always_eat))
                                {
                                    player.living_entity.set_active_hand(
                                        hand,
                                        held.clone(),
                                        held.get_max_use_time(),
                                    );
                                } else {
                                    // Correct predicted eating when the server's food
                                    // level is already full, even if it has not changed.
                                    self.correct_rejected_food_use(player);
                                }
                            }
                            if let Some(equippable) = held.get_data_component::<EquippableImpl>() {
                                let should_change = {
                                    let inventory = player.inventory();
                                    let equipment_guard = inventory
                                        .entity_equipment
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    let current_equipped = equipment_guard.get(equippable.slot);
                                    !current_equipped.are_items_and_components_equal(&held)
                                };
                                if should_change {
                                    player.enqueue_equipment_change(equippable.slot, &held);

                                    let inventory = player.inventory();
                                    let mut equipment_guard = inventory
                                        .entity_equipment
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    let equip_item = equipment_guard
                                        .equipment
                                        .entry(equippable.slot.clone())
                                        .or_insert_with(|| ItemStack::EMPTY.clone());
                                    if equip_item.is_empty() {
                                        *equip_item = held.clone();
                                        held.decrement_unless_creative(player.gamemode.load(), 1);
                                    } else {
                                        let old_held = held.clone();
                                        held = equip_item.clone();
                                        *equip_item = old_held;
                                    }
                                    drop(equipment_guard);
                                    player.inventory().set_stack_in_hand(hand, held.clone());
                                }
                            }
                        }
                    }

                    send_cancellable_blocking! {{
                        &server;
                        event;
                        'after: {
                            server.item_registry.on_use(&stack_for_use, player, hand);
                        }
                    }}
                }
            }
            TransactionData::UseItemOnEntity(data) => {
                let action = match data.action_type.0 {
                    // Bedrock does not distinguish an entity hit position here. ItemInteract is
                    // therefore exposed as the general Interact action rather than InteractAt.
                    0 | 2 => ActionType::Interact,
                    1 => ActionType::Attack,
                    action => {
                        tracing::warn!("invalid UseItemOnEntity action type {action}");
                        return;
                    }
                };
                let Ok(target_runtime_id) = i32::try_from(data.target_entity_runtime_id.0) else {
                    tracing::warn!(
                        "invalid UseItemOnEntity target runtime ID {}",
                        data.target_entity_runtime_id.0
                    );
                    return;
                };

                let world = player.world();
                let Some(target) = world.get_entity_by_id(target_runtime_id) else {
                    return;
                };
                if !player.can_interact_with_entity(target.as_ref(), 1.0) {
                    return;
                }
                let Some(server) = world.server.upgrade() else {
                    return;
                };

                let mut event = PlayerInteractEntityEvent::new(
                    player,
                    target.clone(),
                    action,
                    None,
                    player.get_entity().is_sneaking(),
                );
                event = server.plugin_manager.fire_blocking(&server, event);
                if event.cancelled || event.target.get_entity().is_removed() {
                    return;
                }

                match event.action {
                    ActionType::Interact | ActionType::InteractAt => {
                        let mut stack = player.inventory().held_item();
                        let item_id = stack.item.id;
                        let before = stack.clone();
                        let native_interaction = event.target.interact_with_hand(
                            player,
                            &mut stack,
                            pumpkin_util::Hand::Right,
                        );
                        if !native_interaction
                            .unwrap_or_else(|| event.target.interact(player, &mut stack))
                        {
                            server
                                .item_registry
                                .use_on_entity(&mut stack, player, event.target);
                        }
                        if native_interaction.is_none() && !stack.are_equal(&before) {
                            player.increment_stat(
                                pumpkin_data::statistic::StatisticCategory::Used,
                                item_id as i32,
                                1,
                            );
                            if before.is_damageable() && stack.is_empty() {
                                player.increment_stat(
                                    pumpkin_data::statistic::StatisticCategory::Broken,
                                    item_id as i32,
                                    1,
                                );
                                player.world().send_entity_status(
                                    player.get_entity(),
                                    crate::entity::equipment_break_status(
                                        &EquipmentSlot::MAIN_HAND,
                                    ),
                                    ActorEventID::None,
                                );
                            }
                        }
                        // TODO: interaction and statistic listeners may change the hand, this write-back overwrites it
                        player.inventory().set_held_item(stack);
                    }
                    ActionType::Attack => player.attack(&event.target),
                }
            }
            TransactionData::ReleaseItem(_data) => {
                let item_in_use = player
                    .living_entity
                    .item_in_use
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(stack) = item_in_use {
                    let Some(server) = player.world().server.upgrade() else {
                        return;
                    };
                    server.item_registry.on_stopped_using(&stack, player);
                }
                player.living_entity.clear_active_hand();
            }
        }

        if packet.legacy_request_id.0 != 0 {
            use pumpkin_protocol::bedrock::client::item_stack_response::{
                CItemStackResponse, ItemStackResponseContainerInfo, ItemStackResponseInfo,
                ItemStackResponseSlotInfo,
            };

            let mut container_infos = Vec::new();
            if result == 0 {
                for update in updates {
                    let container_info = container_infos.iter_mut().find(
                        |info: &&mut ItemStackResponseContainerInfo| {
                            info.full_container_name == update.container_name
                        },
                    );

                    let slot_info = ItemStackResponseSlotInfo {
                        requested_slot: update.slot_id,
                        slot: update.slot_id,
                        amount: update.count,
                        item_stack_net_id: update.stack_id,
                        custom_name: String::new(),
                        filtered_custom_name: String::new(),
                        durability_correction: VarInt(0),
                    };

                    if let Some(info) = container_info {
                        info.slots.push(slot_info);
                    } else {
                        container_infos.push(ItemStackResponseContainerInfo {
                            full_container_name: update.container_name.clone(),
                            slots: vec![slot_info],
                        });
                    }
                }
            }

            self.try_enqueue_client_packet(&CItemStackResponse {
                responses: vec![ItemStackResponseInfo {
                    result,
                    client_request_id: packet.legacy_request_id,
                    containers: container_infos,
                }],
            });
        }
    }
}
