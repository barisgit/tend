//! Where config.star's builtins record declarations during evaluation.
#![expect(
    unsafe_code,
    reason = "starlark's ProvidesStaticType derive emits an unsafe impl; this module holds only that struct"
)]

use std::cell::RefCell;

use starlark::any::ProvidesStaticType;

use super::eval::{DestinationDecl, PendingCommand, PendingRule, SetDecl};

/// Declarations collected through `Evaluator::extra` while config.star runs.
#[derive(Default, ProvidesStaticType)]
pub(super) struct Store {
    pub destinations: RefCell<Vec<DestinationDecl>>,
    pub sets: RefCell<Vec<SetDecl>>,
    pub commands: RefCell<Vec<PendingCommand>>,
    pub rules: RefCell<Vec<PendingRule>>,
    /// The roots of `usage(...)`.
    pub usage: RefCell<Option<Vec<String>>>,
}
