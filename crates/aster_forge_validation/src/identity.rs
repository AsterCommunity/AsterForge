//! Who a user says they are: usernames under a product policy (`username`), login
//! identifiers, a username or an email address (`login`), and the length rule of new passwords
//! (`password`).

/// Login identifiers: a username or an email address.
pub mod login;
/// The length rule of new passwords, in NFC code points.
pub mod password;
/// Case-insensitive usernames under a product policy.
pub mod username;
