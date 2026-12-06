//! The event, span, record and enabled macros.
//!
//! Every macro expands to `tracing` through [`__private`](crate::__private), plus constant
//! assertions over the field names and the message. The assertions are `const _` items, so they
//! are evaluated by `cargo check` and cost nothing at run time; a disabled level evaluates no
//! field expression, exactly as `tracing` does.

/// Munches the shared field grammar for the event and span macros.
///
/// The state is `@mode [head] [checks] [fields]`: `checks` collects one `const _` assertion per
/// field name and `fields` the tokens handed to `tracing`, so a span's deferred `name = _` becomes
/// `tracing`'s `Empty`.
#[doc(hidden)]
#[macro_export]
macro_rules! __fields {
    // An event ends with its plain-literal message.
    (@event [$level:ident] [$($checks:tt)*] [$($fields:tt)*] $message:literal) => {{
        $($checks)*
        const _: () = ::core::assert!(
            $crate::__private::message_is_plain($message),
            "log messages are plain literals without `{{` or `}}`; put values in fields"
        );
        $crate::__private::event!($crate::__private::Level::$level, $($fields)* $message)
    }};
    // A span ends after its last field. The level is checked before the span is built: with
    // `tracing/log` on (actix turns it on) and no dispatcher installed yet, `tracing` evaluates a
    // disabled span's fields to log them through `log`.
    (@span [$level:ident, $name:literal] [$($checks:tt)*] [$($fields:tt)*]) => {{
        $($checks)*
        if $crate::__private::enabled!(
            kind: $crate::__private::Kind::SPAN,
            target: ::core::module_path!(),
            $crate::__private::Level::$level
        ) {
            $crate::__private::wrap_span(
                $crate::__private::span!($crate::__private::Level::$level, $name, $($fields)*)
            )
        } else {
            $crate::Span::none()
        }
    }};
    // `name = _`: a span field recorded later with `record!`.
    (@span $head:tt [$($checks:tt)*] [$($fields:tt)*] $name:ident = _ $(, $($rest:tt)*)?) => {
        $crate::__fields!(@span $head
            [$($checks)* $crate::__check_name!($name);]
            [$($fields)* $name = $crate::__private::Empty,]
            $($($rest)*)?)
    };
    (@$mode:ident $head:tt [$($checks:tt)*] [$($fields:tt)*] $name:ident = % $value:expr $(, $($rest:tt)*)?) => {
        $crate::__fields!(@$mode $head
            [$($checks)* $crate::__check_name!($name);]
            [$($fields)* $name = % $value,]
            $($($rest)*)?)
    };
    (@$mode:ident $head:tt [$($checks:tt)*] [$($fields:tt)*] $name:ident = ? $value:expr $(, $($rest:tt)*)?) => {
        $crate::__fields!(@$mode $head
            [$($checks)* $crate::__check_name!($name); $crate::__check_debug!($name);]
            [$($fields)* $name = ? $value,]
            $($($rest)*)?)
    };
    (@$mode:ident $head:tt [$($checks:tt)*] [$($fields:tt)*] $name:ident = $value:expr $(, $($rest:tt)*)?) => {
        $crate::__fields!(@$mode $head
            [$($checks)* $crate::__check_name!($name);]
            [$($fields)* $name = $value,]
            $($($rest)*)?)
    };
    (@$mode:ident $head:tt [$($checks:tt)*] [$($fields:tt)*] % $name:ident $(, $($rest:tt)*)?) => {
        $crate::__fields!(@$mode $head
            [$($checks)* $crate::__check_name!($name);]
            [$($fields)* % $name,]
            $($($rest)*)?)
    };
    (@$mode:ident $head:tt [$($checks:tt)*] [$($fields:tt)*] ? $name:ident $(, $($rest:tt)*)?) => {
        $crate::__fields!(@$mode $head
            [$($checks)* $crate::__check_name!($name); $crate::__check_debug!($name);]
            [$($fields)* ? $name,]
            $($($rest)*)?)
    };
    (@$mode:ident $head:tt [$($checks:tt)*] [$($fields:tt)*] $name:ident $(, $($rest:tt)*)?) => {
        $crate::__fields!(@$mode $head
            [$($checks)* $crate::__check_name!($name);]
            [$($fields)* $name,]
            $($($rest)*)?)
    };
    (@$mode:ident $head:tt [$($checks:tt)*] [$($fields:tt)*] $($unexpected:tt)*) => {
        ::core::compile_error!(
            "aster_forge_logging accepts `name = value`, `name = %display`, `name = ?debug`, \
             `name`, `%name` and `?name` fields (`name = _` in spans), then a string-literal \
             message for events; no `target:`, `parent:` or `name:` overrides"
        )
    };
}

/// Refuses a field name at compile time: a name on the denylist, an alias of a shared name, and a
/// duration in seconds. The vocabulary checks read the caller's `module_path!()`, which crates
/// still being migrated are exempted by (`fields::PENDING`).
#[doc(hidden)]
#[macro_export]
macro_rules! __check_name {
    ($name:ident) => {
        const _: () = {
            ::core::assert!(
                $crate::__private::name_is_allowed(::core::stringify!($name)),
                ::core::concat!(
                    "field name `",
                    ::core::stringify!($name),
                    "` is on the denylist (aster_forge_logging::fields::DENIED: a secret or ",
                    "personal value, or `message`, which is the event body); rename it to say ",
                    "what the value is"
                )
            );
            let refusal =
                $crate::__private::alias_refusal(::core::module_path!(), ::core::stringify!($name));
            ::core::assert!(refusal.is_empty(), "{}", refusal);
            ::core::assert!(
                $crate::__private::duration_unit_is_allowed(
                    ::core::module_path!(),
                    ::core::stringify!($name),
                ),
                ::core::concat!(
                    "field `",
                    ::core::stringify!($name),
                    "` is a duration in seconds; durations are `<name>_ms`, u64 milliseconds ",
                    "(aster_forge_logging::fields, Durations)"
                )
            );
        };
    };
}

/// Refuses `?` on a classification field at compile time: it takes the enum's `as_str()`.
#[doc(hidden)]
#[macro_export]
macro_rules! __check_debug {
    ($name:ident) => {
        const _: () = ::core::assert!(
            $crate::__private::debug_is_allowed(::core::module_path!(), ::core::stringify!($name)),
            ::core::concat!(
                "field `",
                ::core::stringify!($name),
                "` is a classification (aster_forge_logging::fields::CLASSIFICATIONS): record ",
                "a static string from `as_str()`, not `?`"
            )
        );
    };
}

/// An ERROR event: a Forge-owned invariant broke and there is no caller to return to.
///
/// The grammar is the same for the five level macros: fields first, then a required
/// string-literal message without `{` or `}`. Values go in fields:
///
/// ```
/// # let (mail_outbox_id, attempt, error) = (7_i64, 3_u32, std::io::Error::other("refused"));
/// aster_forge_logging::error!(
///     mail_outbox_id,
///     attempt,
///     error = &error as &dyn std::error::Error,
///     "mail delivered but not marked sent"
/// );
/// ```
///
/// | Field | Records |
/// | --- | --- |
/// | `name = value` | a primitive (integers, floats, `bool`, `&str`) |
/// | `name = %value` | the value's `Display` |
/// | `name = ?value` | the value's `Debug` |
/// | `name`, `%name`, `?name` | shorthand for `name = name` and its sigils |
/// | `error = &e as &dyn std::error::Error` | an error and its source chain (`error.sources`) |
///
/// The target is always the calling module's path. A message with a placeholder does not compile:
///
/// ```compile_fail,E0080
/// let account_id = 7_i64;
/// aster_forge_logging::error!("account {account_id} locked");
/// ```
///
/// Neither do `tracing`'s overrides:
///
/// ```compile_fail
/// aster_forge_logging::error!(target: "elsewhere", "message");
/// ```
#[macro_export]
macro_rules! error {
    ($($input:tt)+) => { $crate::__fields!(@event [ERROR] [] [] $($input)+) };
}

/// A WARN event: degraded but continuing. See [`error!`](crate::error) for the grammar.
#[macro_export]
macro_rules! warn {
    ($($input:tt)+) => { $crate::__fields!(@event [WARN] [] [] $($input)+) };
}

/// An INFO event: a rare state change an operator wants by default. See [`error!`](crate::error)
/// for the grammar.
#[macro_export]
macro_rules! info {
    ($($input:tt)+) => { $crate::__fields!(@event [INFO] [] [] $($input)+) };
}

/// A DEBUG event: what was decided and why. See [`error!`](crate::error) for the grammar.
#[macro_export]
macro_rules! debug {
    ($($input:tt)+) => { $crate::__fields!(@event [DEBUG] [] [] $($input)+) };
}

/// A TRACE event: per-iteration and hot-path detail. See [`error!`](crate::error) for the grammar.
#[macro_export]
macro_rules! trace {
    ($($input:tt)+) => { $crate::__fields!(@event [TRACE] [] [] $($input)+) };
}

/// A [`Span`](crate::Span) for a unit of work: `span!(LEVEL, "name", fields…)`.
///
/// `LEVEL` is `ERROR`, `WARN`, `INFO`, `DEBUG` or `TRACE`; the name is a plain string literal.
/// Fields use the event grammar, plus `name = _` for a field filled later with
/// [`record!`](crate::record). A span disabled at the active level is
/// [`Span::none`](crate::Span::none) and evaluates no field.
///
/// ```
/// use aster_forge_logging::{Instrument, span};
///
/// # async fn demo() {
/// let span = span!(DEBUG, "db_transaction", attempt = 1_u32, outcome = _);
/// async {}.instrument(span).await;
/// # }
/// ```
#[macro_export]
macro_rules! span {
    ($level:ident, $name:literal $(, $($fields:tt)*)?) => {{
        const _: () = ::core::assert!(
            $crate::__private::message_is_plain($name),
            "span names are plain literals without `{{` or `}}`"
        );
        $crate::__fields!(@span [$level, $name] [] [] $($($fields)*)?)
    }};
}

/// Fills a span field declared `name = _`: `record!(span, name = value)`, with `%` and `?` as in
/// events. The name goes through the same compile-time checks; a disabled span evaluates no value.
///
/// ```
/// let span = aster_forge_logging::span!(TRACE, "db_row_lock", outcome = _);
/// aster_forge_logging::record!(span, outcome = "found");
/// // A temporary works too.
/// let _entered = span.enter();
/// aster_forge_logging::record!(aster_forge_logging::Span::current(), outcome = "updated");
/// ```
#[macro_export]
macro_rules! record {
    ($span:expr, $name:ident = % $value:expr) => {
        $crate::__record!($span, $name, $crate::__private::display(&$value))
    };
    ($span:expr, $name:ident = ? $value:expr) => {{
        $crate::__check_debug!($name);
        $crate::__record!($span, $name, $crate::__private::debug(&$value))
    }};
    ($span:expr, $name:ident = $value:expr) => {
        $crate::__record!($span, $name, $value)
    };
}

/// Records into an enabled span only, so a disabled span evaluates no value.
#[doc(hidden)]
#[macro_export]
macro_rules! __record {
    ($span:expr, $name:ident, $value:expr) => {{
        $crate::__check_name!($name);
        // Bound first, so a temporary such as `Span::current()` lives through the record.
        let span = &$span;
        let span = $crate::__private::tracing_span(span);
        if !span.is_disabled() {
            span.record(::core::stringify!($name), $value);
        }
    }};
}

/// Whether an event at `LEVEL` from the calling module would be recorded:
/// `enabled!(DEBUG)`. Guards work done only for logging, such as reading a clock for a duration
/// field.
#[macro_export]
macro_rules! enabled {
    ($level:ident) => {
        $crate::__private::enabled!($crate::__private::Level::$level)
    };
}

#[cfg(test)]
mod tests;
