//! The bounded queue of deferred requests between the request path and the worker.

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;

use aster_forge_utils::url::PublicOrigin;
use aster_forge_validation::identity::login::LoginIdentifier;
use tokio::sync::Notify;

use super::MailFlow;
use crate::AccountId;

/// The most requests waiting at once.
pub const DEFERRED_QUEUE_CAPACITY: usize = 1024;

/// One deferred request: the flow, whom it names, the public origin its link points at (fixed
/// at the request, so a later policy leaves it), and the product's context. Its key names it in
/// the queue, so repeated requests for one address wait as one.
pub(super) struct Request<C> {
    pub(super) flow: MailFlow,
    pub(super) target: Target,
    pub(super) origin: PublicOrigin,
    pub(super) context: C,
}

/// Whom a request names: an identifier as submitted, parsed, or the account a registration just
/// created.
pub(super) enum Target {
    Login(LoginIdentifier),
    Account(AccountId),
}

impl Target {
    fn key(&self) -> Key {
        match self {
            Self::Login(LoginIdentifier::Email(email)) => Key::Login(email.as_str().to_owned()),
            Self::Login(LoginIdentifier::Username(username)) => {
                Key::Login(username.as_str().to_owned())
            }
            Self::Account(id) => Key::Account(*id),
        }
    }
}

/// A request's name in the queue.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    Login(String),
    Account(AccountId),
}

/// Whether the worker runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Worker {
    NotStarted,
    Running,
    Stopped,
}

struct State<C> {
    waiting: VecDeque<Request<C>>,
    keys: HashSet<(MailFlow, Key)>,
    worker: Worker,
    /// A full queue was answered since it last had room: one WARN per episode.
    full: bool,
    /// Requests refused for want of a worker since the episode began: one ERROR when it begins,
    /// an INFO with this count when the worker starts.
    refused: u64,
}

/// The queue: a mutex over the waiting requests (never held across an `await`) and a signal for
/// the worker.
pub(super) struct Queue<C> {
    state: Mutex<State<C>>,
    pub(super) changed: Notify,
}

/// A request refused for want of a worker; `first` for the first refusal of the episode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stopped {
    pub(super) first: bool,
}

/// What [`Queue::push`] did, for the request path's log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pushed {
    Queued,
    /// The same flow and identifier already waits.
    AlreadyWaiting,
    /// The queue is full; `first` for the first refusal since it last had room.
    Full {
        first: bool,
    },
}

impl Pushed {
    /// A stable `snake_case` name for logs.
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::AlreadyWaiting => "already_waiting",
            Self::Full { .. } => "full",
        }
    }
}

impl<C> Queue<C> {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(State {
                waiting: VecDeque::new(),
                keys: HashSet::new(),
                worker: Worker::NotStarted,
                full: false,
                refused: 0,
            }),
            changed: Notify::new(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State<C>> {
        // A panic while the lock is held leaves only plain data behind: keep going.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Queues `request` unless it already waits or the queue is full. Refuses when no worker
    /// runs; `Stopped { first }` tells the first refusal of the episode.
    pub(super) fn push(&self, request: Request<C>) -> Result<Pushed, Stopped> {
        let mut state = self.state();
        if state.worker != Worker::Running {
            state.refused = state.refused.saturating_add(1);
            return Err(Stopped {
                first: state.refused == 1,
            });
        }
        let key = (request.flow, request.target.key());
        if state.keys.contains(&key) {
            return Ok(Pushed::AlreadyWaiting);
        }
        if state.waiting.len() >= DEFERRED_QUEUE_CAPACITY {
            let first = !state.full;
            state.full = true;
            return Ok(Pushed::Full { first });
        }
        state.keys.insert(key);
        state.waiting.push_back(request);
        drop(state);
        self.changed.notify_one();
        Ok(Pushed::Queued)
    }

    /// The oldest waiting request, which no longer counts as waiting.
    pub(super) fn pop(&self) -> Option<Request<C>> {
        let mut state = self.state();
        let request = state.waiting.pop_front()?;
        state.keys.remove(&(request.flow, request.target.key()));
        if state.waiting.len() < DEFERRED_QUEUE_CAPACITY {
            state.full = false;
        }
        Some(request)
    }

    /// Marks the worker running and returns how many requests were refused before. Called once:
    /// a flows' one worker runs once (`run` takes it).
    pub(super) fn start(&self) -> u64 {
        let mut state = self.state();
        debug_assert_eq!(state.worker, Worker::NotStarted, "a worker runs once");
        state.worker = Worker::Running;
        std::mem::take(&mut state.refused)
    }

    /// Marks the worker stopped: the request path refuses from now on.
    pub(super) fn stop(&self) {
        self.state().worker = Worker::Stopped;
    }
}
