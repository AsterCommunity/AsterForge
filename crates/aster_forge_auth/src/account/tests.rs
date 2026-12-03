use super::AccountId;

#[test]
fn account_ids_round_trip_and_display_as_the_product_id() {
    for id in [i64::MIN, -1, 0, 1, i64::MAX] {
        let account = AccountId::new(id);
        assert_eq!(account.get(), id);
        assert_eq!(account.to_string(), id.to_string());
    }
}
