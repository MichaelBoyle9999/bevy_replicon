use bevy::{
    ecs::{
        archetype::ArchetypeEntity,
        change_detection::{ComponentTicks, Tick},
        component::{ComponentId, StorageType},
        query::{FilteredAccess, FilteredAccessSet},
        storage::TableId,
        system::{ReadOnlySystemParam, SystemMeta, SystemParam},
        world::unsafe_world_cell::UnsafeWorldCell,
    },
    prelude::*,
    ptr::Ptr,
};
use log::debug;

use crate::{
    prelude::*,
    server::confirmed_source::{
        ConfirmedAhead, ConfirmedAheadFn, ConfirmedChangedFn, ConfirmedLookup, ConfirmedLookupFn,
        ConfirmedPresentFn, ConfirmedReplicationSource,
    },
    shared::replication::rules::ReplicationRules,
};

/// Like [`Query`], but provides dynamic access only for replicated components
/// and the components the [`ConfirmedReplicationSource`] reads.
///
/// We don't use [`FilteredEntityRef`](bevy::ecs::world::FilteredEntityRef) to avoid access checks
/// and [`StorageType`] fetch (we cache this information on replicated archetypes).
pub(crate) struct ReplicationQuery<'w, 's> {
    world: UnsafeWorldCell<'w>,
    state: &'s ReplicationQueryState,
}

impl<'w> ReplicationQuery<'w, '_> {
    /// Extracts a component as [`Ptr`] and its ticks from a table or sparse set, depending on its storage type.
    ///
    /// # Safety
    ///
    /// The component must be present in this archetype, have the specified storage type, and be previously marked for replication.
    pub(super) unsafe fn get_component_unchecked(
        &self,
        entity: &ArchetypeEntity,
        table_id: TableId,
        storage: StorageType,
        component_id: ComponentId,
    ) -> (Ptr<'w>, ComponentTicks) {
        debug_assert!(
            self.state
                .replicated_access
                .access()
                .has_component_read(component_id)
        );

        // SAFETY: caller ensured the component is replicated.
        let storages = unsafe { self.world.storages() };
        match storage {
            StorageType::Table => unsafe {
                let table = storages.tables.get(table_id).unwrap_unchecked();
                // TODO: re-use column lookup, asked in https://github.com/bevyengine/bevy/issues/16593.
                let component: Ptr<'w> = table
                    .get_component(component_id, entity.table_row())
                    .unwrap_unchecked();
                let ticks = table
                    .get_ticks_unchecked(component_id, entity.table_row())
                    .unwrap_unchecked();

                (component, ticks)
            },
            StorageType::SparseSet => unsafe {
                let sparse_set = storages.sparse_sets.get(component_id).unwrap_unchecked();
                let component = sparse_set.get(entity.id()).unwrap_unchecked();
                let ticks = sparse_set.get_ticks(entity.id()).unwrap_unchecked();

                (component, ticks)
            },
        }
    }

    /// Consults a confirmed-value source for `component` on `entity` at `tick`,
    /// using this query's world access. Returns whether to serialize the live
    /// value, a confirmed value from history, or to withhold the component. See
    /// [`ConfirmedReplicationSource`](crate::server::confirmed_source::ConfirmedReplicationSource).
    ///
    /// # Safety
    ///
    /// `lookup` must obey the [`ConfirmedLookupFn`] contract — read-only world
    /// access and a correctly-typed returned pointer.
    pub(super) unsafe fn confirmed_lookup(
        &self,
        lookup: ConfirmedLookupFn,
        entity: Entity,
        component_id: ComponentId,
        tick: RepliconTick,
    ) -> ConfirmedLookup<'w> {
        // SAFETY: caller upholds the `ConfirmedLookupFn` contract.
        unsafe { lookup(self.world, entity, component_id, tick) }
    }

    /// Asks a confirmed-value source what it records for `component` on
    /// `entity` after `tick`, using this query's world access.
    ///
    /// # Safety
    ///
    /// `ahead` must obey the [`ConfirmedAheadFn`] contract — read-only world
    /// access.
    pub(super) unsafe fn confirmed_ahead(
        &self,
        ahead: ConfirmedAheadFn,
        entity: Entity,
        component_id: ComponentId,
        tick: RepliconTick,
    ) -> ConfirmedAhead {
        // SAFETY: caller upholds the `ConfirmedAheadFn` contract.
        unsafe { ahead(self.world, entity, component_id, tick) }
    }

    /// Asks a confirmed-value source whether it records a change for
    /// `component` on `entity` after `after`, up to `until`, using this query's
    /// world access.
    ///
    /// # Safety
    ///
    /// `changed` must obey the [`ConfirmedChangedFn`] contract — read-only
    /// world access.
    pub(super) unsafe fn confirmed_changed(
        &self,
        changed: ConfirmedChangedFn,
        entity: Entity,
        component_id: ComponentId,
        after: RepliconTick,
        until: RepliconTick,
    ) -> bool {
        // SAFETY: caller upholds the `ConfirmedChangedFn` contract.
        unsafe { changed(self.world, entity, component_id, after, until) }
    }

    /// Asks a confirmed-value source whether `entity` is present at `tick`,
    /// using this query's world access.
    ///
    /// # Safety
    ///
    /// `present` must obey the [`ConfirmedPresentFn`] contract — read-only
    /// world access.
    pub(super) unsafe fn confirmed_present(
        &self,
        present: ConfirmedPresentFn,
        entity: Entity,
        tick: RepliconTick,
    ) -> bool {
        // SAFETY: caller upholds the `ConfirmedPresentFn` contract.
        unsafe { present(self.world, entity, tick) }
    }
}

unsafe impl SystemParam for ReplicationQuery<'_, '_> {
    type State = ReplicationQueryState;
    type Item<'w, 's> = ReplicationQuery<'w, 's>;

    fn init_state(world: &mut World) -> Self::State {
        let mut replicated_access = FilteredAccess::default();

        let marker_id = world.register_component::<Replicated>();
        replicated_access.add_component_read(marker_id);

        let rules = world.resource::<ReplicationRules>();
        debug!("initializing with {} replication rules", rules.len());
        for rule in rules.iter() {
            for component in &rule.components {
                replicated_access
                    .access_mut()
                    .add_component_read(component.id);
            }
        }

        let mut source_access = FilteredAccess::matches_everything();
        let declare_reads = world
            .resource_mut::<ConfirmedReplicationSource>()
            .latch_reads();
        declare_reads(world, source_access.access_mut());

        Self::State {
            replicated_access,
            source_access,
        }
    }

    fn init_access(
        state: &Self::State,
        system_meta: &mut SystemMeta,
        component_access_set: &mut FilteredAccessSet,
        _world: &mut World,
    ) {
        for access in [&state.replicated_access, &state.source_access] {
            let conflicts = component_access_set.get_conflicts_single(access);
            if !conflicts.is_empty() {
                panic!(
                    "replicated and confirmed-source components in system `{}` shouldn't be in conflict with other system parameters",
                    system_meta.name(),
                );
            }
        }

        component_access_set.add(state.replicated_access.clone());
        component_access_set.add(state.source_access.clone());
    }

    unsafe fn get_param<'world, 'state>(
        state: &'state mut Self::State,
        _system_meta: &SystemMeta,
        world: UnsafeWorldCell<'world>,
        _change_tick: Tick,
    ) -> Self::Item<'world, 'state> {
        ReplicationQuery { world, state }
    }
}

unsafe impl ReadOnlySystemParam for ReplicationQuery<'_, '_> {}

/// The replication systems' declared access.
pub(crate) struct ReplicationQueryState {
    /// The replicated components, on [`Replicated`] entities.
    replicated_access: FilteredAccess,
    /// The confirmed source's reads, on every entity.
    source_access: FilteredAccess,
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};
    use test_log::test;

    use super::*;
    use crate::shared::replication::registry::ReplicationRegistry;

    #[test]
    #[should_panic]
    fn query_after() {
        let mut app = App::new();
        app.insert_resource(ConfirmedReplicationSource::unset())
            .init_resource::<ReplicationRegistry>()
            .init_resource::<ProtocolHasher>()
            .init_resource::<ReplicationRules>()
            .replicate::<Test>()
            .add_systems(Update, |_: ReplicationQuery, _: Query<&mut Test>| {});

        app.update();
    }

    #[test]
    #[should_panic]
    fn query_before() {
        let mut app = App::new();
        app.insert_resource(ConfirmedReplicationSource::unset())
            .init_resource::<ReplicationRegistry>()
            .init_resource::<ProtocolHasher>()
            .init_resource::<ReplicationRules>()
            .replicate::<Test>()
            .add_systems(Update, |_: Query<&mut Test>, _: ReplicationQuery| {});

        app.update();
    }

    #[test]
    fn readonly_query() {
        let mut app = App::new();
        app.insert_resource(ConfirmedReplicationSource::unset())
            .init_resource::<ReplicationRules>()
            .init_resource::<ProtocolHasher>()
            .init_resource::<ReplicationRegistry>()
            .replicate::<Test>()
            .add_systems(Update, |_: ReplicationQuery, _: Query<&Test>| {});

        app.update();
    }

    #[test]
    fn query_on_entities_not_replicated() {
        let mut app = App::new();
        app.insert_resource(ConfirmedReplicationSource::unset())
            .init_resource::<ReplicationRegistry>()
            .init_resource::<ProtocolHasher>()
            .init_resource::<ReplicationRules>()
            .replicate::<Test>()
            .add_systems(
                Update,
                |_: ReplicationQuery, _: Query<&mut Test, Without<Replicated>>| {},
            );

        app.update();
    }

    #[test]
    fn source_readonly_query_on_entities_not_replicated() {
        let mut app = App::new();
        app.insert_resource(ConfirmedReplicationSource::unset())
            .init_resource::<ReplicationRules>()
            .add_systems(
                Update,
                |_: ReplicationQuery, _: Query<&History, Without<Replicated>>| {},
            );
        install_history_source(app.world_mut());

        app.update();
    }

    #[test]
    fn not_replicated() {
        let mut app = App::new();
        app.insert_resource(ConfirmedReplicationSource::unset())
            .init_resource::<ReplicationRules>()
            .add_systems(Update, |_: ReplicationQuery, _: Query<&mut Test>| {});

        app.update();
    }

    #[test]
    #[should_panic(expected = "History in a way that conflicts")]
    fn source_read_in_conflict() {
        let mut app = App::new();
        app.insert_resource(ConfirmedReplicationSource::unset())
            .init_resource::<ReplicationRules>()
            .add_systems(Update, |_: ReplicationQuery, _: Query<&mut History>| {});
        install_history_source(app.world_mut());

        app.update();
    }

    #[test]
    #[should_panic]
    fn query_on_entities_another_rule_skips() {
        let mut app = App::new();
        app.insert_resource(ConfirmedReplicationSource::unset())
            .init_resource::<ReplicationRegistry>()
            .init_resource::<ProtocolHasher>()
            .init_resource::<ReplicationRules>()
            .replicate::<Test>()
            .replicate::<Other>()
            .add_systems(
                Update,
                |_: ReplicationQuery, _: Query<&mut Test, Without<Other>>| {},
            );

        app.update();
    }

    #[test]
    #[should_panic(expected = "History in a way that conflicts")]
    fn source_read_on_entities_without_a_replicated_component() {
        let mut app = App::new();
        app.insert_resource(ConfirmedReplicationSource::unset())
            .init_resource::<ReplicationRegistry>()
            .init_resource::<ProtocolHasher>()
            .init_resource::<ReplicationRules>()
            .replicate::<Test>()
            .add_systems(
                Update,
                |_: ReplicationQuery, _: Query<&mut History, Without<Test>>| {},
            );
        install_history_source(app.world_mut());

        app.update();
    }

    #[test]
    #[should_panic(expected = "History in a way that conflicts")]
    fn source_read_on_entities_not_replicated() {
        let mut app = App::new();
        app.insert_resource(ConfirmedReplicationSource::unset())
            .init_resource::<ReplicationRules>()
            .add_systems(
                Update,
                |_: ReplicationQuery, _: Query<&mut History, Without<Replicated>>| {},
            );
        install_history_source(app.world_mut());

        app.update();
    }

    #[test]
    #[should_panic(expected = "shouldn't be in conflict")]
    fn source_read_on_entities_not_replicated_before() {
        let mut app = App::new();
        app.insert_resource(ConfirmedReplicationSource::unset())
            .init_resource::<ReplicationRules>()
            .add_systems(
                Update,
                |_: Query<&mut History, Without<Replicated>>, _: ReplicationQuery| {},
            );
        install_history_source(app.world_mut());

        app.update();
    }

    #[test]
    #[should_panic(expected = "before the replication systems initialize")]
    fn source_installed_after_initialization() {
        let mut app = App::new();
        app.insert_resource(ConfirmedReplicationSource::unset())
            .init_resource::<ReplicationRules>()
            .add_systems(Update, |_: ReplicationQuery| {});
        app.update();

        install_history_source(app.world_mut());
    }

    fn install_history_source(world: &mut World) {
        let mut source = world.resource_mut::<ConfirmedReplicationSource>();
        // SAFETY: the lookups read nothing; `History` is declared for the conflict tests to catch.
        unsafe { source.set::<History>(live, nothing_ahead, unchanged, present) };
    }

    unsafe fn live<'w>(
        _: UnsafeWorldCell<'w>,
        _: Entity,
        _: ComponentId,
        _: RepliconTick,
    ) -> ConfirmedLookup<'w> {
        ConfirmedLookup::Live
    }

    unsafe fn nothing_ahead(
        _: UnsafeWorldCell,
        _: Entity,
        _: ComponentId,
        _: RepliconTick,
    ) -> ConfirmedAhead {
        ConfirmedAhead::default()
    }

    unsafe fn unchanged(
        _: UnsafeWorldCell,
        _: Entity,
        _: ComponentId,
        _: RepliconTick,
        _: RepliconTick,
    ) -> bool {
        false
    }

    unsafe fn present(_: UnsafeWorldCell, _: Entity, _: RepliconTick) -> bool {
        true
    }

    #[derive(Component, Serialize, Deserialize)]
    struct Test;

    #[derive(Component, Serialize, Deserialize)]
    struct Other;

    #[derive(Component)]
    struct History;
}
