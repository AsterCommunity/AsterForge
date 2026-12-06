//! Logging's span type and the trait that attaches a span to a future.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

/// A unit of work that frames the events inside it. Built with [`span!`](crate::span).
///
/// Enter it in synchronous code with [`enter`](Self::enter), never across an `.await`; attach it
/// to a future with [`Instrument::instrument`].
#[derive(Clone, Debug)]
pub struct Span(tracing::Span);

impl Span {
    /// A span that records nothing, what [`span!`](crate::span) returns at a disabled level.
    #[must_use]
    pub fn none() -> Self {
        Self(tracing::Span::none())
    }

    /// The span the current thread is inside, or a disabled one.
    #[must_use]
    pub fn current() -> Self {
        Self(tracing::Span::current())
    }

    /// Whether this span records nothing, because its level is disabled or it is
    /// [`none`](Self::none).
    #[must_use]
    pub fn is_disabled(&self) -> bool {
        self.0.is_disabled()
    }

    /// Enters the span until the guard drops. Synchronous code only: holding the guard across an
    /// `.await` attributes other tasks' events to this span.
    pub fn enter(&self) -> Entered<'_> {
        Entered(self.0.enter())
    }
}

/// Keeps a [`Span`] entered until dropped.
#[must_use = "the span is exited when the guard drops"]
#[derive(Debug)]
pub struct Entered<'span>(
    #[expect(dead_code, reason = "held for its Drop, which exits the span")]
    tracing::span::Entered<'span>,
);

pin_project_lite::pin_project! {
    /// A future running inside a [`Span`]; see [`Instrument::instrument`].
    #[derive(Debug)]
    #[must_use = "futures do nothing unless polled"]
    pub struct Instrumented<F> {
        #[pin]
        inner: tracing::instrument::Instrumented<F>,
    }
}

impl<F: Future> Future for Instrumented<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        self.project().inner.poll(context)
    }
}

pin_project_lite::pin_project! {
    /// A future that keeps the logging dispatch current where it was created; see
    /// [`Instrument::with_current_dispatch`].
    #[derive(Debug)]
    #[must_use = "futures do nothing unless polled"]
    pub struct WithDispatch<F> {
        #[pin]
        inner: tracing::instrument::WithDispatch<F>,
    }
}

impl<F: Future> Future for WithDispatch<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        self.project().inner.poll(context)
    }
}

/// Attaches logging context to a future. Implemented for every future.
pub trait Instrument: Future + Sized {
    /// Runs every poll of this future inside `span`.
    fn instrument(self, span: Span) -> Instrumented<Self> {
        Instrumented {
            inner: tracing::Instrument::instrument(self, span.0),
        }
    }

    /// Runs every poll of this future inside the span current where this is called.
    fn in_current_span(self) -> Instrumented<Self> {
        Instrumented {
            inner: tracing::Instrument::in_current_span(self),
        }
    }

    /// Keeps the dispatch current where this is called for every poll, wherever the future is
    /// spawned. A task spawned inside a test's capture stays captured.
    fn with_current_dispatch(self) -> WithDispatch<Self> {
        WithDispatch {
            inner: tracing::instrument::WithSubscriber::with_current_subscriber(self),
        }
    }
}

impl<F: Future> Instrument for F {}

/// Wraps the span `span!` built. Expansion support only.
#[doc(hidden)]
#[must_use]
pub fn wrap_span(span: tracing::Span) -> Span {
    Span(span)
}

/// The span `record!` writes to. Expansion support only.
#[doc(hidden)]
#[must_use]
pub fn tracing_span(span: &Span) -> &tracing::Span {
    &span.0
}

#[cfg(test)]
mod tests;
