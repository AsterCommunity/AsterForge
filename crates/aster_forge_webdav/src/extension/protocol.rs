//! Closed protocol enums for the live properties and REPORT types the engine discovers.

macro_rules! protocol_enum {
    (
        $(#[$enum_meta:meta])*
        pub enum $name:ident {
            $($variant:ident => $local_name:literal),+ $(,)?
        }
    ) => {
        $(#[$enum_meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[repr(u8)]
        pub enum $name {
            $(
                #[doc = concat!("`", $local_name, "` in the `DAV:` namespace.")]
                $variant
            ),+
        }

        impl $name {
            /// Number of variants in this protocol enum.
            pub const COUNT: usize = [$(Self::$variant),+].len();

            /// Values in canonical discovery and parsing order.
            pub const ALL: [Self; Self::COUNT] = [$(Self::$variant),+];

            pub(crate) const fn index(self) -> usize {
                self as usize
            }

            /// DAV namespace local name.
            #[must_use]
            pub const fn local_name(self) -> &'static str {
                match self {
                    $(Self::$variant => $local_name),+
                }
            }
        }
    };
}

protocol_enum! {
    /// Standard live properties that can be discovered through Forge's catalog.
    pub enum DavLiveProperty {
        CreationDate => "creationdate",
        DisplayName => "displayname",
        GetContentLanguage => "getcontentlanguage",
        GetContentLength => "getcontentlength",
        GetContentType => "getcontenttype",
        GetEtag => "getetag",
        GetLastModified => "getlastmodified",
        LockDiscovery => "lockdiscovery",
        ResourceType => "resourcetype",
        SupportedLock => "supportedlock",
        AlternateUriSet => "alternate-URI-set",
        PrincipalUrl => "principal-URL",
        GroupMemberSet => "group-member-set",
        GroupMembership => "group-membership",
        Owner => "owner",
        Group => "group",
        SupportedPrivilegeSet => "supported-privilege-set",
        CurrentUserPrivilegeSet => "current-user-privilege-set",
        Acl => "acl",
        AclRestrictions => "acl-restrictions",
        InheritedAclSet => "inherited-acl-set",
        PrincipalCollectionSet => "principal-collection-set",
        Comment => "comment",
        CreatorDisplayName => "creator-displayname",
        SupportedMethodSet => "supported-method-set",
        SupportedLivePropertySet => "supported-live-property-set",
        SupportedReportSet => "supported-report-set",
        CheckedIn => "checked-in",
        AutoVersion => "auto-version",
        CheckedOut => "checked-out",
        PredecessorSet => "predecessor-set",
        SuccessorSet => "successor-set",
        CheckoutSet => "checkout-set",
        VersionName => "version-name",
        CheckoutFork => "checkout-fork",
        CheckinFork => "checkin-fork",
        VersionSet => "version-set",
        RootVersion => "root-version",
        VersionHistory => "version-history",
        WorkspaceCheckoutSet => "workspace-checkout-set",
        Workspace => "workspace",
        LabelNameSet => "label-name-set",
        AutoUpdate => "auto-update",
        MergeSet => "merge-set",
        AutoMergeSet => "auto-merge-set",
        BaselineControlledCollection => "baseline-controlled-collection",
        SubbaselineSet => "subbaseline-set",
        BaselineCollection => "baseline-collection",
        VersionControlledConfiguration => "version-controlled-configuration",
        BaselineControlledCollectionSet => "baseline-controlled-collection-set",
        ActivityVersionSet => "activity-version-set",
        ActivityCheckoutSet => "activity-checkout-set",
        SubactivitySet => "subactivity-set",
        CurrentWorkspaceSet => "current-workspace-set",
        ActivitySet => "activity-set",
        Unreserved => "unreserved",
        CurrentActivitySet => "current-activity-set",
        EclipsedSet => "eclipsed-set",
        VersionControlledBindingSet => "version-controlled-binding-set",
        SupportedQueryGrammarSet => "supported-query-grammar-set",
        QuotaAvailableBytes => "quota-available-bytes",
        QuotaUsedBytes => "quota-used-bytes",
        SyncToken => "sync-token",
        CurrentUserPrincipal => "current-user-principal",
        OrderingType => "ordering-type",
        RedirectLifetime => "redirect-lifetime",
        RefTarget => "reftarget",
        ResourceId => "resource-id",
        ParentSet => "parent-set",
        AddMember => "add-member",
    }
}

protocol_enum! {
    /// REPORT types contributed by RFC packages.
    pub enum DavReportType {
        VersionTree => "version-tree",
        ExpandProperty => "expand-property",
        LocateByHistory => "locate-by-history",
        MergePreview => "merge-preview",
        CompareBaseline => "compare-baseline",
        LatestActivityVersion => "latest-activity-version",
        AclPrincipalPropSet => "acl-principal-prop-set",
        PrincipalMatch => "principal-match",
        PrincipalPropertySearch => "principal-property-search",
        PrincipalSearchPropertySet => "principal-search-property-set",
        SyncCollection => "sync-collection",
    }
}
