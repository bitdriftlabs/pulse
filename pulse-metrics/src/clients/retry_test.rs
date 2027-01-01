// pulse - bitdrift's observability proxy
// Copyright Bitdrift, Inc. All rights reserved.
//
// Use of this source code is governed by a source available license that can be found in the
// LICENSE file or at:
// https://polyformproject.org/licenses/strict/1.0.0.txt

use crate::clients::retry::make_retry;
use crate::test::ZeroBackoff;
use anyhow::anyhow;
use bd_otlp_metrics::RetryError;
use futures::poll;
use matches::assert_matches;
use pulse_protobuf::protos::pulse::config::common::v1::retry::RetryPolicy;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::Poll;
use tokio::pin;
use tokio::sync::Notify;

#[tokio::test]
async fn retry() {
  let retry = make_retry(&RetryPolicy::default()).unwrap();

  // Successful request.
  retry
    .retry_notify(
      &mut ZeroBackoff,
      || async { Ok::<_, RetryError<anyhow::Error>>(()) },
      || unreachable!(),
    )
    .await
    .unwrap();

  // Make sure we can do at least one retry with the default budget of 10%.
  let calls = Arc::new(AtomicU64::default());
  let mut retries = 0;
  retry
    .retry_notify(
      &mut ZeroBackoff,
      || async {
        if 0 == calls.fetch_add(1, Ordering::Relaxed) {
          Err(RetryError::Transient {
            err: anyhow!("error"),
            retry_after: None,
          })
        } else {
          Ok::<_, RetryError<anyhow::Error>>(())
        }
      },
      || retries += 1,
    )
    .await
    .unwrap();
  assert_eq!(1, retries);
  assert_eq!(2, calls.load(Ordering::Relaxed));
}

#[tokio::test]
async fn max_retries() {
  let retry = make_retry(&RetryPolicy {
    max_retries: Some(0),
    ..Default::default()
  })
  .unwrap();

  let calls = Arc::new(AtomicU64::default());
  retry
    .retry_notify(
      &mut ZeroBackoff,
      || async {
        calls.fetch_add(1, Ordering::Relaxed);
        Err::<(), _>(RetryError::Transient {
          err: anyhow!("error"),
          retry_after: None,
        })
      },
      || unreachable!(),
    )
    .await
    .unwrap_err();
  assert_eq!(1, calls.load(Ordering::Relaxed));
}

#[tokio::test]
async fn over_budget() {
  let retry = make_retry(&RetryPolicy::default()).unwrap();

  // Create a request with a retry that is pending until we notify it.
  let calls = Arc::new(AtomicU64::default());
  let retries = Arc::new(AtomicU64::default());
  let notify = Arc::new(Notify::new());
  let mut backoff = ZeroBackoff;
  let request1_future = retry.retry_notify(
    &mut backoff,
    || async {
      if 0 == calls.fetch_add(1, Ordering::Relaxed) {
        Err(RetryError::Transient {
          err: anyhow!("error"),
          retry_after: None,
        })
      } else {
        notify.notified().await;
        Ok(1)
      }
    },
    || {
      retries.fetch_add(1, Ordering::Relaxed);
    },
  );
  pin!(request1_future);
  assert_matches!(poll!(request1_future.as_mut()), Poll::Pending);
  assert_eq!(1, retries.load(Ordering::Relaxed));

  // This request should not be able to retry because it is over budget.
  retry
    .retry_notify(
      &mut ZeroBackoff,
      || async {
        Err::<u64, _>(RetryError::Transient {
          err: anyhow!("error"),
          retry_after: None,
        })
      },
      || unreachable!(),
    )
    .await
    .unwrap_err();

  // Now release the first request.
  notify.notify_one();
  request1_future.await.unwrap();

  // There should be budget for a retry now.
  let calls = Arc::new(AtomicU64::default());
  let mut retries = 0;
  retry
    .retry_notify(
      &mut ZeroBackoff,
      || async {
        if 0 == calls.fetch_add(1, Ordering::Relaxed) {
          Err(RetryError::Transient {
            err: anyhow!("error"),
            retry_after: None,
          })
        } else {
          Ok::<_, RetryError<anyhow::Error>>(())
        }
      },
      || retries += 1,
    )
    .await
    .unwrap();
  assert_eq!(1, retries);
  assert_eq!(2, calls.load(Ordering::Relaxed));
}
