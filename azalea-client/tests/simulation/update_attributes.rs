use azalea_client::test_utils::prelude::*;
use azalea_core::attribute_modifier_operation::AttributeModifierOperation;
use azalea_entity::Attributes;
use azalea_inventory::components::AttributeModifier;
use azalea_protocol::packets::{
    ConnectionProtocol,
    game::{ClientboundUpdateAttributes, c_update_attributes::AttributeSnapshot},
};
use azalea_registry::{builtin::Attribute, identifier::Identifier};

#[test]
fn update_attributes_replaces_previous_modifiers() {
    let _lock = init();
    let mut simulation = Simulation::new(ConnectionProtocol::Game);
    let login = default_login_packet();
    let entity_id = login.player_id;
    simulation.receive_packet(login);
    simulation.tick();

    let modifier = AttributeModifier {
        id: Identifier::new("test:bonus"),
        amount: 4.0,
        operation: AttributeModifierOperation::AddValue,
    };
    for (modifiers, expected) in [(vec![modifier], 34.0), (vec![], 30.0)] {
        simulation.receive_packet(ClientboundUpdateAttributes {
            entity_id,
            values: vec![AttributeSnapshot {
                attribute: Attribute::MaxHealth,
                base: 30.0,
                modifiers,
            }],
        });
        simulation.tick();
        assert_eq!(
            simulation.component::<Attributes>().max_health.calculate(),
            expected
        );
    }
}
