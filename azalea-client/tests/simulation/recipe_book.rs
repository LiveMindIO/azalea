use azalea_client::{
    inventory::{PlaceRecipeEvent, RecipeBook},
    test_utils::prelude::*,
};
use azalea_inventory::ItemStack;
use azalea_protocol::{
    common::recipe::{
        ItemSlotDisplay, ItemStackSlotDisplay, RecipeDisplayData, RecipeDisplayId,
        ShapelessCraftingRecipeDisplay, SlotDisplayData,
    },
    packets::{
        ConnectionProtocol,
        game::{
            ClientboundPlaceGhostRecipe, ClientboundRecipeBookAdd, ClientboundRecipeBookRemove,
            ClientboundRecipeBookSettings, ClientboundUpdateRecipes, ServerboundGamePacket,
            c_recipe_book_add::{Entry, RecipeDisplayEntry},
            c_recipe_book_settings::RecipeBookSettings,
            c_update_recipes::RecipePropertySet,
        },
    },
};
use azalea_registry::{
    builtin::{ItemKind, RecipeBookCategory},
    identifier::Identifier,
};

fn recipe_entry(id: u32, result: ItemKind) -> RecipeDisplayEntry {
    let display = |item| SlotDisplayData::Item(ItemSlotDisplay { item });
    RecipeDisplayEntry {
        id: RecipeDisplayId(id),
        display: RecipeDisplayData::Shapeless(ShapelessCraftingRecipeDisplay {
            ingredients: vec![display(ItemKind::OakLog)],
            result: display(result),
            crafting_station: display(ItemKind::CraftingTable),
        }),
        group: None,
        category: RecipeBookCategory::CraftingBuildingBlocks,
        crafting_requirements: None,
    }
}

#[test]
fn update_recipes_invalidates_reused_display_ids_and_preserves_stack_counts() {
    let _lock = init();
    let mut simulation = Simulation::new(ConnectionProtocol::Game);
    simulation.receive_packet(default_login_packet());
    simulation.tick();

    let mut entry = recipe_entry(300, ItemKind::OakPlanks);
    entry.group = Some(0);
    let RecipeDisplayData::Shapeless(display) = &mut entry.display else {
        unreachable!()
    };
    display.result = SlotDisplayData::ItemStack(ItemStackSlotDisplay {
        stack: ItemStack::new(ItemKind::OakPlanks, 4),
    });
    let add = ClientboundRecipeBookAdd {
        entries: vec![Entry {
            contents: entry,
            flags: 0,
        }],
        replace: false,
    };
    simulation.receive_packet(add.clone());
    simulation.tick();
    let old = simulation
        .component::<RecipeBook>()
        .recipes()
        .next()
        .unwrap();
    assert_eq!(old.group(), Some(0));
    assert_eq!(old.result(), Some(ItemStack::new(ItemKind::OakPlanks, 4)));
    let update = ClientboundUpdateRecipes {
        item_sets: [(
            Identifier::new("test:wood"),
            RecipePropertySet {
                items: vec![ItemKind::OakLog],
            },
        )]
        .into(),
        stonecutter_recipes: Vec::new(),
    };
    simulation.receive_packet(update.clone());
    simulation.receive_packet(add);
    simulation.tick();
    let book = simulation.component::<RecipeBook>();
    assert_eq!(book.item_sets(), &update.item_sets);
    assert!(!book.contains(&old));
    assert!(book.recipe(old.id()).is_some());
}

#[test]
fn recipe_book_packets_converge_and_stale_old_recipes() {
    let _lock = init();
    let mut simulation = Simulation::new(ConnectionProtocol::Game);
    simulation.receive_packet(default_login_packet());
    simulation.tick();

    let entry = recipe_entry(300, ItemKind::OakPlanks);
    simulation.receive_packet(ClientboundRecipeBookAdd {
        entries: vec![Entry {
            contents: entry.clone(),
            flags: 2,
        }],
        replace: true,
    });
    simulation.tick();

    let recipe_book = simulation.component::<RecipeBook>();
    let old_recipe = recipe_book.recipe(RecipeDisplayId(300)).unwrap();
    assert_eq!(old_recipe.result_item(), Some(ItemKind::OakPlanks));
    assert!(recipe_book.is_highlighted(RecipeDisplayId(300)));

    let settings = RecipeBookSettings {
        gui_open: true,
        filtering_craftable: true,
        ..Default::default()
    };
    simulation.receive_packet(ClientboundRecipeBookSettings {
        book_settings: settings.clone(),
    });
    simulation.receive_packet(ClientboundPlaceGhostRecipe {
        container_id: 0,
        recipe: entry.display.clone(),
    });
    simulation.tick();
    let recipe_book = simulation.component::<RecipeBook>();
    assert_eq!(recipe_book.settings(), &settings);
    assert_eq!(recipe_book.ghost_recipe().unwrap().recipe, entry.display);

    simulation.receive_packet(ClientboundRecipeBookRemove {
        recipes: vec![RecipeDisplayId(300)],
    });
    simulation.tick();
    let recipe_book = simulation.component::<RecipeBook>();
    assert!(!recipe_book.contains(&old_recipe));
    assert!(recipe_book.recipe(RecipeDisplayId(300)).is_none());
}

#[test]
fn place_recipe_uses_the_current_numeric_display_id() {
    let _lock = init();
    let mut simulation = Simulation::new(ConnectionProtocol::Game);
    simulation.receive_packet(default_login_packet());
    simulation.tick();

    simulation.receive_packet(ClientboundRecipeBookAdd {
        entries: vec![Entry {
            contents: recipe_entry(300, ItemKind::OakPlanks),
            flags: 0,
        }],
        replace: true,
    });
    simulation.tick();
    let recipe = simulation
        .component::<RecipeBook>()
        .recipe(RecipeDisplayId(300))
        .unwrap();
    let menu_generation = simulation
        .component::<azalea_client::inventory::InventorySyncState>()
        .menu_generation();
    let sent_packets = SentPackets::new(&mut simulation);

    simulation.trigger(PlaceRecipeEvent {
        entity: simulation.entity,
        container_id: 0,
        menu_generation,
        recipe,
        use_max_items: false,
    });
    simulation.update();

    sent_packets.expect("PlaceRecipe", |packet| {
        matches!(
            packet,
            ServerboundGamePacket::PlaceRecipe(packet)
                if packet.container_id == 0
                    && packet.recipe == RecipeDisplayId(300)
                    && !packet.shift_down
        )
    });
}
