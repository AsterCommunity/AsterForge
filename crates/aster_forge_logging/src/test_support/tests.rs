//! The capture itself: text rendering, isolation and futures.

use super::CapturedLogs;
use crate::Level;

/// `text` renders level, target, spans with their fields, message and fields.
#[test]
fn text_renders_one_line_per_event() {
    let logs = CapturedLogs::new();
    logs.capture(|| {
        let span = crate::span!(DEBUG, "request", request_id = "r-1");
        let _entered = span.enter();
        let inner = crate::span!(DEBUG, "handler");
        let _inner = inner.enter();
        crate::warn!(attempt = 2_u32, error_kind = "timeout", "upstream slow");
    });
    crate::info!("outside every capture");
    assert_eq!(
        logs.text(),
        format!(
            "WARN {} request{{request_id=r-1}}: handler: upstream slow attempt=2 error_kind=timeout\n",
            module_path!()
        )
    );
    let event = &logs.events()[0];
    assert_eq!(event.level, Level::Warn);
    assert_eq!(event.field("error_kind"), Some("timeout"));
    assert_eq!(event.field("missing"), None);
}

/// Two captures in the same test see only their own events.
#[test]
fn captures_are_isolated() {
    let (first, second) = (CapturedLogs::new(), CapturedLogs::new());
    first.capture(|| crate::info!("first"));
    second.capture(|| crate::info!("second"));
    assert_eq!(first.events().len(), 1);
    assert_eq!(second.events()[0].message, "second");
    // A clone shares the events.
    let shared = first.clone();
    shared.capture(|| crate::info!("again"));
    assert_eq!(first.events().len(), 2);
}

/// `capture_future` captures every poll of the future.
#[test]
fn capture_future_captures_every_poll() {
    let logs = CapturedLogs::new();
    let future = logs.capture_future(async {
        crate::info!("before yield");
        YieldOnce(false).await;
        crate::info!("after yield");
        7
    });
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    let output = loop {
        if let std::task::Poll::Ready(output) = future.as_mut().poll(&mut context) {
            break output;
        }
        crate::info!("between polls, not captured");
    };
    assert_eq!(output, 7);
    let messages: Vec<_> = logs
        .events()
        .into_iter()
        .map(|event| event.message)
        .collect();
    assert_eq!(messages, ["before yield", "after yield"]);
}

/// Pending once, then ready.
struct YieldOnce(bool);

impl std::future::Future for YieldOnce {
    type Output = ();

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        if self.0 {
            std::task::Poll::Ready(())
        } else {
            self.0 = true;
            std::task::Poll::Pending
        }
    }
}
