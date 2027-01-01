use crate::entity::{EntityBase, player::Player};
use pumpkin_data::{damage::DamageType, item_stack::ItemStack};
use pumpkin_macros::{Event, cancellable};
use pumpkin_util::text::TextComponent;
use std::sync::Arc;

/// Attribution from the lethal call, not the last attempted hit. Includes
/// the UUID so a reused numeric entity ID cannot be credited as a killer.
#[derive(Clone, Copy)]
pub struct DeathSource {
    pub damage_type: DamageType,
    pub direct_id: Option<i32>,
    pub causing_id: Option<i32>,
    pub killer_uuid: Option<uuid::Uuid>,
}

impl DeathSource {
    pub(crate) fn new(
        damage_type: DamageType,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> Self {
        let owner = cause.or(source);
        Self {
            damage_type,
            direct_id: source.map(|e| e.get_entity().entity_id),
            causing_id: owner.map(|e| e.get_entity().entity_id),
            killer_uuid: owner
                .and_then(EntityBase::get_player)
                .map(|p| p.gameprofile.id),
        }
    }
}

/// Keep the original stack components and spawn policy until listeners finish.
#[derive(Clone)]
pub enum DeathDrop {
    AtEntity(ItemStack),
    AtBlock(ItemStack),
    Extended(ItemStack),
}

impl DeathDrop {
    pub fn stack(&self) -> &ItemStack {
        match self {
            Self::AtEntity(s) | Self::AtBlock(s) | Self::Extended(s) => s,
        }
    }

    pub fn set_count(&mut self, count: u8) {
        match self {
            Self::AtEntity(s) | Self::AtBlock(s) | Self::Extended(s) => s.set_count(count),
        }
    }
}

/// An event that occurs when an entity dies.
#[derive(Event, Clone)]
pub struct EntityDeathEvent {
    /// The ID of the entity that died.
    pub entity_id: i32,
    pub drops: Vec<DeathDrop>,

    pub death_source: Option<DeathSource>,

    /// The amount of experience dropped by the entity.
    pub dropped_exp: i32,
}

impl EntityDeathEvent {
    #[must_use]
    pub const fn new(entity_id: i32, dropped_exp: i32) -> Self {
        Self {
            entity_id,
            drops: Vec::new(),
            death_source: None,
            dropped_exp,
        }
    }
}

/// An event that occurs when a player dies.
#[cancellable]
#[derive(Event, Clone)]
pub struct PlayerDeathEvent {
    /// The player that died.
    pub player: Arc<Player>,

    /// The death message to be broadcasted.
    pub death_message: TextComponent,

    pub death_source: Option<DeathSource>,

    /// The amount of experience dropped by the player.
    pub dropped_exp: i32,

    /// Whether the player keeps their inventory upon death.
    pub keep_inventory: bool,
}

impl PlayerDeathEvent {
    #[must_use]
    pub const fn new(player: Arc<Player>, death_message: TextComponent, dropped_exp: i32) -> Self {
        Self {
            player,
            death_message,
            death_source: None,
            dropped_exp,
            keep_inventory: false,
            cancelled: false,
        }
    }
}
