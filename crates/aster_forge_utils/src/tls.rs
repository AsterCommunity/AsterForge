//! The TLS backend a Forge client is built with, for the crates whose library can choose one per
//! client or transport (`aster_forge_http` through reqwest, `aster_forge_mail` through lettre).
//!
//! The rule (#166): rustls is the default; native TLS is used only when the product chooses it,
//! by compiling only the native backend or by naming [`TlsBackend::Native`]. With both backends
//! compiled in (Cargo feature unification can do that), a client built without a choice is a
//! typed error, never a silent pick. Each crate states which backends it compiled and resolves the
//! choice with [`resolve_tls_backend`], so every crate applies the same rule.
//!
//! [`TlsBackend`] names both backends in every build. A crate refuses a backend it was not built
//! with ([`TlsBackendChoiceError::NotCompiled`]), mapped to its own typed error.

use std::fmt;

/// A TLS implementation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TlsBackend {
    /// rustls.
    Rustls,
    /// The platform's native TLS implementation (`OpenSSL`, Secure Transport, `SChannel`).
    Native,
}

impl TlsBackend {
    /// The Cargo feature that compiles this backend into a Forge crate: `rustls` or `native-tls`.
    #[must_use]
    pub const fn feature(self) -> &'static str {
        match self {
            Self::Rustls => "rustls",
            Self::Native => "native-tls",
        }
    }
}

impl fmt::Display for TlsBackend {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.feature())
    }
}

/// Why [`resolve_tls_backend`] resolved no backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TlsBackendChoiceError {
    /// Both backends are compiled in and none was chosen. Forge does not pick one: native TLS is
    /// never an implicit default.
    #[error("both TLS backends are compiled in (rustls and native-tls) and none was chosen")]
    NotChosen,
    /// The chosen backend is not compiled into the crate.
    #[error(
        "the {backend} TLS backend was chosen but is not compiled in (enable the `{backend}` feature)"
    )]
    NotCompiled {
        /// The chosen backend.
        backend: TlsBackend,
    },
}

/// The backend a client uses: the explicit `chosen` one if it is `compiled`, otherwise the only
/// compiled backend; `None` when the crate compiled no TLS backend and none was chosen (plaintext
/// only).
///
/// # Errors
///
/// [`TlsBackendChoiceError::NotCompiled`] when `chosen` is not in `compiled`, and
/// [`TlsBackendChoiceError::NotChosen`] when nothing was chosen and more than one backend is
/// compiled.
pub fn resolve_tls_backend(
    chosen: Option<TlsBackend>,
    compiled: &[TlsBackend],
) -> Result<Option<TlsBackend>, TlsBackendChoiceError> {
    match (chosen, compiled) {
        (Some(backend), _) if compiled.contains(&backend) => Ok(Some(backend)),
        (Some(backend), _) => Err(TlsBackendChoiceError::NotCompiled { backend }),
        (None, []) => Ok(None),
        (None, [only]) => Ok(Some(*only)),
        (None, _) => Err(TlsBackendChoiceError::NotChosen),
    }
}

#[cfg(test)]
mod tests {
    use super::{TlsBackend, TlsBackendChoiceError, resolve_tls_backend};

    const NONE: &[TlsBackend] = &[];
    const RUSTLS: &[TlsBackend] = &[TlsBackend::Rustls];
    const NATIVE: &[TlsBackend] = &[TlsBackend::Native];
    const BOTH: &[TlsBackend] = &[TlsBackend::Rustls, TlsBackend::Native];

    #[test]
    fn without_a_choice_one_backend_resolves_none_is_plaintext_and_two_are_refused() {
        assert_eq!(resolve_tls_backend(None, NONE), Ok(None));
        assert_eq!(
            resolve_tls_backend(None, RUSTLS),
            Ok(Some(TlsBackend::Rustls))
        );
        assert_eq!(
            resolve_tls_backend(None, NATIVE),
            Ok(Some(TlsBackend::Native))
        );
        assert_eq!(
            resolve_tls_backend(None, BOTH),
            Err(TlsBackendChoiceError::NotChosen)
        );
    }

    #[test]
    fn a_choice_is_used_only_when_compiled() {
        for backend in [TlsBackend::Rustls, TlsBackend::Native] {
            assert_eq!(resolve_tls_backend(Some(backend), BOTH), Ok(Some(backend)));
            assert_eq!(
                resolve_tls_backend(Some(backend), NONE),
                Err(TlsBackendChoiceError::NotCompiled { backend })
            );
        }
        assert_eq!(
            resolve_tls_backend(Some(TlsBackend::Native), RUSTLS),
            Err(TlsBackendChoiceError::NotCompiled {
                backend: TlsBackend::Native
            })
        );
        assert_eq!(
            resolve_tls_backend(Some(TlsBackend::Rustls), NATIVE),
            Err(TlsBackendChoiceError::NotCompiled {
                backend: TlsBackend::Rustls
            })
        );
        assert_eq!(
            resolve_tls_backend(Some(TlsBackend::Native), NATIVE),
            Ok(Some(TlsBackend::Native))
        );
    }

    #[test]
    fn errors_name_the_backend_and_its_feature() {
        assert_eq!(TlsBackend::Rustls.feature(), "rustls");
        assert_eq!(TlsBackend::Native.feature(), "native-tls");
        assert_eq!(TlsBackend::Native.to_string(), "native-tls");
        assert_eq!(
            TlsBackendChoiceError::NotCompiled {
                backend: TlsBackend::Native
            }
            .to_string(),
            "the native-tls TLS backend was chosen but is not compiled in (enable the \
             `native-tls` feature)"
        );
        assert_eq!(
            TlsBackendChoiceError::NotChosen.to_string(),
            "both TLS backends are compiled in (rustls and native-tls) and none was chosen"
        );
    }
}
