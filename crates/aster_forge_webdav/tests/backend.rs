//! Contract tests for backend ports:
//! filesystem error mapping to protocol backend categories and write-handle behavior.

use std::sync::{Arc, Mutex};

use aster_forge_webdav::{
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavRandomWriteHandle, DavRandomWriteSystem,
        DavWriteError, DavWriteHandle, DavWriteMode, DavWriteOptions, DavWriteSystem, FsError,
    },
    ports::credential::{DavMutationCredentials, DavPrincipal},
};
use bytes::Bytes;

#[test]
fn filesystem_errors_map_exhaustively_to_protocol_backend_categories() {
    let cases = [
        (FsError::NotFound, DavBackendErrorKind::NotFound),
        (FsError::Forbidden, DavBackendErrorKind::Forbidden),
        (FsError::GeneralFailure, DavBackendErrorKind::Internal),
        (FsError::Exists, DavBackendErrorKind::AlreadyExists),
        (
            FsError::InsufficientStorage,
            DavBackendErrorKind::InsufficientStorage,
        ),
        (FsError::TooLarge, DavBackendErrorKind::PayloadTooLarge),
        (FsError::BadRequest, DavBackendErrorKind::InvalidInput),
    ];
    for (error, expected) in cases {
        assert_eq!(DavBackendError::from(error).kind, expected);
    }
}

fn write_options() -> DavWriteOptions {
    DavWriteOptions {
        expected_length: None,
        checksum: None,
        credentials: DavMutationCredentials::without_tokens(DavPrincipal::Anonymous),
    }
}

#[derive(Clone, Default)]
struct RecordingWriteSystem {
    opened: Arc<Mutex<Vec<(DavWriteMode, DavWriteOptions)>>>,
    writes: Arc<Mutex<Vec<(u64, Bytes)>>>,
}

struct RecordingWriteHandle {
    writes: Arc<Mutex<Vec<(u64, Bytes)>>>,
    next_offset: u64,
}

impl DavWriteHandle for RecordingWriteHandle {
    fn write_bytes(&mut self, buf: Bytes) -> impl Future<Output = Result<(), DavBackendError>> {
        let offset = self.next_offset;
        self.next_offset = self
            .next_offset
            .saturating_add(u64::try_from(buf.len()).expect("test chunk length should fit in u64"));
        let writes = Arc::clone(&self.writes);
        writes
            .lock()
            .expect("write log should not be poisoned")
            .push((offset, buf));
        std::future::ready(Ok(()))
    }

    fn finish(self) -> impl Future<Output = Result<(), DavWriteError>> {
        std::future::ready(Ok(()))
    }

    fn abort(self) -> impl Future<Output = Result<(), DavBackendError>> {
        std::future::ready(Ok(()))
    }
}

impl DavWriteSystem for RecordingWriteSystem {
    type Handle = RecordingWriteHandle;

    fn open_write<'a>(
        &'a self,
        _path: &'a aster_forge_webdav::path::DavPath,
        mode: DavWriteMode,
        options: DavWriteOptions,
    ) -> impl Future<Output = Result<Self::Handle, DavWriteError>> {
        self.opened
            .lock()
            .expect("open log should not be poisoned")
            .push((mode, options));
        let writes = Arc::clone(&self.writes);
        std::future::ready(Ok(RecordingWriteHandle {
            writes,
            next_offset: 0,
        }))
    }
}

#[derive(Default)]
struct RecordingRandomSystem {
    writes: Arc<Mutex<Vec<(u64, Bytes)>>>,
    failures: RandomWriteFailures,
}

#[derive(Clone, Copy, Default)]
struct RandomWriteFailures {
    open: Option<DavBackendErrorKind>,
    write_at: Option<DavBackendErrorKind>,
    finish: Option<DavBackendErrorKind>,
    abort: Option<DavBackendErrorKind>,
}

struct RecordingRandomHandle {
    writes: Arc<Mutex<Vec<(u64, Bytes)>>>,
    failures: RandomWriteFailures,
}

impl DavRandomWriteHandle for RecordingRandomHandle {
    fn write_at(
        &mut self,
        offset: u64,
        buf: Bytes,
    ) -> impl Future<Output = Result<(), DavBackendError>> {
        if let Some(kind) = self.failures.write_at {
            return std::future::ready(Err(DavBackendError::new(kind)));
        }
        let writes = Arc::clone(&self.writes);
        writes
            .lock()
            .expect("random write log should not be poisoned")
            .push((offset, buf));
        std::future::ready(Ok(()))
    }

    fn finish(self) -> impl Future<Output = Result<(), DavWriteError>> {
        std::future::ready(
            self.failures
                .finish
                .map_or(Ok(()), |kind| Err(DavBackendError::new(kind).into())),
        )
    }

    fn abort(self) -> impl Future<Output = Result<(), DavBackendError>> {
        std::future::ready(
            self.failures
                .abort
                .map_or(Ok(()), |kind| Err(DavBackendError::new(kind))),
        )
    }
}

impl DavRandomWriteSystem for RecordingRandomSystem {
    type Handle = RecordingRandomHandle;

    fn open_random_write<'a>(
        &'a self,
        _path: &'a aster_forge_webdav::path::DavPath,
        _options: DavWriteOptions,
    ) -> impl Future<Output = Result<Self::Handle, DavWriteError>> {
        if let Some(kind) = self.failures.open {
            return std::future::ready(Err(DavBackendError::new(kind).into()));
        }
        let writes = Arc::clone(&self.writes);
        std::future::ready(Ok(RecordingRandomHandle {
            writes,
            failures: self.failures,
        }))
    }
}

#[test]
fn sequential_and_random_write_ports_have_distinct_operations() {
    futures::executor::block_on(async {
        let path = aster_forge_webdav::path::DavPath::new("/file").expect("path");
        let sequential = RecordingWriteSystem::default();
        let mut writer = sequential
            .open_write(
                &path,
                DavWriteMode::CreateOrReplace,
                DavWriteOptions {
                    expected_length: Some(3),
                    ..write_options()
                },
            )
            .await
            .expect("writer should open");
        writer
            .write_bytes(Bytes::from_static(b"abc"))
            .await
            .expect("sequential write");
        writer.finish().await.expect("finish should commit");
        assert_eq!(sequential.writes.lock().expect("writes").len(), 1);
        sequential
            .open_write(&path, DavWriteMode::ReplaceOnly, write_options())
            .await
            .expect("second writer should open")
            .abort()
            .await
            .expect("abort should clean up");

        let random = RecordingRandomSystem::default();
        let mut writer = random
            .open_random_write(&path, write_options())
            .await
            .expect("random writer should open");
        writer
            .write_at(4096, Bytes::from_static(b"range"))
            .await
            .expect("random write");
        writer.abort().await.expect("abort should clean up");
        random
            .open_random_write(&path, write_options())
            .await
            .expect("second random writer should open")
            .finish()
            .await
            .expect("random finish should commit");
        assert_eq!(
            random.writes.lock().expect("writes").as_slice(),
            &[(4096, Bytes::from_static(b"range"))]
        );
    });
}

#[test]
fn random_write_port_propagates_open_write_finish_and_abort_failures() {
    futures::executor::block_on(async {
        let path = aster_forge_webdav::path::DavPath::new("/file").expect("path");

        let open_failure = RecordingRandomSystem {
            failures: RandomWriteFailures {
                open: Some(DavBackendErrorKind::Forbidden),
                ..RandomWriteFailures::default()
            },
            ..RecordingRandomSystem::default()
        };
        assert!(matches!(
            open_failure.open_random_write(&path, write_options()).await,
            Err(DavWriteError::Backend(DavBackendError {
                kind: DavBackendErrorKind::Forbidden
            }))
        ));

        let write_failure = RecordingRandomSystem {
            failures: RandomWriteFailures {
                write_at: Some(DavBackendErrorKind::InsufficientStorage),
                ..RandomWriteFailures::default()
            },
            ..RecordingRandomSystem::default()
        };
        let mut writer = write_failure
            .open_random_write(&path, write_options())
            .await
            .expect("writer should open before write failure");
        assert!(matches!(
            writer.write_at(5, Bytes::from_static(b"x")).await,
            Err(DavBackendError {
                kind: DavBackendErrorKind::InsufficientStorage
            })
        ));
        assert!(write_failure.writes.lock().expect("writes").is_empty());

        let finish_failure = RecordingRandomSystem {
            failures: RandomWriteFailures {
                finish: Some(DavBackendErrorKind::Conflict),
                ..RandomWriteFailures::default()
            },
            ..RecordingRandomSystem::default()
        };
        let writer = finish_failure
            .open_random_write(&path, write_options())
            .await
            .expect("writer should open before finish failure");
        assert!(matches!(
            writer.finish().await,
            Err(DavWriteError::Backend(DavBackendError {
                kind: DavBackendErrorKind::Conflict
            }))
        ));

        let abort_failure = RecordingRandomSystem {
            failures: RandomWriteFailures {
                abort: Some(DavBackendErrorKind::Internal),
                ..RandomWriteFailures::default()
            },
            ..RecordingRandomSystem::default()
        };
        let writer = abort_failure
            .open_random_write(&path, write_options())
            .await
            .expect("writer should open before abort failure");
        assert!(matches!(
            writer.abort().await,
            Err(DavBackendError {
                kind: DavBackendErrorKind::Internal
            })
        ));
    });
}
