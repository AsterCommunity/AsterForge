//! The attempt budget, injected write faults and Redis fallbacks.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::*;

/// With the budget spent, a valid code is `Limited` and the store is not touched: the same code
/// (TOTP step and recovery code) is still accepted once the budget refills. Scopes keep budgets
/// apart. And with both tables dropped, a limited attempt still answers: it never queries.
pub(super) async fn an_exhausted_budget_never_touches_the_store(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let secret = enrol(&db, &store, ALICE, &clock).await;
    let codes = enrol!(store, &db, ALICE, |held| store
        .replace_recovery_codes_in(held, RecoveryCodeCount::new::<2>()))
    .expect("codes");
    let recovery = codes.codes()[0].to_owned();

    // The budget's own clock, so refilling it does not move the TOTP window.
    let budget_clock = TestClock::at(T0);
    let cache = memory();
    let login = budget_on(
        cache.clone(),
        &budget_clock,
        2,
        60,
        "com.example.test.mfa-login",
    )
    .await;
    let sensitive = budget_on(
        cache,
        &budget_clock,
        2,
        60,
        "com.example.test.mfa-sensitive",
    )
    .await;
    clock.set(T0 + 2 * STEP);
    let code = code_at(&secret, clock.now());
    let wrong = wrong_code(&secret_bytes(&secret), clock.now());
    for _ in 0..2 {
        assert_eq!(
            verify(&db, &store, ALICE, &login, &wrong).await,
            SecondFactorOutcome::Rejected
        );
    }
    assert_eq!(
        verify(&db, &store, ALICE, &login, &code).await,
        SecondFactorOutcome::Limited {
            retry_after: Duration::from_mins(1)
        }
    );
    assert_eq!(
        use_code(&db, &store, ALICE, &login, &recovery).await,
        SecondFactorOutcome::Limited {
            retry_after: Duration::from_mins(1)
        }
    );
    assert_eq!(
        store
            .status(ALICE)
            .await
            .expect("status")
            .recovery_codes_remaining,
        2,
        "the limited attempt spent nothing"
    );
    // Another account and another scope have their own budgets.
    assert_eq!(
        verify(&db, &store, BOB, &login, &wrong).await,
        SecondFactorOutcome::Rejected
    );
    assert_eq!(
        use_code(&db, &store, ALICE, &sensitive, "AAAA-AAAA-AAAA-AAAA").await,
        SecondFactorOutcome::Rejected
    );
    // Refilled: the code the limited attempt carried is still unspent.
    budget_clock.advance(60);
    assert_eq!(
        verify(&db, &store, ALICE, &login, &code).await,
        SecondFactorOutcome::Accepted
    );
    budget_clock.advance(60);
    assert_eq!(
        use_code(&db, &store, ALICE, &login, &recovery).await,
        SecondFactorOutcome::Accepted
    );

    // The two refills are spent again. Take the tables away: a limited attempt does not query.
    execute(&db, &format!("DROP TABLE {RECOVERY_TABLE}")).await;
    execute(&db, &format!("DROP TABLE {TOTP_TABLE}")).await;
    assert_eq!(
        verify(&db, &store, ALICE, &login, &code).await,
        SecondFactorOutcome::Limited {
            retry_after: Duration::from_mins(1)
        }
    );
    assert_eq!(
        use_code(&db, &store, ALICE, &login, &recovery).await,
        SecondFactorOutcome::Limited {
            retry_after: Duration::from_mins(1)
        }
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A full bucket map refuses a new account's budget: not admitted, as an error, and the store is
/// not touched (the tables are gone). Neither account has a factor, so any code is `Rejected`.
pub(super) async fn a_full_budget_map_is_not_admitted(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let cache: Arc<dyn CacheBackend> = Arc::new(
        MemoryCache::new(60, CacheMetrics::disabled()).with_gcra_capacity(NonZeroUsize::MIN),
    );
    let budget = budget_on(cache, &clock, 5, 60, "com.example.test.mfa-login").await;
    assert_eq!(
        verify(&db, &store, ALICE, &budget, "000000").await,
        SecondFactorOutcome::Rejected
    );
    execute(&db, &format!("DROP TABLE {TOTP_TABLE}")).await;
    let error = check(&db, &store, BOB, &budget, SecondFactorInput::Totp("000000"))
        .await
        .expect_err("the map is full");
    assert!(
        matches!(
            error,
            MfaStoreError::Budget(SecondFactorBudgetError::CapacityExhausted)
        ),
        "{error:?}"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A fault injected with a trigger that fires only once the operation's earlier write has
/// happened, so a test that sees the fault knows that write came first; if the earlier write had
/// not happened, nothing fails and the test's `expect_err` reports it.
#[derive(Clone, Copy)]
enum Fault {
    /// Inserting a recovery code fails once none of the account's old codes is left (the
    /// replacement's delete ran).
    CodeInsertAfterOldCodesDeleted,
    /// Deleting a recovery code fails once the account's TOTP factor row is gone (the account
    /// delete's first statement ran).
    CodeDeleteAfterFactorDeleted,
}

/// Installs `fault` the way each backend raises from a trigger.
async fn inject_fault(db: &DatabaseConnection, fault: Fault) {
    let (name, event, row, precondition) = match fault {
        Fault::CodeInsertAfterOldCodesDeleted => (
            "forge_fault_code_insert",
            "INSERT",
            "NEW",
            format!(
                "(SELECT COUNT(*) FROM {RECOVERY_TABLE} WHERE account_id = NEW.account_id) = 0"
            ),
        ),
        Fault::CodeDeleteAfterFactorDeleted => (
            "forge_fault_code_delete",
            "DELETE",
            "OLD",
            format!("(SELECT COUNT(*) FROM {TOTP_TABLE} WHERE account_id = OLD.account_id) = 0"),
        ),
    };
    match db.get_database_backend() {
        DatabaseBackend::Sqlite => {
            execute(
                db,
                &format!(
                    "CREATE TRIGGER {name} BEFORE {event} ON {RECOVERY_TABLE} \
                     WHEN {precondition} BEGIN SELECT RAISE(ABORT, 'injected fault'); END"
                ),
            )
            .await;
        }
        DatabaseBackend::Postgres => {
            execute(
                db,
                &format!(
                    "CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                     IF {precondition} THEN RAISE EXCEPTION 'injected fault'; END IF; \
                     RETURN {row}; END $$"
                ),
            )
            .await;
            execute(
                db,
                &format!(
                    "CREATE TRIGGER {name} BEFORE {event} ON {RECOVERY_TABLE} \
                     FOR EACH ROW EXECUTE FUNCTION {name}()"
                ),
            )
            .await;
        }
        DatabaseBackend::MySql => {
            // `CREATE TRIGGER` is outside `MySQL`'s prepared-statement protocol.
            db.execute_unprepared_sql(
                &format!(
                    "CREATE TRIGGER {name} BEFORE {event} ON {RECOVERY_TABLE} FOR EACH ROW \
                     BEGIN IF {precondition} THEN \
                     SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'injected fault'; END IF; END"
                ),
                None,
            )
            .await
            .expect("trigger");
        }
        other => panic!("no fault injection for {other:?}"),
    }
}

/// A store error part-way through a write is rolled back with everything before it, when the
/// caller's transaction returns the error as products do (`in_txn!`): replacing recovery codes
/// deletes the old ones before its insert fails, and deleting an account removes the TOTP factor
/// before the recovery-code delete fails. Each fault fires only after that first write (`Fault`),
/// so the first write did happen. Afterwards the old codes and the factor still work. A helper
/// that committed on a store error would keep the first write and fail here.
pub(super) async fn a_failed_write_rolls_back_its_earlier_writes(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let budget = ample().await;
    let secret = enrol(&db, &store, ALICE, &clock).await;
    let codes = enrol!(store, &db, ALICE, |held| store
        .replace_recovery_codes_in(held, RecoveryCodeCount::new::<3>()))
    .expect("codes");

    inject_fault(&db, Fault::CodeInsertAfterOldCodesDeleted).await;
    let error = enrol!(store, &db, ALICE, |held| store
        .replace_recovery_codes_in(held, RecoveryCodeCount::new::<3>()))
    .expect_err("the insert fails after the delete");
    assert!(matches!(error, MfaStoreError::Database(_)), "{error:?}");
    assert_eq!(
        use_code(&db, &store, ALICE, &budget, codes.codes()[0]).await,
        SecondFactorOutcome::Accepted,
        "the old codes survived the failed replacement"
    );

    inject_fault(&db, Fault::CodeDeleteAfterFactorDeleted).await;
    let error = in_txn!(store, &db, ALICE, |auth| store.delete_account_in(auth))
        .expect_err("the recovery-code delete fails after the factor delete");
    assert!(matches!(error, MfaStoreError::Database(_)), "{error:?}");
    clock.set(T0 + 2 * STEP);
    assert_eq!(
        verify(&db, &store, ALICE, &budget, &code_at(&secret, clock.now())).await,
        SecondFactorOutcome::Accepted,
        "the factor survived the failed delete"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A cache whose shared store (Redis) is down, deciding as `RedisCache` does during an outage:
/// `Local` decides with this instance's bucket (here a memory cache), `Refuse` is `Unavailable`.
struct RedisDown {
    local: MemoryCache,
}

#[async_trait::async_trait]
impl CacheBackend for RedisDown {
    fn backend_name(&self) -> &'static str {
        "redis-down"
    }
    fn scope(&self) -> aster_forge_cache::CacheScope {
        aster_forge_cache::CacheScope::Shared
    }

    async fn health_check(&self) -> aster_forge_cache::Result<()> {
        Ok(())
    }

    async fn get_bytes(&self, _key: &str) -> Option<Vec<u8>> {
        None
    }

    async fn take_bytes(&self, _key: &str) -> Option<Vec<u8>> {
        None
    }

    async fn set_bytes(&self, _key: &str, _value: Vec<u8>, _ttl_secs: Option<u64>) {}

    async fn set_bytes_if_absent(
        &self,
        _key: &str,
        _value: Vec<u8>,
        _ttl_secs: Option<u64>,
    ) -> aster_forge_cache::SetIfAbsent {
        aster_forge_cache::SetIfAbsent::NotClaimed
    }

    async fn increment(&self, _key: &str, _delta: u64, _ttl_secs: Option<u64>) -> Option<u64> {
        None
    }

    async fn check_gcra_support(
        &self,
        _eviction: RedisEvictionPolicy,
    ) -> Result<(), aster_forge_cache::GcraStartupError> {
        Ok(())
    }

    async fn gcra_acquire(
        &self,
        ready: &aster_forge_cache::GcraReady,
        key: &str,
        limit: aster_forge_cache::GcraLimit,
        clock: &dyn TimeSource,
        fallback: GcraFallback,
    ) -> Result<aster_forge_cache::GcraOutcome, aster_forge_cache::GcraError> {
        match fallback {
            GcraFallback::Local => {
                let local = self
                    .local
                    .gcra_acquire(ready, key, limit, clock, fallback)
                    .await?;
                Ok(aster_forge_cache::GcraOutcome::new(
                    local.decision(),
                    aster_forge_cache::GcraSource::LocalFallback,
                ))
            }
            GcraFallback::Refuse => Err(aster_forge_cache::GcraError::Unavailable),
        }
    }

    async fn delete(&self, _key: &str) {}

    async fn lookup_in_group(
        &self,
        _group: &aster_forge_cache::CacheGroup,
        _leaf: &str,
    ) -> aster_forge_cache::GroupLookup {
        aster_forge_cache::GroupLookup::uncached()
    }
    async fn fill_in_group(
        &self,
        _fill: aster_forge_cache::GroupFill,
        _value: Vec<u8>,
        _ttl_secs: Option<u64>,
    ) -> aster_forge_cache::FillOutcome {
        aster_forge_cache::FillOutcome::NotStored
    }
    async fn delete_in_group(&self, _group: &aster_forge_cache::CacheGroup, _leaves: &[&str]) {}
    async fn invalidate_group(&self, _group: &aster_forge_cache::CacheGroup) {}
}

/// While Redis is down, the budget applies the fallback the product chose: `Local` keeps checking
/// against this instance's bucket (codes verify, and the local budget limits), `Refuse` admits
/// nothing (`Budget(NoDecision(Unavailable))`, the store untouched, so the code still verifies
/// once Redis is back).
pub(super) async fn each_budget_fallback_applies_while_redis_is_down(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let secret = enrol(&db, &store, ALICE, &clock).await;
    let down = |fallback| {
        let clock = clock.clone();
        async move {
            let cache: Arc<dyn CacheBackend> = Arc::new(RedisDown {
                local: MemoryCache::new(60, CacheMetrics::disabled()),
            });
            let limiter = GcraLimiter::new(cache, RedisEvictionPolicy::RequireNoEviction, clock)
                .await
                .expect("checks pass");
            SecondFactorBudget::new(
                limiter,
                GcraLimitConfig::new(NonZeroU64::new(60).expect("s"), NonZeroU32::MIN)
                    .expect("limit"),
                ReverseDns::new("com.example.test.mfa-login"),
                fallback,
            )
        }
    };

    clock.set(T0 + 2 * STEP);
    let code = code_at(&secret, clock.now());
    let refusing = down(GcraFallback::Refuse).await;
    let error = check(
        &db,
        &store,
        ALICE,
        &refusing,
        SecondFactorInput::Totp(&code),
    )
    .await
    .expect_err("Refuse admits nothing while Redis is down");
    assert!(
        matches!(
            error,
            MfaStoreError::Budget(SecondFactorBudgetError::NoDecision(
                aster_forge_cache::GcraError::Unavailable
            ))
        ),
        "{error:?}"
    );

    let local = down(GcraFallback::Local).await;
    assert_eq!(
        verify(&db, &store, ALICE, &local, &code).await,
        SecondFactorOutcome::Accepted,
        "Local checks, and the refused attempt spent nothing"
    );
    assert!(
        matches!(
            verify(&db, &store, ALICE, &local, &code).await,
            SecondFactorOutcome::Limited { .. }
        ),
        "the local bucket (burst 1) limits"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
