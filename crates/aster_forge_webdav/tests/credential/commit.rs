//! A lock that appears after the check before a write is refused in the writing transaction, with
//! the same response.

use aster_forge_webdav::{
    methods::lock::write_error_response,
    ports::credential::DavLockFacts,
    wire::headers::DavTreeDepth,
    wire::response::{DavResponse, DavResponseBody},
};

use super::*;

/// A backend whose MKCOL transaction sees `locks`.
struct Backend<'l> {
    locks: &'l [DavLock],
}

impl DavResolve for Backend<'_> {
    type Target = PathTarget;

    fn resolve(
        &self,
        path: &DavPath,
    ) -> impl Future<Output = Result<PathTarget, DavResolveError>> + Send {
        std::future::ready(Ok(on(path)))
    }
}

impl DavFileSystem for Backend<'_> {
    type Metadata = NoMeta;

    fn metadata(
        &self,
        _target: &PathTarget,
    ) -> impl Future<Output = Result<NoMeta, DavBackendError>> + Send {
        std::future::ready(Err(DavBackendError::new(DavBackendErrorKind::NotFound)))
    }

    fn create_dir(
        &self,
        target: &PathTarget,
        credentials: DavMutationCredentials,
    ) -> impl Future<Output = Result<(), DavWriteError>> + Send {
        std::future::ready('port: {
            let parent = target.path().parent().expect("MKCOL target has a parent");
            let parent = parent.segments().collect::<Vec<_>>();
            for lock in self.locks {
                let root = lock.path.segments().collect::<Vec<_>>();
                let facts = [DavLockFacts::new(lock, &root)];
                if let Some(blocking) =
                    credentials.blocking_lock(&parent, DavTreeDepth::Zero, &facts, NOW)
                {
                    break 'port Err(blocking
                        .refusal(&lock.path, &target.path().parent().expect("a parent"))
                        .into());
                }
            }
            Ok(())
        })
    }
}

fn parts(response: DavResponse) -> (http::StatusCode, HeaderMap, Vec<u8>) {
    let body = match response.body {
        DavResponseBody::Empty => Vec::new(),
        DavResponseBody::Bytes(body) => body.to_vec(),
        DavResponseBody::Stream(_) | DavResponseBody::MultiStatus(_) => {
            panic!("a refusal is not streamed")
        }
    };
    (response.status, response.headers, body)
}

#[test]
fn a_lock_first_seen_by_the_mkcol_transaction_answers_like_the_check_before_it() {
    let submitted = format!("(<{TOKEN}>) (Not <DAV:no-lock>)");
    for (if_header, token_submitted) in [(None, false), (Some(submitted.as_str()), true)] {
        let request = request(DavMethod::Mkcol, "/locked/new/", if_header);
        let before = Locks::default();
        let after = Locks::new(vec![lock("/locked/", TOKEN, Some(ALICE))]);
        let credentials = credentials(&before, &request, principal(BOB)).expect("If is true");
        let check = |locks| block_on(parent_unlocked(locks, request.target(), &credentials));

        assert_eq!(check(&before), Ok(()));
        let backend = Backend { locks: &after.held };
        let in_transaction =
            block_on(backend.create_dir(&on(request.target()), credentials.clone()))
                .expect_err("the new lock refuses the MKCOL");
        let earlier = check(&after).expect_err("the check sees the lock now");

        let (status, headers, body) = parts(write_error_response("/webdav", &in_transaction));
        assert_eq!(status, http::StatusCode::LOCKED);
        let text = String::from_utf8(body.clone()).expect("UTF-8 body");
        assert_eq!(text.contains("lock-token-submitted"), !token_submitted);
        assert_eq!(text.contains("/webdav/locked/"), !token_submitted);
        assert_eq!(
            (status, headers, body),
            parts(write_error_response("/webdav", &earlier))
        );
    }
}
