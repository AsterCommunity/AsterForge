//! VERSION-CONTROL planning and execution, and versioning-method preconditions.

use http::StatusCode;

use crate::wire::xml::parse_version_control_request;
use crate::{
    discovery::capability::{DavAutoVersion, DavCapabilitySnapshot, DavVersioningState},
    ports::backend::DavWriteError,
    wire::request::DavMethod,
    wire::response::DavResponse,
    wire::xml::response::{DavErrorCondition, dav_element, dav_error_element},
    wire::xml::{DavXmlElement, DavXmlError, DavXmlNode},
};

use super::{DAV_NAMESPACE, xml_request_error_response, xml_response};

/// VERSION-CONTROL operation selected from target facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavVersionControlAction {
    /// Put the previously unversioned target under version control.
    PutUnderVersionControl,
    /// Target is already version-controlled; the request is a no-op success.
    AlreadyControlled,
}

/// Transport-neutral VERSION-CONTROL plan passed to a product transaction port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavVersionControlPlan {
    /// VERSION-CONTROL action selected from the target's versioning state.
    pub action: DavVersionControlAction,
}

/// VERSION-CONTROL planning failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DavVersionControlPlanError {
    /// Target state or capability snapshot forbids VERSION-CONTROL.
    #[error("VERSION-CONTROL is not allowed for this target")]
    MethodNotAllowed,
    /// Request body failed the bounded XML grammar.
    #[error(transparent)]
    Xml(#[from] DavXmlError),
}

/// Plans VERSION-CONTROL without performing product persistence.
///
/// # Errors
///
/// Returns a typed failure when body grammar, method availability, or target facts reject it.
pub fn plan_version_control_request(
    snapshot: &DavCapabilitySnapshot,
    body: &[u8],
) -> Result<DavVersionControlPlan, DavVersionControlPlanError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "for VERSION-CONTROL, `plan_versioning_method` fails only with `MethodNotAllowed`"
    )]
    let DavVersioningMethodPlan::VersionControl(action) =
        plan_versioning_method(snapshot, DavMethod::VersionControl)
            .map_err(|_| DavVersionControlPlanError::MethodNotAllowed)?
    else {
        return Err(DavVersionControlPlanError::MethodNotAllowed);
    };
    parse_version_control_request(body)?;
    Ok(DavVersionControlPlan { action })
}

/// Product transaction result used only for RFC response composition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavVersionControlResult {
    /// Optional future-extension children for `DAV:version-control-response`.
    pub response_extensions: Vec<DavXmlElement>,
}

/// Product-owned atomic VERSION-CONTROL transaction boundary.
pub trait DavVersionControlPort: Send + Sync {
    /// Executes the planned VERSION-CONTROL action as one atomic product transaction.
    ///
    /// # Errors
    ///
    /// Returns the lock that refuses the change, or the product-neutral backend classification.
    fn version_control(
        &self,
        plan: DavVersionControlPlan,
    ) -> impl Future<Output = Result<DavVersionControlResult, DavWriteError>> + Send;
}

/// Executes an already validated VERSION-CONTROL plan through the product transaction port.
///
/// # Errors
///
/// Returns the port's error unchanged.
pub async fn execute_version_control<P: DavVersionControlPort>(
    port: &P,
    plan: DavVersionControlPlan,
) -> Result<DavVersionControlResult, DavWriteError> {
    port.version_control(plan).await
}

/// Composes the optional successful VERSION-CONTROL response body.
///
/// # Errors
///
/// Returns [`DavXmlError`] when extension elements cannot be encoded safely.
pub fn version_control_response(
    result: DavVersionControlResult,
) -> Result<DavResponse, DavXmlError> {
    if result.response_extensions.is_empty() {
        return Ok(DavResponse::empty(StatusCode::OK));
    }
    let mut root = dav_element("version-control-response");
    root.namespaces
        .insert("D".to_owned(), DAV_NAMESPACE.to_owned());
    root.children.extend(
        result
            .response_extensions
            .into_iter()
            .map(DavXmlNode::Element),
    );
    xml_response(StatusCode::OK, &root)
}

/// Builds the protocol response for VERSION-CONTROL planning failure through its snapshot.
///
/// # Errors
///
/// Returns [`DavXmlError`] when an XML error body cannot be encoded.
pub fn version_control_plan_error_response(
    snapshot: &DavCapabilitySnapshot,
    error: DavVersionControlPlanError,
) -> Result<DavResponse, DavXmlError> {
    match error {
        DavVersionControlPlanError::MethodNotAllowed => {
            Ok(crate::wire::response::method_not_allowed_response(snapshot))
        }
        DavVersionControlPlanError::Xml(error) => xml_request_error_response(error),
    }
}

/// RFC 3253 method action selected before a product mutation transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavVersioningMethodPlan {
    /// Method only reads target state and needs no versioning transaction.
    ReadOnly,
    /// Method mutates the working resource directly under current versioning state.
    DirectMutation,
    /// Method first checks the target out, leaving it checked out.
    AutoCheckout,
    /// Method checks the target out and checks it back in around the mutation.
    AutoCheckoutCheckin,
    /// Method's successful UNLOCK triggers an automatic check-in.
    AutoCheckinOnUnlock,
    /// Method deletes an immutable version and policy allows it.
    DeleteVersion,
    /// Method is VERSION-CONTROL and applies the selected action.
    VersionControl(DavVersionControlAction),
}

/// Typed RFC 3253 precondition selected by core method planning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DavVersioningPrecondition {
    /// Capability snapshot does not allow the method on this target.
    #[error("method is not allowed by the capability snapshot")]
    MethodNotAllowed,
    /// Checked-in content requires checkout or an auto-version mode.
    #[error("checked-in content requires checkout or auto-version")]
    CannotModifyVersionControlledContent,
    /// Checked-in dead properties require checkout or an auto-version mode.
    #[error("checked-in dead properties require checkout or auto-version")]
    CannotModifyVersionControlledProperty,
    /// Immutable version content or dead properties cannot be modified.
    #[error("immutable version content or dead properties cannot be modified")]
    CannotModifyVersion,
    /// Immutable versions cannot be renamed.
    #[error("immutable versions cannot be renamed")]
    CannotRenameVersion,
    /// Server policy rejects deleting an immutable version.
    #[error("server policy rejects deleting an immutable version")]
    NoVersionDelete,
}

/// Plans core method behavior from the same target facts used for capability discovery.
///
/// # Errors
///
/// Returns a typed RFC precondition when the target state forbids the method.
pub fn plan_versioning_method(
    snapshot: &DavCapabilitySnapshot,
    method: DavMethod,
) -> Result<DavVersioningMethodPlan, DavVersioningPrecondition> {
    if !snapshot.allows(method) {
        return Err(DavVersioningPrecondition::MethodNotAllowed);
    }
    let facts = snapshot.declaration().versioning;
    match method {
        DavMethod::VersionControl => match facts.state {
            DavVersioningState::Versionable => Ok(DavVersioningMethodPlan::VersionControl(
                DavVersionControlAction::PutUnderVersionControl,
            )),
            DavVersioningState::CheckedIn | DavVersioningState::CheckedOut => Ok(
                DavVersioningMethodPlan::VersionControl(DavVersionControlAction::AlreadyControlled),
            ),
            DavVersioningState::Unsupported | DavVersioningState::Version => {
                Err(DavVersioningPrecondition::MethodNotAllowed)
            }
        },
        DavMethod::Put | DavMethod::Patch | DavMethod::Proppatch => match facts.state {
            DavVersioningState::Version => Err(DavVersioningPrecondition::CannotModifyVersion),
            DavVersioningState::CheckedIn => {
                let rejected = if matches!(method, DavMethod::Put | DavMethod::Patch) {
                    DavVersioningPrecondition::CannotModifyVersionControlledContent
                } else {
                    DavVersioningPrecondition::CannotModifyVersionControlledProperty
                };
                match facts.auto_version {
                    DavAutoVersion::None => Err(rejected),
                    DavAutoVersion::CheckoutCheckin => {
                        Ok(DavVersioningMethodPlan::AutoCheckoutCheckin)
                    }
                    DavAutoVersion::CheckoutUnlockedCheckin => {
                        if facts.write_locked {
                            Ok(DavVersioningMethodPlan::AutoCheckout)
                        } else {
                            Ok(DavVersioningMethodPlan::AutoCheckoutCheckin)
                        }
                    }
                    DavAutoVersion::Checkout => Ok(DavVersioningMethodPlan::AutoCheckout),
                    DavAutoVersion::LockedCheckout => {
                        if facts.write_locked {
                            Ok(DavVersioningMethodPlan::AutoCheckout)
                        } else {
                            Err(rejected)
                        }
                    }
                }
            }
            DavVersioningState::Unsupported
            | DavVersioningState::Versionable
            | DavVersioningState::CheckedOut => Ok(DavVersioningMethodPlan::DirectMutation),
        },
        DavMethod::Move if facts.state == DavVersioningState::Version => {
            Err(DavVersioningPrecondition::CannotRenameVersion)
        }
        DavMethod::Delete if facts.state == DavVersioningState::Version => {
            if facts.allow_version_delete {
                Ok(DavVersioningMethodPlan::DeleteVersion)
            } else {
                Err(DavVersioningPrecondition::NoVersionDelete)
            }
        }
        DavMethod::Unlock if facts.auto_checkout_lock => {
            Ok(DavVersioningMethodPlan::AutoCheckinOnUnlock)
        }
        DavMethod::Delete | DavMethod::Copy | DavMethod::Move | DavMethod::Unlock => {
            Ok(DavVersioningMethodPlan::DirectMutation)
        }
        DavMethod::Options
        | DavMethod::Propfind
        | DavMethod::Get
        | DavMethod::Head
        | DavMethod::Mkcol
        | DavMethod::Lock
        | DavMethod::Acl
        | DavMethod::Report
        | DavMethod::Checkout
        | DavMethod::Checkin
        | DavMethod::Uncheckout
        | DavMethod::Mkworkspace
        | DavMethod::Update
        | DavMethod::Label
        | DavMethod::Merge
        | DavMethod::BaselineControl
        | DavMethod::Mkactivity
        | DavMethod::Search
        | DavMethod::Orderpatch
        | DavMethod::Mkredirectref
        | DavMethod::Updateredirectref
        | DavMethod::Bind
        | DavMethod::Unbind
        | DavMethod::Rebind
        | DavMethod::Post => Ok(DavVersioningMethodPlan::ReadOnly),
    }
}

/// Composes a DAV error response for a typed RFC 3253 precondition through its snapshot.
///
/// # Errors
///
/// Returns [`DavXmlError`] when the XML error body cannot be encoded.
pub fn versioning_precondition_response(
    snapshot: &DavCapabilitySnapshot,
    error: DavVersioningPrecondition,
) -> Result<DavResponse, DavXmlError> {
    if error == DavVersioningPrecondition::MethodNotAllowed {
        return Ok(crate::wire::response::method_not_allowed_response(snapshot));
    }
    let condition = match error {
        DavVersioningPrecondition::CannotModifyVersionControlledContent => {
            DavErrorCondition::CannotModifyVersionControlledContent
        }
        DavVersioningPrecondition::CannotModifyVersionControlledProperty => {
            DavErrorCondition::CannotModifyVersionControlledProperty
        }
        DavVersioningPrecondition::CannotModifyVersion => DavErrorCondition::CannotModifyVersion,
        DavVersioningPrecondition::CannotRenameVersion => DavErrorCondition::CannotRenameVersion,
        DavVersioningPrecondition::NoVersionDelete => DavErrorCondition::NoVersionDelete,
        DavVersioningPrecondition::MethodNotAllowed => {
            return Ok(crate::wire::response::method_not_allowed_response(snapshot));
        }
    };
    xml_response(StatusCode::FORBIDDEN, &dav_error_element(&condition))
}
