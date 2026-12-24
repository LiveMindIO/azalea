use azalea_client::inventory::{
    ConfirmedContainerClickEvent, GhostRecipe, InventorySyncState, PlaceRecipeEvent, Recipe,
    RecipeBook,
};
use azalea_core::position::BlockPos;
use azalea_entity::inventory::Inventory;
use azalea_inventory::{
    ItemStack, Menu,
    item::MaxStackSizeExt,
    operations::{PickupAllClick, PickupClick},
};
use azalea_registry::builtin::ItemKind;
use bevy_ecs::prelude::Component;
use thiserror::Error;
use tokio::sync::broadcast::{Receiver, error::RecvError};

use crate::{
    Client,
    client_impl::error::{AzaleaResult, MissingComponentError},
    container::{ContainerHandle, ContainerHandleRef},
};

#[derive(Clone, Debug, PartialEq)]
pub struct CraftOutcome {
    pub result: ItemStack,
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum CraftError {
    #[error(transparent)]
    MissingComponent(#[from] MissingComponentError),
    #[error("the recipe is no longer present in the current recipe book")]
    StaleRecipe,
    #[error("the container is no longer current or initialized")]
    StaleContainer,
    #[error("the current menu is not a crafting menu")]
    WrongMenu,
    #[error("this recipe requires a crafting table")]
    CraftingTableRequired,
    #[error("this recipe display is not supported for crafting")]
    UnsupportedRecipe,
    #[error("the server could not place the recipe with the available ingredients")]
    MissingIngredients,
    #[error("the crafted result does not fit in the player inventory")]
    InventoryFull,
    #[error("the cursor must be empty before crafting")]
    CursorOccupied,
    #[error("a matching result was already present, so recipe placement cannot be verified")]
    PreexistingResult,
    #[error("another crafting operation is already active for this client")]
    Busy,
    #[error("the server rejected or corrected the result click")]
    Rejected,
    #[error("the crafting operation was interrupted")]
    Interrupted,
    #[error("the crafting operation timed out; its final outcome is indeterminate")]
    Timeout,
}

impl Client {
    /// Return the first currently known recipe that produces `result`.
    pub fn recipe_for(&self, result: ItemKind) -> AzaleaResult<Option<Recipe>> {
        self.query_self::<&RecipeBook, _>(|recipe_book| recipe_book.recipes_for(result).next())
    }

    /// Return every currently known recipe that produces `result`.
    pub fn recipes_for(&self, result: ItemKind) -> AzaleaResult<Vec<Recipe>> {
        self.query_self::<&RecipeBook, _>(|recipe_book| recipe_book.recipes_for(result).collect())
    }

    /// Open and verify a crafting-table menu.
    pub async fn open_crafting_table(
        &self,
        pos: BlockPos,
    ) -> AzaleaResult<Option<ContainerHandle>> {
        self.open_crafting_table_with_timeout_ticks(pos, Some(20 * 5))
            .await
    }

    /// Open and verify a crafting-table menu with a configurable timeout.
    pub async fn open_crafting_table_with_timeout_ticks(
        &self,
        pos: BlockPos,
        timeout_ticks: Option<usize>,
    ) -> AzaleaResult<Option<ContainerHandle>> {
        let Some(container) = self
            .open_container_at_with_timeout_ticks(pos, timeout_ticks)
            .await?
        else {
            return Ok(None);
        };
        if matches!(container.menu()?, Some(Menu::Crafting { .. })) {
            Ok(Some(container))
        } else {
            container.close();
            Ok(None)
        }
    }

    /// Ask the server to place one recipe in the supplied crafting menu.
    pub fn place_recipe(
        &self,
        container: &ContainerHandleRef,
        recipe: &Recipe,
        use_max_items: bool,
    ) -> Result<(), CraftError> {
        let expected = recipe.result().ok_or(CraftError::UnsupportedRecipe)?;
        self.craft_snapshot(container.id(), container.generation(), recipe, &expected)?;
        self.ecs.write().trigger(PlaceRecipeEvent {
            entity: self.entity,
            container_id: container.id(),
            menu_generation: container.generation(),
            recipe: recipe.clone(),
            use_max_items,
        });
        Ok(())
    }

    /// Craft one result into the player inventory, timing out after five
    /// seconds.
    pub async fn craft(
        &self,
        container: &ContainerHandleRef,
        recipe: &Recipe,
    ) -> Result<CraftOutcome, CraftError> {
        self.craft_with_timeout_ticks(container, recipe, Some(20 * 5))
            .await
    }

    /// Craft one result and wait for authoritative inventory convergence.
    pub async fn craft_with_timeout_ticks(
        &self,
        container: &ContainerHandleRef,
        recipe: &Recipe,
        timeout_ticks: Option<usize>,
    ) -> Result<CraftOutcome, CraftError> {
        let _guard = self.acquire_craft_guard()?;
        let expected = recipe.result().ok_or(CraftError::UnsupportedRecipe)?;
        let initial =
            self.craft_snapshot(container.id(), container.generation(), recipe, &expected)?;
        if initial.carried.is_present() {
            return Err(CraftError::CursorOccupied);
        }
        if initial.result == expected {
            return Err(CraftError::PreexistingResult);
        }
        if timeout_ticks == Some(0) {
            return Err(CraftError::Timeout);
        }
        let mut ticks = self.get_tick_broadcaster();

        self.place_recipe(container, recipe, false)?;
        self.ecs.write().trigger(ConfirmedContainerClickEvent {
            entity: self.entity,
            window_id: container.id(),
            menu_generation: container.generation(),
            operation: PickupAllClick {
                slot: 0,
                reversed: false,
            }
            .into(),
        });

        let mut remaining = timeout_ticks;
        let placed = loop {
            next_craft_tick(&mut ticks, &mut remaining).await?;
            let current =
                self.craft_snapshot(container.id(), container.generation(), recipe, &expected)?;
            if current.ghost_revision > initial.ghost_revision
                && current.ghost_recipe.as_ref().is_some_and(|ghost| {
                    ghost.container_id == container.id() && ghost.recipe == *recipe.display()
                })
            {
                return Err(CraftError::MissingIngredients);
            }
            if current.full_content_revision > initial.full_content_revision {
                if current.result == expected && current.carried.is_empty() {
                    break current;
                }
                return Err(CraftError::Rejected);
            }
        };

        if !placed.can_fit_result {
            return Err(CraftError::InventoryFull);
        }
        if remaining == Some(0) {
            return Err(CraftError::Timeout);
        }

        self.ecs.write().trigger(ConfirmedContainerClickEvent {
            entity: self.entity,
            window_id: container.id(),
            menu_generation: container.generation(),
            operation: PickupClick::Left { slot: Some(0) }.into(),
        });

        let mut current = loop {
            next_craft_tick(&mut ticks, &mut remaining).await?;
            let current =
                self.craft_snapshot(container.id(), container.generation(), recipe, &expected)?;
            if current.full_content_revision > placed.full_content_revision {
                if current.carried == expected {
                    break current;
                }
                return Err(CraftError::Rejected);
            }
        };

        while current.carried.is_present() {
            if remaining == Some(0) {
                return Err(CraftError::Timeout);
            }
            let Some(destination) = current.destination else {
                return Err(CraftError::InventoryFull);
            };
            self.ecs.write().trigger(ConfirmedContainerClickEvent {
                entity: self.entity,
                window_id: container.id(),
                menu_generation: container.generation(),
                operation: PickupClick::Left {
                    slot: Some(destination as u16),
                }
                .into(),
            });
            let previous = current;
            loop {
                next_craft_tick(&mut ticks, &mut remaining).await?;
                current =
                    self.craft_snapshot(container.id(), container.generation(), recipe, &expected)?;
                if current.full_content_revision > previous.full_content_revision {
                    if current.confirms_deposit(&previous, destination) {
                        break;
                    }
                    return Err(CraftError::Rejected);
                }
            }
        }

        Ok(CraftOutcome { result: expected })
    }

    fn craft_snapshot(
        &self,
        container_id: i32,
        menu_generation: u64,
        recipe: &Recipe,
        expected: &ItemStack,
    ) -> Result<CraftSnapshot, CraftError> {
        self.query_self::<(&Inventory, &InventorySyncState, &RecipeBook), _>(
            |(inventory, sync_state, recipe_book)| {
                if inventory.id != container_id {
                    return Err(CraftError::Interrupted);
                }
                if sync_state.menu_generation() != menu_generation {
                    return Err(CraftError::StaleContainer);
                }
                if !sync_state.is_initialized(container_id) {
                    return Err(CraftError::StaleContainer);
                }
                if !recipe_book.contains(recipe) {
                    return Err(CraftError::StaleRecipe);
                }

                match inventory.menu() {
                    Menu::Player(_) if !recipe.fits_crafting_grid(2, 2) => {
                        return Err(CraftError::CraftingTableRequired);
                    }
                    Menu::Player(_) => {}
                    Menu::Crafting { .. } if !recipe.fits_crafting_grid(3, 3) => {
                        return Err(CraftError::UnsupportedRecipe);
                    }
                    Menu::Crafting { .. } => {}
                    _ => return Err(CraftError::WrongMenu),
                }

                let slots = inventory.menu().slots();
                let can_fit_result =
                    can_fit(&slots[inventory.menu().player_slots_range()], expected);

                Ok(CraftSnapshot {
                    result: slots.first().cloned().unwrap_or(ItemStack::Empty),
                    slots,
                    carried: inventory.carried.clone(),
                    destination: destination_slot(inventory.menu(), &inventory.carried),
                    can_fit_result,
                    full_content_revision: sync_state.full_content_revision(),
                    ghost_revision: recipe_book.ghost_revision(),
                    ghost_recipe: recipe_book.ghost_recipe().cloned(),
                })
            },
        )?
    }

    fn acquire_craft_guard(&self) -> Result<CraftGuard, CraftError> {
        let mut ecs = self.ecs.write();
        if ecs
            .get::<CraftOperationState>(self.entity)
            .is_some_and(|state| state.active)
        {
            return Err(CraftError::Busy);
        }
        ecs.entity_mut(self.entity)
            .insert(CraftOperationState { active: true });
        Ok(CraftGuard {
            client: self.clone(),
        })
    }
}

// Ticks wake the reader; only server inventory revisions confirm clicks.
// Charge skipped ticks, then consume the retained wakeup before reading state.
async fn next_craft_tick(
    ticks: &mut Receiver<()>,
    remaining: &mut Option<usize>,
) -> Result<(), CraftError> {
    loop {
        if *remaining == Some(0) {
            return Err(CraftError::Timeout);
        }
        let skipped = match ticks.recv().await {
            Ok(()) => None,
            Err(RecvError::Lagged(n)) => Some(n),
            Err(RecvError::Closed) => return Err(CraftError::Interrupted),
        };
        if let Some(budget) = remaining {
            let elapsed = usize::try_from(skipped.unwrap_or(1)).map_err(|_| CraftError::Timeout)?;
            *budget = budget.checked_sub(elapsed).ok_or(CraftError::Timeout)?;
        }
        if skipped.is_none() {
            return Ok(());
        }
    }
}

#[derive(Component)]
struct CraftOperationState {
    active: bool,
}

struct CraftGuard {
    client: Client,
}

impl Drop for CraftGuard {
    fn drop(&mut self) {
        if let Some(mut state) = self
            .client
            .ecs
            .write()
            .get_mut::<CraftOperationState>(self.client.entity)
        {
            state.active = false;
        }
    }
}

struct CraftSnapshot {
    slots: Vec<ItemStack>,
    result: ItemStack,
    carried: ItemStack,
    destination: Option<usize>,
    can_fit_result: bool,
    full_content_revision: u64,
    ghost_revision: u64,
    ghost_recipe: Option<GhostRecipe>,
}

impl CraftSnapshot {
    fn confirms_deposit(&self, previous: &Self, destination: usize) -> bool {
        let Some(result) = previous.carried.as_present() else {
            return false;
        };
        let Some(stored) = self.slots.get(destination).and_then(ItemStack::as_present) else {
            return false;
        };
        let moved = i64::from(result.count) - i64::from(self.carried.count());
        moved > 0
            && stored.is_same_item_and_components(result)
            && i64::from(stored.count) - i64::from(previous.slots[destination].count()) == moved
            && self
                .carried
                .as_present()
                .is_none_or(|rest| rest.is_same_item_and_components(result))
    }
}

fn can_fit(slots: &[ItemStack], expected: &ItemStack) -> bool {
    expected.as_present().is_some_and(|expected| {
        let capacity: i32 = slots
            .iter()
            .map(|slot| match slot {
                ItemStack::Empty => expected.max_stack_size(),
                ItemStack::Present(slot) if slot.is_same_item_and_components(expected) => {
                    expected.max_stack_size() - slot.count
                }
                _ => 0,
            })
            .sum();
        capacity >= expected.count
    })
}

fn destination_slot(menu: &Menu, carried: &ItemStack) -> Option<usize> {
    let carried = carried.as_present()?;
    let mut range = menu.player_slots_range();
    range
        .clone()
        .find(|&index| {
            menu.slot(index).is_some_and(|slot| {
                slot.as_present().is_some_and(|slot| {
                    slot.is_same_item_and_components(carried)
                        && slot.count < carried.max_stack_size()
                })
            })
        })
        .or_else(|| range.find(|&index| menu.slot(index).is_some_and(ItemStack::is_empty)))
}

#[cfg(test)]
mod tests {
    use azalea_inventory::components::MaxStackSize;

    use super::*;

    #[test]
    fn tick_lag_spends_budget_but_closure_interrupts() {
        use futures::FutureExt;
        let (tx, mut ticks) = tokio::sync::broadcast::channel(1);
        for _ in 0..3 {
            tx.send(()).unwrap();
        }
        assert!(matches!(
            next_craft_tick(&mut ticks, &mut Some(2)).now_or_never(),
            Some(Err(CraftError::Timeout))
        ));
        let mut ticks = tx.subscribe();
        drop(tx);
        assert!(matches!(
            next_craft_tick(&mut ticks, &mut None).now_or_never(),
            Some(Err(CraftError::Interrupted))
        ));
    }

    #[cfg(feature = "log")]
    #[test]
    fn craft_waits_for_placement_pickup_and_deposit_snapshots() {
        simulate_craft(1, true).unwrap();
        simulate_craft(3, true).unwrap();
        assert!(matches!(
            simulate_craft(3, false),
            Err(CraftError::Rejected)
        ));
    }

    #[cfg(feature = "log")]
    fn simulate_craft(burst: usize, deposited: bool) -> Result<(), CraftError> {
        use std::{mem, pin::pin, sync::Arc};

        use azalea_client::{packet::game::GamePacketHandler, test_utils::prelude::*};
        use azalea_protocol::{
            common::recipe::{
                ItemSlotDisplay, ItemStackSlotDisplay, RecipeDisplayData, RecipeDisplayId,
                ShapelessCraftingRecipeDisplay, SlotDisplayData,
            },
            packets::{
                ConnectionProtocol,
                game::{
                    ClientboundContainerSetContent, ClientboundRecipeBookAdd,
                    ServerboundGamePacket,
                    c_recipe_book_add::{Entry, RecipeDisplayEntry},
                },
            },
        };
        use azalea_registry::builtin::RecipeBookCategory;
        use azalea_world::{WorldName, Worlds};
        use bevy_app::Plugin;
        use futures::FutureExt;
        use parking_lot::RwLock;

        use crate::tick_broadcast::{TickBroadcast, TickBroadcastPlugin};

        let mut sim = Simulation::new(ConnectionProtocol::Game);
        TickBroadcastPlugin.build(&mut sim.app);
        sim.receive_packet(default_login_packet());
        sim.tick();
        // Click serialization needs a world even when strict_registry rejects
        // the simulation's minimal dimension fixture.
        let name = sim.component::<WorldName>();
        let _world = sim.app.world_mut().resource_mut::<Worlds>().get_or_insert(
            name,
            384,
            -64,
            &Default::default(),
        );
        let result = ItemStack::new(ItemKind::OakPlanks, 4);
        let display = |item| SlotDisplayData::Item(ItemSlotDisplay { item });
        sim.receive_packet(ClientboundRecipeBookAdd {
            entries: vec![Entry {
                contents: RecipeDisplayEntry {
                    id: RecipeDisplayId(300),
                    display: RecipeDisplayData::Shapeless(ShapelessCraftingRecipeDisplay {
                        ingredients: vec![display(ItemKind::OakLog)],
                        result: SlotDisplayData::ItemStack(ItemStackSlotDisplay {
                            stack: result.clone(),
                        }),
                        crafting_station: display(ItemKind::CraftingTable),
                    }),
                    group: None,
                    category: RecipeBookCategory::CraftingBuildingBlocks,
                    crafting_requirements: None,
                },
                flags: 0,
            }],
            replace: true,
        });
        sim.tick();
        let sent = SentPackets::new(&mut sim);
        let client = Client::new(
            sim.entity,
            Arc::new(RwLock::new(mem::take(sim.app.world_mut()))),
        );
        let menu = client.get_inventory().unwrap();
        let recipe = client.recipe_for(ItemKind::OakPlanks).unwrap().unwrap();
        let mut craft = pin!(client.craft_with_timeout_ticks(&menu, &recipe, Some(5 * burst)));
        assert!(craft.as_mut().now_or_never().is_none());
        client.ecs.write().flush();
        sent.expect("place", |p| {
            matches!(p, ServerboundGamePacket::PlaceRecipe(_))
        });
        sent.expect("resync", |p| {
            matches!(p, ServerboundGamePacket::ContainerClick(_))
        });

        let wake = || {
            for _ in 0..burst {
                client
                    .ecs
                    .read()
                    .resource::<TickBroadcast>()
                    .send(())
                    .unwrap();
            }
        };
        // A wakeup without new inventory evidence must not repeat placement.
        wake();
        assert!(craft.as_mut().now_or_never().is_none());
        sent.expect_empty();
        let snapshot = |state_id, items, carried_item| {
            let mut ecs = client.ecs.write();
            GamePacketHandler {
                ecs: &mut ecs,
                player: client.entity,
            }
            .container_set_content(&ClientboundContainerSetContent {
                container_id: 0,
                state_id,
                items,
                carried_item,
            });
            drop(ecs);
            wake();
        };
        let mut placed = vec![ItemStack::Empty; 46];
        placed[0] = result.clone();
        placed[1] = ItemStack::new(ItemKind::OakLog, 1);
        snapshot(1, placed, ItemStack::Empty);
        assert!(craft.as_mut().now_or_never().is_none());
        client.ecs.write().flush();
        sent.expect(
            "pickup",
            |p| matches!(p, ServerboundGamePacket::ContainerClick(c) if c.slot_num == 0),
        );
        let mut stored = vec![ItemStack::Empty; 46];
        stored[9] = ItemStack::new(ItemKind::OakPlanks, 62);
        snapshot(2, stored.clone(), result.clone());
        assert!(craft.as_mut().now_or_never().is_none());
        client.ecs.write().flush();
        sent.expect(
            "deposit",
            |p| matches!(p, ServerboundGamePacket::ContainerClick(c) if c.slot_num == 9),
        );
        stored[9] = ItemStack::new(ItemKind::OakPlanks, 64);
        // An unrelated pickup must not invalidate the partial deposit.
        stored[11] = ItemStack::new(ItemKind::OakPlanks, 64);
        snapshot(3, stored.clone(), ItemStack::new(ItemKind::OakPlanks, 2));
        assert!(craft.as_mut().now_or_never().is_none());
        client.ecs.write().flush();
        sent.expect(
            "remaining deposit",
            |p| matches!(p, ServerboundGamePacket::ContainerClick(c) if c.slot_num == 10),
        );
        if deposited {
            stored[10] = ItemStack::new(ItemKind::OakPlanks, 2);
        }
        snapshot(4, stored, ItemStack::Empty);
        let outcome = craft.now_or_never().unwrap();
        sent.expect_empty();
        assert_eq!(outcome?.result, result);
        Ok(())
    }

    #[test]
    fn result_capacity_can_span_multiple_stacks() {
        let slots = [
            ItemStack::new(ItemKind::OakPlanks, 62),
            ItemStack::new(ItemKind::OakPlanks, 62),
        ];
        assert!(can_fit(&slots, &ItemStack::new(ItemKind::OakPlanks, 4)));
    }

    #[test]
    fn result_capacity_honors_stack_max_size_component() {
        let result =
            ItemStack::new(ItemKind::OakPlanks, 4).with_component(MaxStackSize { count: 2 });
        assert!(!can_fit(&[ItemStack::Empty], &result));
        assert!(can_fit(&[ItemStack::Empty, ItemStack::Empty], &result));
    }
}
