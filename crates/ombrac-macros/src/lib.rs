//! The log macros of `tracing`, which do nothing without the `tracing` feature.
//!
//! What is logged counts as used in any case, so that code which only prepares
//! it needs no conditions. It is not evaluated without the feature.

#[cfg(feature = "tracing")]
pub use tracing::{debug, error, info, trace, warn};

#[cfg(not(feature = "tracing"))]
#[macro_export]
macro_rules! trace {
    ($($arg:tt)*) => { $crate::__discard!($($arg)*) };
}

#[cfg(not(feature = "tracing"))]
#[macro_export]
macro_rules! debug {
    ($($arg:tt)*) => { $crate::__discard!($($arg)*) };
}

#[cfg(not(feature = "tracing"))]
#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => { $crate::__discard!($($arg)*) };
}

#[cfg(not(feature = "tracing"))]
#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => { $crate::__discard!($($arg)*) };
}

#[cfg(not(feature = "tracing"))]
#[macro_export]
macro_rules! error {
    ($($arg:tt)*) => { $crate::__discard!($($arg)*) };
}

/// Takes fields such as `name`, `name = value` or `name = %value`, followed by
/// a message with its arguments.
#[cfg(not(feature = "tracing"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __discard {
    (@each) => {};
    (@each $name:ident = %$value:expr $(, $($rest:tt)*)?) => {
        let _ = &$value;
        $crate::__discard!(@each $($($rest)*)?);
    };
    (@each $name:ident = ?$value:expr $(, $($rest:tt)*)?) => {
        let _ = &$value;
        $crate::__discard!(@each $($($rest)*)?);
    };
    (@each $name:ident = $value:expr $(, $($rest:tt)*)?) => {
        let _ = &$value;
        $crate::__discard!(@each $($($rest)*)?);
    };
    (@each $name:ident $(, $($rest:tt)*)?) => {
        let _ = &$name;
        $crate::__discard!(@each $($($rest)*)?);
    };
    (@each $($message:tt)+) => {
        let _ = ::core::format_args!($($message)+);
    };
    ($($arg:tt)*) => {
        if false {
            $crate::__discard!(@each $($arg)*);
        }
    };
}

#[cfg(test)]
mod tests {
    #[test]
    fn arguments_are_used_but_not_evaluated() {
        let mut evaluated = false;
        let mut value = || {
            evaluated = true;
            1
        };
        let (name, error) = ("name", "error");

        crate::trace!("message");
        crate::debug!("{name} {}", value());
        crate::info!(name, count = value(), error = %error, "message {name}",);
        crate::warn!(error = ?error, "message");
        crate::error!(name, error = %error);

        // Without a subscriber, `tracing` does not evaluate them either.
        assert!(!evaluated);
    }
}
