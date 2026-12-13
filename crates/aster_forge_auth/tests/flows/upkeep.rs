//! The account flows' upkeep (#706): one run removes what the auth domain lets expire. Here, a
//! registration never activated within its window goes, through the same removal as
//! `delete_unactivated`, and the run reports what it deleted.

use std::sync::Arc;

use aster_forge_config::system::SyncRuntimeConfig;
use aster_forge_tasks::{ScheduledRunOutcome, UpkeepInterval, UpkeepSettings};

use super::admin::sessions;
use super::registration::{find, registered};
use super::*;

aster_forge_config::define_config_registry! {
    static REGISTRY: ConfigRegistry<Product> = [Upkeep];
}

aster_forge_config::define_config_group! {
    group Upkeep: ConfigGroup<Product>;
    const INTERVAL: UpkeepInterval = ("upkeep_interval_secs", UpkeepInterval::secs::<3600>);
}

/// One run of the account flows' upkeep with `flows`, as the product's leased group runs it.
pub(super) async fn run_upkeep(world: &World, flows: &AccountFlows<Hooks>) -> ScheduledRunOutcome {
    let sessions = sessions(world).await;
    let config: Arc<SyncRuntimeConfig<Product>> =
        SyncRuntimeConfig::load_at_startup(Vec::new()).into_config();
    (flows
        .upkeep(&sessions, &UpkeepSettings::new(config, &INTERVAL))
        .run)()
    .await
}

/// Before the registration window ends the run removes no registration; once it has ended, the
/// run removes it and its name, and says so.
pub(super) async fn the_account_upkeep_removes_an_expired_registration(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    let (flows, _worker) = world.flows();
    let sessions = sessions(&world).await;
    let config: Arc<SyncRuntimeConfig<Product>> =
        SyncRuntimeConfig::load_at_startup(Vec::new()).into_config();
    let upkeep = flows.upkeep(&sessions, &UpkeepSettings::new(config, &INTERVAL));
    assert_eq!(upkeep.name.as_str(), "com.astercosm.forge.auth.upkeep");

    world.clock.set(at(T0 + 3599));
    let early = (upkeep.run)().await;
    assert!(
        !matches!(&early, ScheduledRunOutcome::Worked { summary } if summary.contains("unactivated")),
        "{early:?}"
    );
    assert!(find(&world, "alice").await.is_some());

    world.clock.set(at(T0 + 3600));
    let ScheduledRunOutcome::Worked { summary } = (upkeep.run)().await else {
        panic!("the run removes the registration");
    };
    assert!(
        summary.contains("deleted 1 unactivated registrations and their names"),
        "{summary}"
    );
    assert!(find(&world, "alice").await.is_none(), "alice is removed");

    world.db.close().await.expect("close");
    database.cleanup().await;
}
