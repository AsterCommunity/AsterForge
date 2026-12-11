//! In-memory Linux `FUSE` cloud drive example wiring the namespace, content, and writeback engines.
#![expect(
    clippy::print_stderr,
    reason = "an example reports to the terminal running it"
)]
#![cfg_attr(
    target_os = "linux",
    expect(
        clippy::print_stdout,
        reason = "an example reports to the terminal running it"
    )
)]

#[cfg(target_os = "linux")]
#[expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::iter_over_hash_type,
    clippy::let_underscore_must_use,
    clippy::map_err_ignore,
    clippy::significant_drop_in_scrutinee,
    reason = "an in-memory example fixture, held to the test-code standard: its failures map to \
              fixed backend kinds, and a panic ends the example"
)]
mod linux_example {
    include!("memory_cloud_drive/common.rs");
    include!("memory_cloud_drive/persistence.rs");
    include!("memory_cloud_drive/writeback.rs");
    include!("memory_cloud_drive/namespace.rs");
    include!("memory_cloud_drive/mutation_helpers.rs");
    include!("memory_cloud_drive/mutation.rs");
    include!("memory_cloud_drive/upload.rs");
    include!("memory_cloud_drive/remote.rs");
    include!("memory_cloud_drive/fixture.rs");
    include!("memory_cloud_drive/fixture_helpers.rs");
    include!("memory_cloud_drive/runtime.rs");
    include!("memory_cloud_drive/tests.rs");
    include!("memory_cloud_drive/namespace_tests.rs");
}

#[cfg(target_os = "linux")]
fn main() -> linux_example::ExampleResult<()> {
    linux_example::run()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("memory_cloud_drive requires Linux and a usable /dev/fuse device");
}
