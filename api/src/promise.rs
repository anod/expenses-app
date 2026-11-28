//! `Promise.all` over two requests that were started together.
//!
//! JavaScript issues both requests at once, settles with the first failure and leaves the other
//! request running unobserved. Spawned tasks give the same behaviour: dropping a `JoinHandle`
//! detaches the task instead of cancelling it. The server's runtime is single-threaded (see
//! `cli::runtime`), so the tasks start, and answer, in argument order like the JavaScript calls.

use tokio::task::{JoinError, JoinHandle};

use crate::error::ApiError;

fn settled<T>(done: Result<Result<T, ApiError>, JoinError>) -> Result<T, ApiError> {
    match done {
        Ok(result) => result,
        Err(_) => Err(ApiError::internal("background request failed")),
    }
}

/// `Promise.all([a, b])`. When both tasks have already failed by the time one is noticed, the
/// first one started settled first.
pub async fn promise_all2<A, B>(
    mut a: JoinHandle<Result<A, ApiError>>,
    mut b: JoinHandle<Result<B, ApiError>>,
) -> Result<(A, B), ApiError> {
    tokio::select! {
        biased;
        done = &mut a => {
            let first = settled(done)?;
            let second = settled((&mut b).await)?;
            Ok((first, second))
        }
        done = &mut b => {
            if a.is_finished() {
                let first = settled((&mut a).await)?;
                let second = settled(done)?;
                return Ok((first, second));
            }
            let second = settled(done)?;
            let first = settled((&mut a).await)?;
            Ok((first, second))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    fn fail<T: Send + 'static>(message: &'static str) -> JoinHandle<Result<T, ApiError>> {
        tokio::spawn(async move { Err(ApiError::internal(message)) })
    }

    fn message(err: ApiError) -> String {
        match err {
            ApiError::Internal(text) => text,
            other => panic!("unexpected error {other:?}"),
        }
    }

    #[tokio::test]
    async fn both_values_come_back_in_argument_order() {
        let a = tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(40)).await;
            Ok::<_, ApiError>(1)
        });
        let b = tokio::spawn(async { Ok::<_, ApiError>("two") });
        assert_eq!(promise_all2(a, b).await.unwrap(), (1, "two"));
    }

    #[tokio::test]
    async fn the_first_failure_in_time_wins_and_the_slow_task_still_finishes() {
        let finished = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&finished);
        let slow = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            flag.store(true, Ordering::SeqCst);
            Err::<(), _>(ApiError::internal("late"))
        });
        let quick = tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            Err::<(), _>(ApiError::internal("early"))
        });
        let err = promise_all2(slow, quick).await.unwrap_err();
        assert_eq!(message(err), "early");
        assert!(!finished.load(Ordering::SeqCst));
        for _ in 0..100 {
            if finished.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the losing task was cancelled instead of finishing");
    }

    #[tokio::test]
    async fn a_failure_in_the_first_argument_wins_when_both_fail_together() {
        let err = promise_all2(fail::<()>("first"), fail::<()>("second"))
            .await
            .unwrap_err();
        assert_eq!(message(err), "first");
    }

    #[tokio::test]
    async fn a_failure_after_a_success_is_reported() {
        let ok = tokio::spawn(async { Ok::<_, ApiError>(7) });
        let err = promise_all2(ok, fail::<()>("boom")).await.unwrap_err();
        assert_eq!(message(err), "boom");
    }

    #[tokio::test]
    async fn a_panicking_task_is_an_internal_error() {
        let panicking = tokio::spawn(async {
            if true {
                panic!("synthetic panic");
            }
            Ok::<(), ApiError>(())
        });
        let ok = tokio::spawn(async { Ok::<_, ApiError>(()) });
        let err = promise_all2(panicking, ok).await.unwrap_err();
        assert_eq!(message(err), "background request failed");
    }
}
