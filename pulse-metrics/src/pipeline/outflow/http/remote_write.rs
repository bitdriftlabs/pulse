// pulse - bitdrift's observability proxy
// Copyright Bitdrift, Inc. All rights reserved.
//
// Use of this source code is governed by a source available license that can be found in the
// LICENSE file or at:
// https://polyformproject.org/licenses/strict/1.0.0.txt

#[cfg(test)]
#[path = "./remote_write_test.rs"]
mod remote_write_test;

use super::retry_offload::{OffloadQueue, SerializedOffloadRequest, create_offload_queue};
use crate::batch::{Batch, BatchBuilder};
use crate::clients::http::{
  HttpRemoteWriteClient,
  HttpRemoteWriteError,
  HyperHttpRemoteWriteClient,
};
use crate::clients::retry::make_retry;
use crate::pipeline::config::{
  DEFAULT_CONNECT_TIMEOUT,
  DEFAULT_REQUEST_TIMEOUT,
  default_max_in_flight,
};
use crate::pipeline::outflow::http::retry_offload::maybe_queue_for_retry;
use crate::pipeline::outflow::{OutflowFactoryContext, OutflowStats, PipelineOutflow};
use crate::pipeline::time::{RealTimeProvider, TimeProvider};
use crate::protos::metric::ParsedMetric;
use crate::protos::prom::RemoteWriteSample;
use async_trait::async_trait;
use bd_backoff::{ExponentialBackoffBuilder, SystemClock};
use bd_log_util::warn_every;
use bd_otlp_metrics::{BackoffFactory, DeliveryEngine, DeliveryObserver};
use bd_server_stats::stats::{AutoGauge, Scope};
use bd_shutdown::{ComponentShutdown, ComponentStatus};
use bd_time::{ProtoDurationExt, TimeDurationExt};
use bytes::Bytes;
use http::HeaderMap;
use itertools::Either;
use prometheus::{Histogram, IntCounter, IntGauge};
use protobuf::MessageField;
use protobuf::well_known_types::duration::Duration;
use pulse_common::LossyIntToFloat;
use pulse_common::proto::ProtoDurationToStdDuration;
use pulse_protobuf::protos::pulse::config::common::v1::retry::RetryPolicy;
use pulse_protobuf::protos::pulse::config::outflow::v1::outflow_common::{
  HttpRemoteWriteAuthConfig,
  RequestHeader,
};
use pulse_protobuf::protos::pulse::config::outflow::v1::queue_policy::QueuePolicy;
use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};
use time::ext::NumericalDuration;
use tokio::sync::Semaphore;

const DEFAULT_BATCH_MAX_SAMPLES: u64 = 1000;

type RequestDeserializer = Arc<dyn Fn(&[u8]) -> String + Send + Sync>;

//
// HttpRemoteWriteOutflowStats
//

#[derive(Clone)]
struct HttpRemoteWriteOutflowStats {
  outflow_stats: OutflowStats,
  requests_fail: IntCounter,
  requests_in_flight: IntGauge,
  requests_retry: IntCounter,
  requests_total: IntCounter,
  requests_time: Histogram,
  requests_size: Histogram,
  requests_split: IntCounter,
  offload_queue_tx: IntCounter,
  offload_queue_rx: IntCounter,
  tx_bytes: IntCounter,
}

impl DeliveryObserver for HttpRemoteWriteOutflowStats {
  fn request_sent(&self, request_size: usize) {
    self.tx_bytes.inc_by(request_size as u64);
  }

  fn request_retry(&self) {
    self.requests_retry.inc();
  }
}

impl HttpRemoteWriteOutflowStats {
  fn new(outflow_stats: OutflowStats) -> Self {
    let stats = outflow_stats.stats.clone();
    Self {
      outflow_stats,
      requests_fail: stats.counter("requests_fail"),
      requests_in_flight: stats.gauge("requests_in_flight"),
      requests_retry: stats.counter("requests_retry"),
      requests_total: stats.counter("requests_total"),
      requests_time: stats.histogram("requests_time"),
      requests_size: stats.histogram_with_buckets(
        "requests_size",
        &[
          65536.0,     // 64 KiB
          131_072.0,   // 128 KiB
          262_144.0,   // 256 KiB
          393_216.0,   // 384 KiB
          524_288.0,   // 512 KiB
          786_432.0,   // 768 KiB
          1_048_576.0, // 1 MiB
          1_310_720.0, // 1.25 MiB
          1_572_864.0, // 1.5 MiB
        ],
      ),
      requests_split: stats.counter("requests_split"),
      offload_queue_tx: stats.counter("offload_queue_tx"),
      offload_queue_rx: stats.counter("offload_queue_rx"),
      tx_bytes: stats.counter("tx_bytes"),
    }
  }
}

//
// SendRequest
//

enum SendRequest {
  // Request coming from the standard inflow/batch system.
  Normal {
    compressed_write_requests: Vec<Bytes>,
    received_at: Vec<Instant>,
    extra_headers: Option<Arc<HeaderMap>>,
  },
  // Request that is being retried off the offload queue.
  OffloadQueue {
    serialized: SerializedOffloadRequest,
  },
}

//
// HttpRemoteWriteOutflow
//

// An outflow that writes to an HTTP remote write capable endpoint.
pub struct HttpRemoteWriteOutflow {
  name: String,
  stats: HttpRemoteWriteOutflowStats,
  delivery: Arc<DeliveryEngine>,
  delivery_timeout: StdDuration,
  batch_router: Arc<dyn BatchRouter>,
  offload_queue: Option<Arc<dyn OffloadQueue>>,
  semaphore: Arc<Semaphore>,
  max_in_flight: usize,
  retry_policy: RetryPolicy,
  request_deserializer: RequestDeserializer,
}

impl HttpRemoteWriteOutflow {
  pub(crate) async fn new(
    request_timeout: MessageField<Duration>,
    connect_timeout: MessageField<Duration>,
    retry_policy: RetryPolicy,
    max_in_flight: Option<u64>,
    batch_router: Arc<dyn BatchRouter>,
    send_to: String,
    auth_config: Option<HttpRemoteWriteAuthConfig>,
    core_request_headers: &[(&str, &str)],
    config_request_headers: Vec<RequestHeader>,
    context: OutflowFactoryContext,
    pool_idle_timeout: MessageField<Duration>,
    request_deserializer: RequestDeserializer,
  ) -> anyhow::Result<Arc<Self>> {
    let request_timeout = request_timeout.unwrap_duration_or(DEFAULT_REQUEST_TIMEOUT);
    let connect_timeout = connect_timeout.unwrap_duration_or(DEFAULT_CONNECT_TIMEOUT);
    let client = Arc::new(
      HyperHttpRemoteWriteClient::new(
        send_to,
        request_timeout,
        connect_timeout,
        auth_config,
        core_request_headers,
        config_request_headers,
        pool_idle_timeout
          .map(|d| d.to_time_duration())
          .into_option(),
      )
      .await?,
    );
    Self::new_with_client_and_backoff(
      retry_policy,
      max_in_flight,
      batch_router,
      context.name,
      context.stats,
      client,
      Arc::new(|| Box::new(ExponentialBackoffBuilder::<SystemClock, _>::new_infinite().build())),
      request_timeout.unsigned_abs(),
      context.shutdown_trigger_handle.make_shutdown(),
      request_deserializer,
    )
    .await
  }

  async fn new_with_client_and_backoff(
    retry_policy: RetryPolicy,
    max_in_flight: Option<u64>,
    batch_router: Arc<dyn BatchRouter>,
    name: String,
    stats: OutflowStats,
    client: Arc<dyn HttpRemoteWriteClient>,
    backoff: BackoffFactory,
    delivery_timeout: StdDuration,
    shutdown: ComponentShutdown,
    request_deserializer: RequestDeserializer,
  ) -> anyhow::Result<Arc<Self>> {
    let retry = make_retry(&retry_policy)?;
    let offload_queue = if let Some(queue_type) = retry_policy
      .offload_queue
      .as_ref()
      .and_then(|offload_queue| offload_queue.queue_type.as_ref())
    {
      Some(create_offload_queue(queue_type).await?)
    } else {
      None
    };

    let max_in_flight = max_in_flight
      .unwrap_or(default_max_in_flight())
      .try_into()
      .unwrap();
    let semaphore = Arc::new(Semaphore::new(max_in_flight));

    let stats = HttpRemoteWriteOutflowStats::new(stats);
    let delivery = Arc::new(DeliveryEngine::new(
      client,
      retry,
      backoff,
      Arc::new(stats.clone()),
    ));
    let outflow = Arc::new(Self {
      name,
      stats,
      delivery,
      delivery_timeout,
      batch_router,
      offload_queue,
      semaphore,
      max_in_flight,
      retry_policy,
      request_deserializer,
    });

    let cloned_outflow = outflow.clone();
    let cloned_shutdown = shutdown.clone();
    tokio::spawn(async move { cloned_outflow.send_task(cloned_shutdown).await });
    if outflow.offload_queue.is_some() {
      let cloned_outflow = outflow.clone();
      tokio::spawn(async move { cloned_outflow.offload_queue_task(shutdown).await });
    }

    Ok(outflow)
  }

  async fn send_request(self: Arc<Self>, send_request: SendRequest, shutdown: ComponentShutdown) {
    let permit = self.semaphore.clone().acquire_owned().await.unwrap();
    let auto_requests_in_flight = AutoGauge::new(self.stats.requests_in_flight.clone());

    tokio::spawn(async move {
      let (compressed_write_requests, num_metrics, received_at, extra_headers) = match send_request
      {
        SendRequest::Normal {
          compressed_write_requests,
          received_at,
          extra_headers,
        } => (
          compressed_write_requests,
          received_at.len().try_into().unwrap(),
          Some(received_at),
          extra_headers,
        ),
        SendRequest::OffloadQueue { serialized } => (
          vec![serialized.compressed_write_request()],
          serialized.num_metrics(),
          None,
          serialized.extra_headers(),
        ),
      };

      log::debug!("sending batch of {num_metrics} metric(s)");
      if compressed_write_requests.len() > 1 {
        self
          .stats
          .requests_split
          .inc_by(compressed_write_requests.len() as u64);
      }
      for compressed_write_request in compressed_write_requests {
        self
          .stats
          .requests_size
          .observe(compressed_write_request.len().lossy_to_f64());
        let time = self.stats.requests_time.start_timer();
        let res = self
          .delivery
          .send_with_timeout(
            compressed_write_request.clone(),
            extra_headers.as_ref().map(std::convert::AsRef::as_ref),
            shutdown.component_status() == ComponentStatus::PendingShutdown,
            self.delivery_timeout,
          )
          .await;

        drop(time);
        self.stats.requests_total.inc();

        match res {
          Ok(()) => {
            self
              .stats
              .outflow_stats
              .messages_outgoing_success
              .inc_by(num_metrics);
          },
          Err(e) => {
            // This is incremented whether we offload or not, so that we get accurate SR for
            // upstream. Alarming should happen on drops.
            self.stats.requests_fail.inc();

            if maybe_queue_for_retry(
              self.offload_queue.as_ref(),
              &self.retry_policy.offload_queue,
              &e,
              SerializedOffloadRequest::new(
                &compressed_write_request,
                extra_headers.clone(),
                num_metrics,
                RealTimeProvider {}.unix_now(),
              ),
              &RealTimeProvider {},
            )
            .await
            {
              self.stats.offload_queue_tx.inc();
              warn_every!(
                15.seconds(),
                "remote write request failed, but sent to retry queue: size={}, outflow=\"{}\": {}",
                compressed_write_request.len(),
                self.name,
                e
              );
              return;
            }

            self
              .stats
              .outflow_stats
              .messages_outgoing_failed
              .inc_by(num_metrics);

            // If this is a Response error, log the deserialized request at trace level
            if let HttpRemoteWriteError::Response(..) = &e {
              log::trace!(
                "remote write request failed with Response error: size={}, outflow=\"{}\", \
                 error=\"{e}\", request content: {}",
                compressed_write_request.len(),
                self.name,
                (self.request_deserializer)(&compressed_write_request)
              );
            }

            warn_every!(
              15.seconds(),
              "remote write request failed: size={}, outflow=\"{}\": {}",
              compressed_write_request.len(),
              self.name,
              e
            );
          },
        }
      }

      // TODO(mattklein123): We don't attempt to serialize received_at for offload given it's an
      // edge case. Perhaps we should do this?
      if let Some(received_at) = received_at {
        self
          .stats
          .outflow_stats
          .messages_e2e_timer_observe(&received_at);
      }

      drop(shutdown);
      drop(permit);
      drop(auto_requests_in_flight);
    });
  }

  async fn offload_queue_task(self: Arc<Self>, mut shutdown: ComponentShutdown) {
    let cloned_shutdown = shutdown.clone();
    let shutdown_future = shutdown.cancelled();
    tokio::pin!(shutdown_future);

    loop {
      tokio::select! {
        () = &mut shutdown_future => break,
        received = self.offload_queue.as_ref().unwrap().receive_write_requests() => {
          self.clone().process_received_serialized_requests(
            received, cloned_shutdown.clone()).await;
        }
      }
    }

    drop(cloned_shutdown);
  }

  async fn process_received_serialized_requests(
    self: Arc<Self>,
    received: anyhow::Result<Vec<SerializedOffloadRequest>>,
    shutdown: ComponentShutdown,
  ) {
    let serialized_requests = match received {
      Ok(serialized_requests) => serialized_requests,
      Err(e) => {
        warn_every!(15.seconds(), "failed to received from offload queue: {e}");
        1.seconds().sleep().await;
        return;
      },
    };

    log::debug!(
      "received {} request(s) from offload queue",
      serialized_requests.len()
    );
    self
      .stats
      .offload_queue_rx
      .inc_by(serialized_requests.len().try_into().unwrap());
    for serialized in serialized_requests {
      self
        .clone()
        .send_request(SendRequest::OffloadQueue { serialized }, shutdown.clone())
        .await;
    }
  }

  // Task used to forward batches to the remote client.
  async fn send_task(self: Arc<Self>, shutdown: ComponentShutdown) {
    loop {
      let Some(batch_set) = self
        .batch_router
        .next_batch_set(Some(self.max_in_flight))
        .await
      else {
        return;
      };

      for batch in batch_set {
        let HttpBatch::Complete {
          compressed_write_requests,
          received_at,
          extra_headers,
        } = batch
        else {
          unreachable!()
        };

        log::debug!("processing batch of {} metric(s)", received_at.len());
        self
          .clone()
          .send_request(
            SendRequest::Normal {
              compressed_write_requests,
              extra_headers,
              received_at,
            },
            shutdown.clone(),
          )
          .await;
      }
    }
  }
}

#[async_trait]
impl PipelineOutflow for HttpRemoteWriteOutflow {
  async fn recv_samples(&self, samples: Vec<ParsedMetric>) {
    self.batch_router.send(BatchSubmission::Parsed(samples));
  }
}

//
// BatchRouter
//

pub enum BatchSubmission {
  Parsed(Vec<ParsedMetric>),
  Prepared(Vec<RemoteWriteSample>),
}

impl BatchSubmission {
  pub(in crate::pipeline::outflow) fn into_samples(
    self,
  ) -> impl Iterator<Item = RemoteWriteSample> {
    match self {
      Self::Parsed(samples) => Either::Left(samples.into_iter().map(RemoteWriteSample::Parsed)),
      Self::Prepared(samples) => Either::Right(samples.into_iter()),
    }
  }
}

// Wraps potentially routing batches differently.
#[async_trait]
pub trait BatchRouter: Send + Sync {
  fn send(&self, samples: BatchSubmission);
  async fn next_batch_set(&self, max_items: Option<usize>) -> Option<Vec<HttpBatch>>;
}

//
// DefaultBatchRouter
//

// Default router which just forwards on.
pub struct DefaultBatchRouter {
  builder: Arc<BatchBuilder<RemoteWriteSample, HttpBatch>>,
}

impl DefaultBatchRouter {
  pub(crate) fn new(
    batch_max_samples: Option<u64>,
    batch_max_size: Option<u64>,
    queue_policy: &QueuePolicy,
    scope: &Scope,
    shutdown: ComponentShutdown,
    extra_headers: Option<Arc<HeaderMap>>,
    finisher: Arc<dyn Fn(Vec<RemoteWriteSample>) -> Bytes + Send + Sync>,
  ) -> Self {
    Self {
      builder: Self::make_batch_builder(
        batch_max_samples,
        batch_max_size,
        queue_policy,
        scope,
        shutdown,
        extra_headers,
        finisher,
      ),
    }
  }

  #[allow(clippy::needless_pass_by_value)] // Spurious
  pub(crate) fn make_batch_builder(
    batch_max_samples: Option<u64>,
    batch_max_size: Option<u64>,
    queue_policy: &QueuePolicy,
    scope: &Scope,
    shutdown: ComponentShutdown,
    extra_headers: Option<Arc<HeaderMap>>,
    finisher: Arc<dyn Fn(Vec<RemoteWriteSample>) -> Bytes + Send + Sync>,
  ) -> Arc<BatchBuilder<RemoteWriteSample, HttpBatch>> {
    let batch_max_samples: usize = batch_max_samples
      .unwrap_or(DEFAULT_BATCH_MAX_SAMPLES)
      .try_into()
      .unwrap();

    BatchBuilder::new(
      scope,
      queue_policy,
      move || {
        HttpBatch::new(
          batch_max_samples,
          batch_max_size.map(|s| s.try_into().unwrap()),
          extra_headers.clone(),
          finisher.clone(),
        )
      },
      shutdown,
    )
  }
}

#[async_trait]
impl BatchRouter for DefaultBatchRouter {
  fn send(&self, samples: BatchSubmission) {
    self.builder.send(samples.into_samples());
  }

  async fn next_batch_set(&self, max_items: Option<usize>) -> Option<Vec<HttpBatch>> {
    self.builder.next_batch_set(max_items).await
  }
}

//
// HttpBatch
//

// Metric batches that will be written to Prometheus remote write endpoints.
pub enum HttpBatch {
  Building {
    samples: Vec<RemoteWriteSample>,
    max_samples: usize,
    max_size: Option<usize>,
    extra_headers: Option<Arc<HeaderMap>>,
    finisher: Arc<dyn Fn(Vec<RemoteWriteSample>) -> Bytes + Send + Sync>,
  },
  Complete {
    compressed_write_requests: Vec<Bytes>,
    received_at: Vec<Instant>,
    extra_headers: Option<Arc<HeaderMap>>,
  },
}

impl HttpBatch {
  fn new(
    max_samples: usize,
    max_size: Option<usize>,
    extra_headers: Option<Arc<HeaderMap>>,
    finisher: Arc<dyn Fn(Vec<RemoteWriteSample>) -> Bytes + Send + Sync>,
  ) -> Self {
    Self::Building {
      samples: Vec::with_capacity(max_samples),
      max_samples,
      max_size,
      extra_headers,
      finisher,
    }
  }

  fn maybe_split_requests(
    finisher: &(dyn Fn(Vec<RemoteWriteSample>) -> Bytes + Send + Sync),
    samples: Vec<RemoteWriteSample>,
    max_size: Option<usize>,
  ) -> (Vec<Bytes>, usize) {
    // If max_size is set, we may need to split the request. To do this, we clone the samples
    // so that we can split them in half if needed. This is not ideal as this is done for all
    // requests.
    let maybe_cloned_samples = max_size.map(|_| samples.clone());
    let compressed_write_request = (finisher)(samples);
    let (requests, size) = if max_size.is_some_and(|size| compressed_write_request.len() > size) {
      // If the compressed request is larger than the max size, we need to split it.
      // TODO(mattklein123): The requests could still be too large after splitting. We ignore this
      // for now.
      log::debug!(
        "splitting remote write request of size {}",
        compressed_write_request.len()
      );
      let mut first = maybe_cloned_samples.unwrap();
      let rest = first.split_off(first.len() / 2);
      let first = (finisher)(first);
      let rest = (finisher)(rest);
      let size = first.len() + rest.len();
      (vec![first, rest], size)
    } else {
      let size = compressed_write_request.len();
      (vec![compressed_write_request], size)
    };

    (requests, size)
  }
}

impl Batch<RemoteWriteSample> for HttpBatch {
  fn push(&mut self, items: impl Iterator<Item = RemoteWriteSample>) -> Option<usize> {
    let (samples, max_samples) = match self {
      Self::Building {
        samples,
        max_samples,
        ..
      } => (samples, max_samples),
      Self::Complete { .. } => unreachable!(),
    };

    samples.extend(items.take(*max_samples - samples.len()));
    if samples.len() == *max_samples {
      return Some(self.finish());
    }
    None
  }

  fn finish(&mut self) -> usize {
    let (samples, extra_headers, finisher, max_size) = match self {
      Self::Building {
        samples,
        extra_headers,
        finisher,
        max_size,
        ..
      } => (
        std::mem::take(samples),
        std::mem::take(extra_headers),
        finisher,
        *max_size,
      ),
      Self::Complete { .. } => unreachable!(),
    };

    let received_at = samples.iter().map(RemoteWriteSample::received_at).collect();
    let (compressed_write_requests, size) =
      Self::maybe_split_requests(finisher.as_ref(), samples, max_size);
    *self = Self::Complete {
      compressed_write_requests,
      received_at,
      extra_headers,
    };
    size
  }
}
