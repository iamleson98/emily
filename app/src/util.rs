//! Small helpers shared by the async parts of the app.

/// Sleep until `deadline`, or forever when there is none (an unarmed timer in a `select!`).
pub async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// Drop `value` on a blocking thread. For handles whose `Drop` waits (a thread to join, a
/// device to close), which must not stall the event loop.
pub fn drop_off_loop<T: Send + 'static>(value: T) {
    tokio::task::spawn_blocking(move || drop(value));
}
