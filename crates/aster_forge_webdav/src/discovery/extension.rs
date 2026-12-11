//! Typed `WebDAV` RFC extension packages and their static discovery descriptors.

use crate::discovery::capability::DavResourceState;
use crate::wire::request::{DavMethod, DavMethodSet};

mod catalog;
mod protocol;

use catalog::DESCRIPTORS;
pub use protocol::{DavLiveProperty, DavReportType};

/// Closed set of RFC extension packages understood by the protocol engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DavExtensionPackage {
    /// RFC 3744 access control.
    AccessControl,
    /// RFC 3253 section 3 version-control.
    VersionControl,
    /// RFC 3253 section 4 checkout-in-place.
    CheckoutInPlace,
    /// RFC 3253 section 5 version-history.
    VersionHistory,
    /// RFC 3253 section 6 workspace.
    Workspace,
    /// RFC 3253 section 7 update.
    Update,
    /// RFC 3253 section 8 label.
    Label,
    /// RFC 3253 section 9 working-resource.
    WorkingResource,
    /// RFC 3253 section 11 merge.
    Merge,
    /// RFC 3253 section 12 baseline.
    Baseline,
    /// RFC 3253 section 13 activity.
    Activity,
    /// RFC 3253 section 14 version-controlled-collection.
    VersionControlledCollection,
    /// RFC 5323 DASL SEARCH.
    Search,
    /// RFC 4331 quota.
    Quota,
    /// RFC 6578 collection synchronization.
    CollectionSync,
    /// RFC 5689 extended MKCOL.
    ExtendedMkcol,
    /// RFC 5397 current principal discovery.
    CurrentPrincipal,
    /// RFC 3648 ordered collections.
    OrderedCollections,
    /// RFC 4437 redirect references.
    RedirectReferences,
    /// RFC 5842 bindings.
    Bindings,
    /// RFC 5995 POST-based member creation.
    AddMember,
    /// RFC 8144 Prefer handling.
    Prefer,
}

impl DavExtensionPackage {
    /// Packages in canonical discovery and validation order.
    pub const ALL: [Self; 22] = [
        Self::AccessControl,
        Self::VersionControl,
        Self::CheckoutInPlace,
        Self::VersionHistory,
        Self::Workspace,
        Self::Update,
        Self::Label,
        Self::WorkingResource,
        Self::Merge,
        Self::Baseline,
        Self::Activity,
        Self::VersionControlledCollection,
        Self::Search,
        Self::Quota,
        Self::CollectionSync,
        Self::ExtendedMkcol,
        Self::CurrentPrincipal,
        Self::OrderedCollections,
        Self::RedirectReferences,
        Self::Bindings,
        Self::AddMember,
        Self::Prefer,
    ];

    const fn index(self) -> u32 {
        match self {
            Self::AccessControl => 0,
            Self::VersionControl => 1,
            Self::CheckoutInPlace => 2,
            Self::VersionHistory => 3,
            Self::Workspace => 4,
            Self::Update => 5,
            Self::Label => 6,
            Self::WorkingResource => 7,
            Self::Merge => 8,
            Self::Baseline => 9,
            Self::Activity => 10,
            Self::VersionControlledCollection => 11,
            Self::Search => 12,
            Self::Quota => 13,
            Self::CollectionSync => 14,
            Self::ExtendedMkcol => 15,
            Self::CurrentPrincipal => 16,
            Self::OrderedCollections => 17,
            Self::RedirectReferences => 18,
            Self::Bindings => 19,
            Self::AddMember => 20,
            Self::Prefer => 21,
        }
    }

    /// Returns the static RFC descriptor for this package.
    #[must_use]
    #[expect(
        clippy::indexing_slicing,
        reason = "the const assertion below proves that every package's `index` names its own \
                  entry of `DESCRIPTORS`"
    )]
    pub const fn descriptor(self) -> &'static DavExtensionDescriptor {
        &DESCRIPTORS[self.index() as usize]
    }
}

// `descriptor` indexes `DESCRIPTORS` with `index`: each package's index must name the descriptor
// of that same package. `index` is an exhaustive match, so a new package fails here until its
// descriptor is added at its index.
#[expect(
    clippy::indexing_slicing,
    reason = "const evaluation: an index out of range fails the build, after the bound check above \
              it"
)]
const _: () = {
    let mut rest: &[DavExtensionPackage] = &DavExtensionPackage::ALL;
    while let [package, tail @ ..] = rest {
        let index = package.index() as usize;
        assert!(index < DESCRIPTORS.len(), "a package has no descriptor");
        assert!(
            DESCRIPTORS[index].package.index() == package.index(),
            "a descriptor sits at another package's index"
        );
        rest = tail;
    }
};

/// Allocation-free set of extension packages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DavExtensionSet(u32);

impl DavExtensionSet {
    /// Creates the empty package set.
    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Creates a set containing the given packages in any order.
    #[must_use]
    pub const fn from_packages(packages: &[DavExtensionPackage]) -> Self {
        let mut set = Self::empty();
        let mut rest = packages;
        while let [package, tail @ ..] = rest {
            set = set.with(*package);
            rest = tail;
        }
        set
    }

    /// Returns the set with one package added.
    #[must_use]
    pub const fn with(self, package: DavExtensionPackage) -> Self {
        Self(self.0 | (1u32 << package.index()))
    }

    /// Returns the union of both sets.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns whether a package is present.
    #[must_use]
    pub const fn contains(self, package: DavExtensionPackage) -> bool {
        self.0 & (1u32 << package.index()) != 0
    }

    /// Returns whether every package in `required` is present.
    #[must_use]
    pub const fn contains_all(self, required: Self) -> bool {
        required.0 & !self.0 == 0
    }

    /// Returns whether this set contains no package outside `maximum`.
    #[must_use]
    pub const fn is_subset_of(self, maximum: Self) -> bool {
        maximum.contains_all(self)
    }

    /// Returns whether no package is present.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Iterates packages in canonical order.
    #[must_use]
    pub const fn iter(self) -> DavExtensionSetIter {
        DavExtensionSetIter {
            set: self,
            remaining: &DavExtensionPackage::ALL,
        }
    }
}

/// Iterator over packages in canonical order.
#[derive(Debug, Clone)]
pub struct DavExtensionSetIter {
    set: DavExtensionSet,
    /// The packages not visited yet, in [`DavExtensionPackage::ALL`] order.
    remaining: &'static [DavExtensionPackage],
}

impl Iterator for DavExtensionSetIter {
    type Item = DavExtensionPackage;

    fn next(&mut self) -> Option<Self::Item> {
        while let [package, rest @ ..] = self.remaining {
            self.remaining = rest;
            if self.set.contains(*package) {
                return Some(*package);
            }
        }
        None
    }
}

/// Resource states to which a package or method contribution can apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavResourceStateSet(u16);

impl DavResourceStateSet {
    /// Creates a set containing the given resource states in any order.
    #[must_use]
    pub const fn from_states(states: &[DavResourceState]) -> Self {
        let mut bits = 0u16;
        let mut rest = states;
        while let [state, tail @ ..] = rest {
            bits |= 1u16 << resource_index(*state);
            rest = tail;
        }
        Self(bits)
    }

    /// Returns whether a resource state is present.
    #[must_use]
    pub const fn contains(self, state: DavResourceState) -> bool {
        self.0 & (1u16 << resource_index(state)) != 0
    }

    /// Returns the union of both sets.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

const fn resource_index(state: DavResourceState) -> u32 {
    match state {
        DavResourceState::Unmapped => 0,
        DavResourceState::File => 1,
        DavResourceState::Collection => 2,
        DavResourceState::MountRoot => 3,
        DavResourceState::Principal => 4,
        DavResourceState::RedirectReference => 5,
        DavResourceState::AddMemberEndpoint => 6,
    }
}

/// Body contract contributed by one extension method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavExtensionBodyKind {
    /// The method consumes a bounded XML request body.
    Xml,
    /// The method consumes an unbounded streamed request body.
    Stream,
}

/// One target-aware method contribution from an RFC package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavExtensionMethod {
    /// HTTP method contributed by the package.
    pub method: DavMethod,
    /// Resource states to which the contribution applies.
    pub resources: DavResourceStateSet,
    /// Request body contract for the contribution.
    pub body: DavExtensionBodyKind,
}

/// RFC 8144 preference behavior exposed by a package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DavPreferenceSet(u8);

impl DavPreferenceSet {
    /// The `return=minimal` preference.
    pub const RETURN_MINIMAL: Self = Self(1);
    /// The `return=representation` preference.
    pub const RETURN_REPRESENTATION: Self = Self(1 << 1);
    /// The `depth-noroot` preference.
    pub const DEPTH_NO_ROOT: Self = Self(1 << 2);

    /// Creates the empty preference set.
    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Creates the set of all RFC 8144 preferences the engine understands.
    #[must_use]
    pub const fn all() -> Self {
        Self(Self::RETURN_MINIMAL.0 | Self::RETURN_REPRESENTATION.0 | Self::DEPTH_NO_ROOT.0)
    }

    /// Returns the union of both preference sets.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns whether every preference in `preference` is present.
    #[must_use]
    pub const fn contains(self, preference: Self) -> bool {
        self.0 & preference.0 == preference.0
    }
}

/// Static RFC metadata used by capability, dispatch, property and REPORT discovery.
#[derive(Debug, Clone, Copy)]
pub struct DavExtensionDescriptor {
    /// Extension package described by this descriptor.
    pub package: DavExtensionPackage,
    /// Source specification label, such as `RFC 3253 section 4`.
    pub rfc: &'static str,
    /// `DAV` header token advertised for the package, when its RFC defines one.
    pub dav_token: Option<&'static str>,
    /// Packages that must be enabled before this one.
    pub prerequisites: DavExtensionSet,
    /// Resource states to which the package applies.
    pub resources: DavResourceStateSet,
    /// Methods contributed for enabled resources.
    pub methods: &'static [DavExtensionMethod],
    /// Live properties contributed by the package.
    pub live_properties: &'static [DavLiveProperty],
    /// REPORT types contributed by the package.
    pub reports: &'static [DavReportType],
    /// RFC 8144 preference behaviors the package exposes.
    pub preferences: DavPreferenceSet,
}

/// Returns methods implemented by enabled packages for the selected resource state.
#[must_use]
pub fn extension_methods(packages: DavExtensionSet, resource: DavResourceState) -> DavMethodSet {
    let mut methods = DavMethodSet::empty();
    for package in packages.iter() {
        for contribution in package.descriptor().methods {
            if contribution.resources.contains(resource) {
                methods = methods.with(contribution.method);
            }
        }
    }
    methods
}

/// Returns the extension body contract for a method on the selected resource.
#[must_use]
pub fn extension_body_kind(
    packages: DavExtensionSet,
    resource: DavResourceState,
    method: DavMethod,
) -> Option<DavExtensionBodyKind> {
    for package in packages.iter() {
        for contribution in package.descriptor().methods {
            if contribution.method == method && contribution.resources.contains(resource) {
                return Some(contribution.body);
            }
        }
    }
    None
}
