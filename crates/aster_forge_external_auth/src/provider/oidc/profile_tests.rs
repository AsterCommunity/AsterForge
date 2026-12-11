//! What an ID token's `email_verified` claim makes of a profile: only an explicit `true` is
//! [`EmailVerification::Verified`].

use chrono::{DateTime, TimeDelta};
use openidconnect::core::{CoreGenderClaim, CoreIdTokenClaims};
use openidconnect::{
    Audience, EmptyAdditionalClaims, EndUserEmail, IssuerUrl, StandardClaims, SubjectIdentifier,
};

use super::profile_from_id_token;
use crate::flow::EmailVerification;

fn claims(email_verified: Option<bool>) -> CoreIdTokenClaims {
    let standard =
        StandardClaims::<CoreGenderClaim>::new(SubjectIdentifier::new("subject-1".to_owned()))
            .set_email(Some(EndUserEmail::new("alice@example.com".to_owned())))
            .set_email_verified(email_verified);
    let issued = DateTime::UNIX_EPOCH;
    CoreIdTokenClaims::new(
        IssuerUrl::new("https://idp.example".to_owned()).unwrap(),
        vec![Audience::new("client".to_owned())],
        issued.checked_add_signed(TimeDelta::minutes(5)).unwrap(),
        issued,
        standard,
        EmptyAdditionalClaims {},
    )
}

#[test]
fn only_an_explicit_true_claim_is_verified() {
    for (claim, expected) in [
        (Some(true), EmailVerification::Verified),
        (Some(false), EmailVerification::Unverified),
        (None, EmailVerification::Unverified),
    ] {
        let profile = profile_from_id_token(&claims(claim)).unwrap();
        assert_eq!(
            profile.email_verification, expected,
            "email_verified {claim:?}"
        );
        assert_eq!(profile.email.as_deref(), Some("alice@example.com"));
    }
}
