use super::WritableState;
use crate::LinuxCloudFilesError;

#[test]
fn writable_handle_allocator_reports_u64_exhaustion() {
    let mut state = WritableState {
        next: u64::MAX,
        ..WritableState::default()
    };
    assert!(matches!(
        state.allocate(),
        Err(LinuxCloudFilesError::HandleExhausted)
    ));
    assert!(matches!(
        state.allocate_directory(),
        Err(LinuxCloudFilesError::HandleExhausted)
    ));
}
