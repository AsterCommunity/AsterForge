//! Settings whose rules are in their types: [`Bounded`] numbers, [`FiniteF32`] and [`Switch`]
//! (#475, #478).
//!
//! A configured value is parsed into its type where it is loaded or saved, and refused there with
//! a [`SettingError`] that names the setting and the rule, never the refused text. Code that holds
//! a value never checks it again. Forge's own settings
//! (`aster_forge_auth::tokens::TokenLifetime`, ...) and a product's are the same type with
//! different ranges:
//!
//! ```
//! use aster_forge_utils::setting::{Bounded, Bounds, CountBounds};
//!
//! /// The supersampling factor of a preview: 1 to 4.
//! enum SupersamplingBounds {}
//! impl Bounds for SupersamplingBounds {
//!     const MIN: u64 = 1;
//!     const MAX: u64 = 4;
//!     const NAME: &'static str = "preview supersampling";
//! }
//! impl CountBounds for SupersamplingBounds {}
//! type Supersampling = Bounded<SupersamplingBounds>;
//!
//! const DEFAULT: Supersampling = Supersampling::new::<2>();
//! let stored: Supersampling = " 4 ".parse()?;
//! let factor: u8 = stored.get();
//! assert_eq!((DEFAULT.get::<u8>(), factor), (2, 4));
//! assert_eq!(
//!     "5".parse::<Supersampling>().unwrap_err().to_string(),
//!     "preview supersampling must be between 1 and 4"
//! );
//! # Ok::<(), aster_forge_utils::setting::SettingError>(())
//! ```

use std::any::TypeId;
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::str::FromStr;

/// A setting's range and name, implemented by an uninhabited marker type per setting.
pub trait Bounds: 'static {
    /// The smallest value.
    const MIN: u64;
    /// The largest value.
    const MAX: u64;
    /// The setting in the unit it counts, for [`SettingError`]: `"token lifetime (seconds)"`.
    const NAME: &'static str;
}

/// A setting counted in whole seconds: built with [`Bounded::secs`], read with
/// [`Bounded::as_secs`].
pub trait DurationBounds: Bounds {}

/// A setting that counts something other than time: built with [`Bounded::new`].
pub trait CountBounds: Bounds {}

/// Any whole number from 1: for a count whose only rule is that it is positive.
#[derive(Debug)]
pub enum Positive {}

impl Bounds for Positive {
    const MIN: u64 = 1;
    const MAX: u64 = u64::MAX;
    const NAME: &'static str = "positive number";
}

impl CountBounds for Positive {}

/// Any whole number from 0.
#[derive(Debug)]
pub enum NonNegative {}

impl Bounds for NonNegative {
    const MIN: u64 = 0;
    const MAX: u64 = u64::MAX;
    const NAME: &'static str = "non-negative number";
}

impl CountBounds for NonNegative {}

/// An integer type a [`Bounded`] value can be read as ([`Bounded::get`]).
pub trait Width: Copy + sealed::Sealed {
    /// The type's largest value.
    const MAX: u64;

    /// `value`, which [`Bounded::get`] has checked fits.
    #[doc(hidden)]
    fn from_bounded(value: u64) -> Self;
}

mod sealed {
    /// Seals [`super::Width`].
    pub trait Sealed {}

    /// Seals [`super::Setting`].
    pub trait SealedSetting {}
}

/// A setting type of this module: a [`Bounded`] value, [`Switch`] or [`FiniteF32`]. Names the
/// setting [`SettingError::is_for`] asks about.
pub trait Setting: sealed::SealedSetting + 'static {}

impl<B: Bounds> sealed::SealedSetting for Bounded<B> {}
impl<B: Bounds> Setting for Bounded<B> {}
impl sealed::SealedSetting for Switch {}
impl Setting for Switch {}
impl sealed::SealedSetting for FiniteF32 {}
impl Setting for FiniteF32 {}

/// The largest `usize`, as a `u64`.
const USIZE_MAX: u64 = if usize::BITS >= u64::BITS {
    u64::MAX
} else {
    (1 << usize::BITS) - 1
};

macro_rules! width {
    ($($int:ty => $max:expr),* $(,)?) => {$(
        impl sealed::Sealed for $int {}

        impl Width for $int {
            const MAX: u64 = $max;

            fn from_bounded(value: u64) -> Self {
                <$int>::try_from(value).unwrap_or(<$int>::MAX)
            }
        }
    )*};
}

width!(
    u8 => 0xff,
    u16 => 0xffff,
    u32 => 0xffff_ffff,
    usize => USIZE_MAX,
    i16 => 0x7fff,
    i32 => 0x7fff_ffff,
    i64 => 0x7fff_ffff_ffff_ffff,
);

impl sealed::Sealed for u64 {}

impl Width for u64 {
    const MAX: u64 = u64::MAX;

    fn from_bounded(value: u64) -> Self {
        value
    }
}

/// A whole number of the setting `B`, inside `B::MIN..=B::MAX`.
///
/// - A constant is built with [`Bounded::secs`] (a duration) or [`Bounded::new`] (a count), and a
///   value out of range does not compile.
/// - A configured value is parsed ([`FromStr`]: a decimal number, surrounding whitespace ignored),
///   converted ([`TryFrom<u64>`]) or deserialized, and refused with a [`SettingError`].
/// - It is read as any integer type its range fits ([`Bounded::get`]), which the compiler checks
///   when it builds the code (not under `cargo check`):
///
/// ```compile_fail,E0080
/// use aster_forge_utils::setting::{Bounded, Positive};
///
/// let positive: Bounded<Positive> = "300".parse().unwrap();
/// // `Positive` goes up to `u64::MAX`, which a `u8` can't hold.
/// let narrow: u8 = positive.get();
/// ```
pub struct Bounded<B: Bounds>(u64, PhantomData<fn() -> B>);

impl<B: Bounds> Bounded<B> {
    /// The value, checked against the range.
    fn checked(value: u64) -> Result<Self, SettingError> {
        if value < B::MIN || value > B::MAX {
            return Err(SettingError::of::<B>(SettingProblem::OutOfRange {
                min: B::MIN,
                max: B::MAX,
            }));
        }
        Ok(Self(value, PhantomData))
    }

    /// The value, for a constant `N` the compiler has checked.
    const fn constant<const N: u64>() -> Self {
        const {
            assert!(
                B::MIN <= N && N <= B::MAX,
                "the value is outside the setting's range"
            );
        }
        Self(N, PhantomData)
    }

    /// The value as `T`, an integer type that holds every value of the range; a narrower type
    /// does not compile. The check is a constant evaluated when the call is compiled to code: a
    /// build, a test or a doctest reports it, `cargo check` does not.
    #[must_use]
    pub fn get<T: Width>(self) -> T {
        const {
            assert!(
                B::MAX <= T::MAX,
                "the setting's range does not fit the requested integer type"
            );
        }
        T::from_bounded(self.0)
    }
}

impl<B: DurationBounds> Bounded<B> {
    /// A constant of `N` seconds; a value out of range does not compile.
    #[must_use]
    pub const fn secs<const N: u64>() -> Self {
        Self::constant::<N>()
    }

    /// The value in seconds.
    #[must_use]
    pub const fn as_secs(self) -> u64 {
        self.0
    }

    /// The same duration as a setting `C` whose range holds all of `B`'s; a narrower range does
    /// not compile. For a duration that is another's value in another role: the registration
    /// window as a link's lifetime, say. A duration widens only into a duration. The check is a
    /// constant, as for [`Self::get`]: a build, a test or a doctest reports it, `cargo check` does
    /// not.
    ///
    /// ```compile_fail,E0080
    /// use aster_forge_utils::setting::{Bounded, Bounds, DurationBounds};
    ///
    /// enum Minutes {}
    /// impl Bounds for Minutes {
    ///     const MIN: u64 = 60;
    ///     const MAX: u64 = 3_600;
    ///     const NAME: &'static str = "a minute to an hour (seconds)";
    /// }
    /// impl DurationBounds for Minutes {}
    /// enum Seconds {}
    /// impl Bounds for Seconds {
    ///     const MIN: u64 = 1;
    ///     const MAX: u64 = 600;
    ///     const NAME: &'static str = "a second to ten minutes (seconds)";
    /// }
    /// impl DurationBounds for Seconds {}
    ///
    /// // An hour does not fit ten minutes.
    /// let narrowed: Bounded<Seconds> = Bounded::<Minutes>::secs::<60>().widen();
    /// ```
    #[must_use]
    pub const fn widen<C: DurationBounds>(self) -> Bounded<C> {
        const {
            assert!(
                C::MIN <= B::MIN && B::MAX <= C::MAX,
                "the setting's range does not fit the target setting's range"
            );
        }
        Bounded(self.0, PhantomData)
    }
}

impl<B: CountBounds> Bounded<B> {
    /// A constant `N`; a value out of range does not compile.
    #[must_use]
    pub const fn new<const N: u64>() -> Self {
        Self::constant::<N>()
    }
}

impl<B: Bounds> TryFrom<u64> for Bounded<B> {
    type Error = SettingError;

    fn try_from(value: u64) -> Result<Self, SettingError> {
        Self::checked(value)
    }
}

impl<B: Bounds> From<Bounded<B>> for u64 {
    fn from(value: Bounded<B>) -> Self {
        value.0
    }
}

/// A stored setting: a decimal number, surrounding whitespace ignored, as `u64` reads it: a leading
/// `+` and leading zeros are accepted (`+5`, `007`), and a number beyond `u64` is
/// [`SettingProblem::NotANumber`], not out of range.
impl<B: Bounds> FromStr for Bounded<B> {
    type Err = SettingError;

    fn from_str(value: &str) -> Result<Self, SettingError> {
        #[expect(
            clippy::map_err_ignore,
            reason = "every `ParseIntError` kind is `NotANumber` (documented above), and \
                      `SettingError` never carries the value"
        )]
        let value = value
            .trim()
            .parse::<u64>()
            .map_err(|_| SettingError::of::<B>(SettingProblem::NotANumber))?;
        Self::checked(value)
    }
}

/// The number, as [`FromStr`] reads it back.
impl<B: Bounds> fmt::Display for Bounded<B> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

impl<B: Bounds> fmt::Debug for Bounded<B> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("Bounded")
            .field(&B::NAME)
            .field(&self.0)
            .finish()
    }
}

impl<B: Bounds> Clone for Bounded<B> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<B: Bounds> Copy for Bounded<B> {}

impl<B: Bounds> PartialEq for Bounded<B> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<B: Bounds> Eq for Bounded<B> {}

impl<B: Bounds> PartialOrd for Bounded<B> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<B: Bounds> Ord for Bounded<B> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

impl<B: Bounds> Hash for Bounded<B> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

/// A number, refused outside the range while deserializing.
#[cfg(feature = "serde")]
impl<'de, B: Bounds> serde::Deserialize<'de> for Bounded<B> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::checked(u64::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

#[cfg(feature = "serde")]
impl<B: Bounds> serde::Serialize for Bounded<B> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(self.0)
    }
}

/// A finite `f32`: a stored decimal number, surrounding whitespace ignored, as `f32` reads it;
/// infinities and NaN are refused, also a number too large for `f32` (`1e39`), while one too
/// small rounds to zero (`1e-50`). Text that is not a number is [`SettingProblem::NotFinite`].
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
pub struct FiniteF32(f32);

impl FiniteF32 {
    /// The name in a [`SettingError`].
    const NAME: &'static str = "number";

    /// `value`, a constant: `const SCALE: FiniteF32 = FiniteF32::constant(11.5);`. In a `const`
    /// item (or a `const { }` block) an infinity or NaN does not compile, so a built-in default
    /// needs no runtime check:
    ///
    /// ```compile_fail,E0080
    /// use aster_forge_utils::setting::FiniteF32;
    /// const SCALE: FiniteF32 = FiniteF32::constant(f32::INFINITY);
    /// # fn main() { let _ = SCALE; }
    /// ```
    ///
    /// (a finite value compiles:)
    ///
    /// ```
    /// use aster_forge_utils::setting::FiniteF32;
    /// const SCALE: FiniteF32 = FiniteF32::constant(11.5);
    /// # fn main() { assert_eq!(SCALE.get(), 11.5); }
    /// ```
    ///
    /// # Panics
    ///
    /// When `value` is not finite: evaluated in a constant, a compile error. A value known only
    /// at run time is converted ([`TryFrom<f32>`]) or parsed instead.
    ///
    /// A call inside a `const fn` is checked only when that function runs in a constant: called at
    /// run time (a `match self` arm returning the value), it panics then, so wrap each such call
    /// in `const { }`.
    #[must_use]
    pub const fn constant(value: f32) -> Self {
        assert!(
            value.is_finite(),
            "FiniteF32::constant: the value must be finite (build it in a `const` item or `const {{ }}` block to check it when compiling)"
        );
        Self(value)
    }

    /// The value.
    #[must_use]
    pub const fn get(self) -> f32 {
        self.0
    }
}

impl TryFrom<f32> for FiniteF32 {
    type Error = SettingError;

    fn try_from(value: f32) -> Result<Self, SettingError> {
        if value.is_finite() {
            Ok(Self(value))
        } else {
            Err(SettingError::named::<Self>(
                Self::NAME,
                SettingProblem::NotFinite,
            ))
        }
    }
}

impl FromStr for FiniteF32 {
    type Err = SettingError;

    fn from_str(value: &str) -> Result<Self, SettingError> {
        #[expect(
            clippy::map_err_ignore,
            reason = "`ParseFloatError` only says the text is not a number, and `SettingError` \
                      never carries the value"
        )]
        let value = value
            .trim()
            .parse::<f32>()
            .map_err(|_| SettingError::named::<Self>(Self::NAME, SettingProblem::NotFinite))?;
        Self::try_from(value)
    }
}

/// The number, as [`FromStr`] reads it back.
impl fmt::Display for FiniteF32 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

/// An on/off setting stored in a human spelling: `true`, `1`, `yes` and `on`, or `false`, `0`,
/// `no` and `off`, in any case, surrounding whitespace ignored. It is written back as `true` or
/// `false`. A setting that accepts only `true` and `false` is a `bool`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Switch(bool);

impl Switch {
    /// The name in a [`SettingError`].
    const NAME: &'static str = "on/off setting";

    /// Whether it is on.
    #[must_use]
    pub const fn get(self) -> bool {
        self.0
    }
}

impl From<bool> for Switch {
    fn from(value: bool) -> Self {
        Self(value)
    }
}

impl From<Switch> for bool {
    fn from(value: Switch) -> Self {
        value.0
    }
}

impl FromStr for Switch {
    type Err = SettingError;

    fn from_str(value: &str) -> Result<Self, SettingError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(Self(true)),
            "false" | "0" | "no" | "off" => Ok(Self(false)),
            _ => Err(SettingError::named::<Self>(
                Self::NAME,
                SettingProblem::NotASwitch,
            )),
        }
    }
}

/// `true` or `false`.
impl fmt::Display for Switch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

/// Why a [`SettingError`] refused a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingProblem {
    /// The number is outside the setting's range.
    OutOfRange {
        /// The smallest allowed value.
        min: u64,
        /// The largest allowed value.
        max: u64,
    },
    /// The text is not a whole number that fits 64 bits.
    NotANumber,
    /// The text is not a finite number.
    NotFinite,
    /// The text is not an on/off spelling [`Switch`] reads.
    NotASwitch,
}

impl fmt::Display for SettingProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfRange { min, max } => write!(formatter, "must be between {min} and {max}"),
            Self::NotANumber => formatter.write_str("must be a whole number"),
            Self::NotFinite => formatter.write_str("must be a finite number"),
            Self::NotASwitch => {
                formatter.write_str("must be one of true, false, 1, 0, yes, no, on or off")
            }
        }
    }
}

/// A value refused by its setting's rule. Its `Display` names the setting and the rule, never the
/// refused text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{setting} {problem}")]
pub struct SettingError {
    setting: &'static str,
    of: TypeId,
    problem: SettingProblem,
}

impl SettingError {
    /// A refusal of a value of the setting `B`.
    fn of<B: Bounds>(problem: SettingProblem) -> Self {
        Self::named::<Bounded<B>>(B::NAME, problem)
    }

    /// A refusal of a value of `T`, named `setting`.
    fn named<T: Setting>(setting: &'static str, problem: SettingProblem) -> Self {
        Self {
            setting,
            of: TypeId::of::<T>(),
            problem,
        }
    }

    /// The refused setting's name, for messages: [`Bounds::NAME`].
    #[must_use]
    pub const fn setting(&self) -> &'static str {
        self.setting
    }

    /// Whether this refused a value of `S`, such as `aster_forge_auth::tokens::TokenLifetime` or
    /// [`Switch`]: the typed way to branch on which setting failed.
    #[must_use]
    pub fn is_for<S: Setting>(&self) -> bool {
        self.of == TypeId::of::<S>()
    }

    /// Why it was refused.
    #[must_use]
    pub const fn problem(&self) -> SettingProblem {
        self.problem
    }
}

#[cfg(test)]
mod tests;
