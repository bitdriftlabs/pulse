// pulse - bitdrift's observability proxy
// Copyright Bitdrift, Inc. All rights reserved.
//
// Use of this source code is governed by a source available license that can be found in the
// LICENSE file or at:
// https://polyformproject.org/licenses/strict/1.0.0.txt

#![allow(clippy::result_large_err)]

use super::*;
use crate::clients::http::{HttpRemoteWriteError, MockHttpRemoteWriteClient};
use crate::pipeline::outflow::prom::make_prom_batch_router;
use crate::protos::metric::DownstreamId;
use crate::test::{TestDownstreamIdProvider, ZeroBackoff, make_carbon_wire_protocol};
use bd_proto::protos::prometheus::prompb::remote::WriteRequest;
use bd_server_stats::stats::Collector;
use bd_shutdown::ComponentShutdownTrigger;
use bd_time::ToProtoDuration;
use http::StatusCode;
use outflow::v1::prom_remote_write::PromRemoteWriteClientConfig;
use outflow::v1::queue_policy::QueuePolicy;
use prom_remote_write::prom_remote_write_server_config::ParseConfig;
use protobuf::Message;
use pulse_protobuf::protos::pulse::config::inflow::v1::prom_remote_write;
use pulse_protobuf::protos::pulse::config::outflow;
use std::time::Duration;
use time::ext::{NumericalDuration, NumericalStdDuration};
use tokio::sync::mpsc;
use tokio::time::timeout;

async fn setup_test(
  client: MockHttpRemoteWriteClient,
  backoff: BackoffFactory,
) -> (Arc<HttpRemoteWriteOutflow>, ComponentShutdownTrigger) {
  let config = PromRemoteWriteClientConfig {
    max_in_flight: Some(1),
    send_to: "http://localhost/api/v1/prom/write".into(),
    request_timeout: 10.seconds().into_proto(),
    queue_policy: Some(QueuePolicy {
      batch_fill_wait: 5.seconds().into_proto(),
      queue_max_bytes: Some(u64::MAX),
      ..Default::default()
    })
    .into(),
    batch_max_samples: Some(5),
    metadata_only: false,
    auth: None.into(),
    ..Default::default()
  };

  let scope = Collector::default().scope("stats");
  let outflow_stats = OutflowStats::new(&scope, "test");
  let shutdown_trigger = ComponentShutdownTrigger::default();
  let batch_router =
    make_prom_batch_router(&config, &outflow_stats, shutdown_trigger.make_shutdown());

  let outflow = HttpRemoteWriteOutflow::new_with_client_and_backoff(
    RetryPolicy::default(),
    Some(1),
    batch_router,
    "test".to_string(),
    outflow_stats,
    Arc::new(client),
    backoff,
    config
      .request_timeout
      .unwrap_duration_or(DEFAULT_REQUEST_TIMEOUT)
      .unsigned_abs(),
    shutdown_trigger.make_shutdown(),
    Arc::new(|_| "test request".to_string()),
  )
  .await
  .unwrap();

  (outflow, shutdown_trigger)
}

fn generate_samples(n: usize) -> Vec<ParsedMetric> {
  let parsed_metric = ParsedMetric::try_from_wire_protocol(
    "node_request.count 1 100 source=hello".into(),
    &make_carbon_wire_protocol(),
    Instant::now(),
    DownstreamId::LocalOrigin,
  )
  .unwrap();
  (1 ..= n)
    .map(|i| {
      let mut metric = parsed_metric.metric().clone();
      metric.timestamp = i as u64;
      ParsedMetric::new(
        metric,
        parsed_metric.source().clone(),
        parsed_metric.received_at(),
        DownstreamId::LocalOrigin,
      )
    })
    .collect()
}

fn decode_body(compressed_write_request: &[u8]) -> anyhow::Result<WriteRequest> {
  let decompressed = snap::raw::Decoder::new().decompress_vec(compressed_write_request)?;
  let r = WriteRequest::parse_from_bytes(&decompressed)?;
  Ok(r)
}

fn expect_send_write_request(
  mock_client: &mut MockHttpRemoteWriteClient,
  call_count_tx: mpsc::Sender<()>,
  n_expected_samples: usize,
  times: usize,
  result: impl Fn() -> Result<(), HttpRemoteWriteError> + Send + 'static,
) {
  mock_client
    .expect_send_write_request()
    .times(times)
    .returning(move |bytes, _| {
      let write_request: WriteRequest = decode_body(&bytes).unwrap();
      let (metrics, errors) = ParsedMetric::from_write_request(
        write_request,
        Instant::now(),
        &ParseConfig::default(),
        &TestDownstreamIdProvider {},
      );
      assert_eq!(errors, []);
      log::debug!("got {} metric(s)", metrics.len());
      assert_eq!(metrics.len(), n_expected_samples);
      call_count_tx.try_send(()).unwrap();
      result()
    });
}

#[allow(clippy::needless_pass_by_ref_mut)] // Spurious
async fn wait_for(call_count_rx: &mut mpsc::Receiver<()>, n_expected_calls: usize) {
  timeout(Duration::from_millis(100), async {
    let mut n_calls = 0;
    while call_count_rx.recv().await == Some(()) {
      n_calls += 1;
      if n_calls >= n_expected_calls {
        return;
      }
    }
  })
  .await
  .unwrap();
}

#[tokio::test]
async fn prom_remote_write_outflow_success() {
  let (call_count_tx, _call_count_rx) = mpsc::channel::<()>(100);
  let mut mock_client = MockHttpRemoteWriteClient::new();
  let samples = generate_samples(13);

  // First batch will have 3 metrics (LIFO)
  expect_send_write_request(&mut mock_client, call_count_tx.clone(), 3, 1, || Ok(()));

  // 2nd two batches will have 5 metrics each (LIFO)
  expect_send_write_request(&mut mock_client, call_count_tx.clone(), 5, 2, || Ok(()));

  let (prom_outflow, shutdown_trigger) =
    setup_test(mock_client, Arc::new(|| Box::new(ZeroBackoff))).await;

  prom_outflow.recv_samples(samples).await;

  drop(prom_outflow);
  timeout(250.std_milliseconds(), shutdown_trigger.shutdown())
    .await
    .unwrap();
}

#[tokio::test]
async fn prom_remote_write_outflow_retries() {
  let (call_count_tx, mut call_count_rx) = mpsc::channel::<()>(100);
  let mut mock_client = MockHttpRemoteWriteClient::new();
  let samples = generate_samples(10);

  // Return a permanent error for the first batch.
  expect_send_write_request(&mut mock_client, call_count_tx.clone(), 5, 1, || {
    Err(HttpRemoteWriteError::Response(
      StatusCode::BAD_REQUEST,
      String::new(),
      axum::http::HeaderMap::new(),
    ))
  });

  // Return a transient error for the second batch twice...
  expect_send_write_request(&mut mock_client, call_count_tx.clone(), 5, 2, || {
    Err(HttpRemoteWriteError::Response(
      StatusCode::INTERNAL_SERVER_ERROR,
      String::new(),
      axum::http::HeaderMap::new(),
    ))
  });

  // And then finally succeed.
  expect_send_write_request(&mut mock_client, call_count_tx.clone(), 5, 1, || Ok(()));

  let (prom_outflow, shutdown_trigger) =
    setup_test(mock_client, Arc::new(|| Box::new(ZeroBackoff))).await;

  prom_outflow.recv_samples(samples).await;

  wait_for(&mut call_count_rx, 4).await;
  drop(prom_outflow);
  timeout(250.std_milliseconds(), shutdown_trigger.shutdown())
    .await
    .unwrap();
}

#[tokio::test]
async fn prom_remote_write_outflow_abort_retries() {
  let mut mock_client = MockHttpRemoteWriteClient::new();
  let samples = generate_samples(5);

  // Always fail...
  mock_client
    .expect_send_write_request()
    .returning(move |_, _| {
      Err(HttpRemoteWriteError::Response(
        StatusCode::INTERNAL_SERVER_ERROR,
        String::new(),
        axum::http::HeaderMap::new(),
      ))
    });

  let (prom_outflow, shutdown_trigger) =
    setup_test(mock_client, Arc::new(|| Box::new(ZeroBackoff))).await;

  prom_outflow.recv_samples(samples).await;

  // And then assert that retries are aborted and the component shuts down.
  drop(prom_outflow);
  timeout(250.std_milliseconds(), shutdown_trigger.shutdown())
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn prom_remote_write_outflow_does_not_schedule_retry_past_deadline() {
  let (call_count_tx, mut call_count_rx) = mpsc::channel(1);
  let mut mock_client = MockHttpRemoteWriteClient::new();
  expect_send_write_request(&mut mock_client, call_count_tx, 5, 1, || {
    Err(HttpRemoteWriteError::Response(
      StatusCode::SERVICE_UNAVAILABLE,
      String::new(),
      HeaderMap::new(),
    ))
  });

  let backoff: BackoffFactory = Arc::new(|| {
    Box::new(
      ExponentialBackoffBuilder::<SystemClock, _>::new_infinite()
        .with_initial_interval(20.seconds())
        .with_randomization_factor(0.0)
        .build(),
    )
  });
  let (outflow, shutdown_trigger) = setup_test(mock_client, backoff).await;
  outflow.recv_samples(generate_samples(5)).await;
  wait_for(&mut call_count_rx, 1).await;

  // The retry delay exceeds the 10s timeout, so the request should end without sleeping.
  let permit = timeout(1.std_seconds(), outflow.semaphore.acquire())
    .await
    .unwrap()
    .unwrap();
  assert_eq!(outflow.stats.requests_fail.get(), 1);
  assert_eq!(outflow.stats.requests_retry.get(), 0);
  drop(permit);
  drop(outflow);
  shutdown_trigger.shutdown().await;
}
