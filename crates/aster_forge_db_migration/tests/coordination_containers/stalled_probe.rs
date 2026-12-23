//! A stalled `PostgreSQL` lock probe and the session that must release its lock.

use std::io::{Read as _, Write as _};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::AtomicBool;

use super::{
    Arc, ConnectionTrait, Database, DatabaseConnection, DbBackend, Duration, MigrationLockError,
    MigrationLockOptions, Ordering, Statement, with_migration_lock,
};

/// A TCP relay in front of `PostgreSQL` that swallows every server-to-client byte once the client
/// sends the lock probe: the query reaches the server (which may grant the lock) but its answer
/// never returns to the client.
struct StallingProxy {
    port: u16,
    stalled: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    accept: Option<std::thread::JoinHandle<()>>,
}

impl StallingProxy {
    fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("proxy listener");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let port = listener.local_addr().expect("proxy address").port();
        let stalled = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let stalled_for_accept = Arc::clone(&stalled);
        let stop_for_accept = Arc::clone(&stop);
        let accept = std::thread::spawn(move || {
            while !stop_for_accept.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((client, _)) => {
                        let stalled = Arc::clone(&stalled_for_accept);
                        std::thread::spawn(move || relay(&client, upstream, &stalled));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stalled,
            stop,
            accept: Some(accept),
        }
    }

    /// The database URL routed through this proxy, without TLS.
    fn url_for(&self, original: &str) -> String {
        let (scheme, rest) = original.split_once("://").expect("postgres URL scheme");
        let (auth, host_path) = rest.rsplit_once('@').expect("credentials in the test URL");
        let (_, database) = host_path.split_once('/').expect("database in the test URL");
        format!(
            "{scheme}://{auth}@127.0.0.1:{}/{database}?sslmode=disable",
            self.port
        )
    }
}

impl Drop for StallingProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(accept) = self.accept.take()
            && accept.join().is_err()
        {
            // The accept thread must not panic; Drop cannot unwind, so the test ignores it.
        }
    }
}

/// Tracks `PostgreSQL` frontend frames from the client so the relay starts swallowing replies only
/// once the lock probe is actually executed. `SQLx` prepares the statement first (`Parse`), waits
/// for `ParseComplete`, and only then sends `Bind`/`Execute`; stalling on the `Parse` bytes alone
/// would leave the server holding no lock at all.
struct ProbeFrames {
    handshake: bool,
    pending: Vec<u8>,
    parsed_probe: bool,
}

impl ProbeFrames {
    const LOCK_PROBE: &'static [u8] = b"pg_try_advisory_lock";

    fn new() -> Self {
        Self {
            handshake: true,
            pending: Vec::new(),
            parsed_probe: false,
        }
    }

    /// Consumes the complete frontend frames in `chunk`; returns true once the lock probe is about
    /// to be executed by the server.
    fn observe(&mut self, chunk: &[u8]) -> bool {
        self.pending.extend_from_slice(chunk);
        let mut executed = false;
        loop {
            if self.handshake {
                if self.pending.len() < 8 {
                    break;
                }
                let length = u32::from_be_bytes([
                    self.pending[0],
                    self.pending[1],
                    self.pending[2],
                    self.pending[3],
                ]) as usize;
                if length < 8 || self.pending.len() < length {
                    break;
                }
                let code = u32::from_be_bytes([
                    self.pending[4],
                    self.pending[5],
                    self.pending[6],
                    self.pending[7],
                ]);
                self.pending.drain(..length);
                // SSLRequest and GSSENCRequest are followed by another untyped startup packet.
                if code != 80_877_103 && code != 80_877_104 {
                    self.handshake = false;
                }
                continue;
            }
            if self.pending.len() < 5 {
                break;
            }
            let kind = self.pending[0];
            let length = u32::from_be_bytes([
                self.pending[1],
                self.pending[2],
                self.pending[3],
                self.pending[4],
            ]) as usize;
            if length < 4 {
                break;
            }
            let total = 1 + length;
            if self.pending.len() < total {
                break;
            }
            let has_probe = self.pending[5..total]
                .windows(Self::LOCK_PROBE.len())
                .any(|window| window == Self::LOCK_PROBE);
            match kind {
                b'P' if has_probe => self.parsed_probe = true,
                b'Q' if has_probe => executed = true,
                b'E' if self.parsed_probe => executed = true,
                _ => {}
            }
            self.pending.drain(..total);
        }
        executed
    }
}

fn relay(client: &TcpStream, upstream: SocketAddr, stalled: &Arc<AtomicBool>) {
    // On macOS an accepted socket inherits the listener's nonblocking flag.
    if client.set_nonblocking(false).is_err() {
        return;
    }
    let Ok(server) = TcpStream::connect(upstream) else {
        return;
    };
    let (Ok(mut client_read), Ok(mut client_write), Ok(mut server_read), Ok(mut server_write)) = (
        client.try_clone(),
        client.try_clone(),
        server.try_clone(),
        server.try_clone(),
    ) else {
        return;
    };
    let stalled_for_reader = Arc::clone(stalled);
    let reader = std::thread::spawn(move || {
        let mut buffer = [0_u8; 8192];
        let mut frames = ProbeFrames::new();
        loop {
            match client_read.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let chunk = &buffer[..read];
                    if !stalled_for_reader.load(Ordering::SeqCst) && frames.observe(chunk) {
                        stalled_for_reader.store(true, Ordering::SeqCst);
                    }
                    if server_write.write_all(chunk).is_err() {
                        break;
                    }
                }
            }
        }
        close_socket(&server_write);
        close_socket(&client_read);
    });
    let mut buffer = [0_u8; 8192];
    loop {
        match server_read.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if !stalled.load(Ordering::SeqCst)
                    && client_write.write_all(&buffer[..read]).is_err()
                {
                    break;
                }
            }
        }
    }
    close_socket(&server_read);
    close_socket(&client_write);
    reader.join().expect("proxy reader thread");
}

/// Closes a test proxy socket; its peer may already be gone by teardown.
fn close_socket(stream: &TcpStream) {
    if let Err(_error) = stream.shutdown(Shutdown::Both) {
        // A closed peer is expected during teardown.
    }
}

fn upstream_addr(url: &str) -> SocketAddr {
    let rest = url.split_once("://").expect("postgres URL scheme").1;
    let host_path = rest
        .rsplit_once('@')
        .map_or(rest, |(_, host_path)| host_path);
    let authority = host_path
        .split_once('/')
        .map_or(host_path, |(authority, _)| authority);
    authority.parse().expect("PostgreSQL test URL authority")
}

/// Whether another session currently holds the `PostgreSQL` advisory lock for `key`.
async fn advisory_lock_held(database: &DatabaseConnection, key: i64) -> bool {
    let row = database
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND granted \
             AND objsubid = 1 \
             AND classid = ((($1::bigint) >> 32) & 4294967295)::oid \
             AND objid = (($1::bigint) & 4294967295)::oid \
             AND pid <> pg_backend_pid())",
            [key.into()],
        ))
        .await
        .expect("advisory lock inquiry")
        .expect("row");
    row.try_get_by_index::<bool>(0)
        .expect("advisory lock result")
}

/// A probe whose response never arrives times out inside the lock wait, not only after the
/// driver returns, and the timed-out session releases any lock its probe acquired on the server.
pub(super) async fn assert_lock_probe_stalled_times_out_and_releases(
    database: &DatabaseConnection,
    url: &str,
    namespace: &str,
) {
    const WAIT: Duration = Duration::from_secs(2);
    let proxy = StallingProxy::start(upstream_addr(url));
    let proxied = Database::connect(&proxy.url_for(url))
        .await
        .expect("connect through the proxy");
    let options = MigrationLockOptions::new(namespace).with_lock_timeout_seconds(WAIT.as_secs());
    let key = options.postgres_advisory_key();
    let task_connection = proxied.clone();
    let started = std::time::Instant::now();
    let probe = tokio::spawn(async move {
        with_migration_lock(&task_connection, &options, |_| Box::pin(async { Ok(()) })).await
    });
    // While the proxy swallows the lock reply, another session must see the probe holding the
    // advisory lock: the timeout below then exercises a held lock on a stalled session.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(proxy.stalled.load(Ordering::SeqCst) && advisory_lock_held(database, key).await) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the stalled probe acquires and holds the advisory lock");
    assert!(
        !probe.is_finished(),
        "the lock probe is still waiting for its stalled reply"
    );
    let error = tokio::time::timeout(Duration::from_secs(8), probe)
        .await
        .expect("a stalled lock probe must time out instead of waiting forever")
        .expect("lock probe task")
        .unwrap_err();
    let elapsed = started.elapsed();
    assert!(matches!(error, MigrationLockError::Timeout), "{error:?}");
    assert!(
        elapsed >= WAIT,
        "the lock wait must last its configured budget: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "the lock wait must return on its own budget, not the outer guard: {elapsed:?}"
    );
    assert!(
        !advisory_lock_held(database, key).await,
        "the timed-out session must release the advisory lock"
    );
    // The timed-out session is closed; a transaction-scoped probe from another session can take
    // the same advisory lock.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let transaction = aster_forge_db::transaction::begin_write(database)
                .await
                .expect("probe transaction");
            let row = transaction
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT pg_try_advisory_xact_lock($1)",
                    [key.into()],
                ))
                .await
                .expect("probe xact lock")
                .expect("row");
            let acquired = row.try_get_by_index::<bool>(0).expect("try lock result");
            transaction.rollback().await.expect("rollback probe");
            if acquired {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the timed-out session must release the advisory lock");
    proxied.close().await.expect("close proxy connection");
}
