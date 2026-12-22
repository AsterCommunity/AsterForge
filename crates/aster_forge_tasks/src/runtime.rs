//! What runs the tasks in a process: the worker loops (`loops`, feature `runtime`), the runtime
//! component (`component`, feature `runtime-component`), consumer wake-ups (`wakeup`, feature
//! `runtime`) and the task artifacts' temporary directories (`temp`).

#[cfg(feature = "runtime-component")]
pub(super) mod component;
#[cfg(feature = "runtime")]
pub(super) mod loops;
#[cfg(feature = "runtime")]
pub(super) mod shutdown;
pub(super) mod temp;
#[cfg(feature = "runtime")]
pub(super) mod wakeup;
