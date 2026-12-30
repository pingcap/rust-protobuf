//! Macro tokens retain the edition of their definition. This lets the Rust
//! 2015 runtime use native futures without changing its module resolution.

#![no_std]

/// Create a lazy, unboxed future that owns its captures.
#[macro_export]
macro_rules! async_move {
    ($($body:tt)*) => { async move { $($body)* } };
}

/// Await a future inside an `async_move!` block.
#[macro_export]
macro_rules! await_future {
    ($future:expr) => {
        ($future).await
    };
}
