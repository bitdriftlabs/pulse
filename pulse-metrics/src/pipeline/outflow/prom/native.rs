// pulse - bitdrift's observability proxy
// Copyright Bitdrift, Inc. All rights reserved.
//
// Use of this source code is governed by a source available license that can be found in the
// LICENSE file or at:
// https://polyformproject.org/licenses/strict/1.0.0.txt

#[cfg(test)]
#[path = "./native_test.rs"]
mod tests;

use crate::pipeline::metric_cache::{
  CachedMetric,
  GetOrInitResult,
  MetricCache,
  StateSlotHandle,
  StateSlots,
};
use crate::pipeline::outflow::http::remote_write::{BatchRouter, BatchSubmission, HttpBatch};
use crate::protos::metric::{
  ExponentialHistogramData,
  HistogramResetHint,
  MetricId,
  MetricValue,
  ParsedMetric,
  TagValue,
};
use crate::protos::prom::{
  ChangedTypeTracker,
  NativePoint,
  PreparedNativeSample,
  RemoteWriteSample,
  ToWriteRequestOptions,
  native_series_tags,
};
use crate::protos::prom_native::{HistogramLimits, encode_exemplars};
use async_trait::async_trait;
use bd_proto::protos::prometheus::prompb::types::Histogram;
use parking_lot::Mutex;
use protobuf::Chars;
use std::sync::Arc;

//
// NativeHistogramRouter
//

pub(super) struct NativeHistogramRouter {
  pub(super) inner: Arc<dyn BatchRouter>,
  pub(super) options: ToWriteRequestOptions,
  pub(super) limits: HistogramLimits,
  pub(super) tracker: Arc<ChangedTypeTracker>,
  pub(super) history: Option<HistogramHistory>,
}

#[async_trait]
impl BatchRouter for NativeHistogramRouter {
  fn send(&self, submission: BatchSubmission) {
    let BatchSubmission::Parsed(samples) = submission else {
      unreachable!("native preparation only runs once per outflow");
    };
    if !samples
      .iter()
      .any(|sample| matches!(sample.metric().value, MetricValue::ExponentialHistogram(_)))
    {
      self.inner.send(BatchSubmission::Parsed(samples));
      return;
    }

    let samples = samples
      .into_iter()
      .filter_map(|sample| {
        let MetricValue::ExponentialHistogram(histogram) = &sample.metric().value else {
          return Some(RemoteWriteSample::Parsed(sample));
        };
        let (family, tags) = native_series_tags(&sample, &self.options);
        let wire = self
          .history
          .as_ref()
          .filter(|_| !histogram.stale)
          .map_or_else(
            || self.limits.encode(histogram, None, histogram.reset_hint),
            |history| history.encode(&sample, &family, &tags, histogram, self.limits),
          );
        match wire {
          Ok(wire) => {
            if !histogram.stale && wire.schema < histogram.scale {
              self.tracker.native_downscaled();
            }
            let point = NativePoint {
              wire,
              exemplars: encode_exemplars(histogram),
            };
            let received_at = sample.received_at();
            let (id, ..) = sample.into_metric().0.into_parts();
            Some(RemoteWriteSample::Native(Arc::new(PreparedNativeSample {
              id,
              received_at,
              family,
              tags,
              point,
            })))
          },
          Err(reason) => {
            self.tracker.native_dropped(reason);
            None
          },
        }
      })
      .collect::<Vec<_>>();
    if !samples.is_empty() {
      self.inner.send(BatchSubmission::Prepared(samples));
    }
  }

  async fn next_batch_set(&self, max_items: Option<usize>) -> Option<Vec<HttpBatch>> {
    self.inner.next_batch_set(max_items).await
  }
}

//
// HistogramHistory
//

// Each outflow gets its own slot, even when it shares a metric cache with other destinations.
// This lets different destinations choose different schemas without retaining duplicate caches.
pub(super) struct HistogramHistory {
  cache: Arc<MetricCache>,
  slot: StateSlotHandle,
}

impl HistogramHistory {
  pub(super) fn new(cache: &Arc<MetricCache>) -> Self {
    Self {
      cache: cache.clone(),
      slot: cache.state_slot_handle(),
    }
  }

  fn state_slots(
    &self,
    sample: &ParsedMetric,
    family: &Chars,
    tags: &[TagValue],
  ) -> Option<Arc<StateSlots>> {
    // Only use history on routes that populated the metric cache. An uncached or overflowed
    // sample can still be encoded against the per-point budgets.
    let CachedMetric::Loaded(_, slots) = sample.cached_metric() else {
      return None;
    };

    let name_label = tags
      .iter()
      .position(|tag| tag.tag.as_ref() == b"__name__" && tag.value.as_ref() == family.as_bytes())?;
    let wire_tags = tags[.. name_label].iter().chain(&tags[name_label + 1 ..]);
    let id = sample.metric().get_id();
    if family.as_bytes() == id.name().as_ref() && wire_tags.clone().eq(id.tags()) {
      return Some(slots);
    }

    // Conversion can make different input IDs the same Prometheus series (e.g. tag keys
    // rpc.method and rpc_method). Use the canonical wire identity in the same metric cache,
    // rather than storing independent schema ceilings for aliases. Like any other entry, the
    // additional key is subject to the pipeline's cache limits.
    let wire_id = MetricId::new(
      family.clone().into_bytes(),
      id.mtype(),
      wire_tags.cloned().collect(),
      true,
    )
    .ok()?;
    match self.cache.get_by_id(&wire_id, sample.received_at()) {
      CachedMetric::Loaded(_, slots) => Some(slots),
      CachedMetric::NotInitialized | CachedMetric::Overflow => None,
    }
  }

  fn encode(
    &self,
    sample: &ParsedMetric,
    family: &Chars,
    tags: &[TagValue],
    histogram: &ExponentialHistogramData,
    limits: HistogramLimits,
  ) -> Result<Histogram, &'static str> {
    let Some(slots) = self.state_slots(sample, family, tags) else {
      return limits.encode(histogram, None, histogram.reset_hint);
    };
    let state = match slots.get_or_init(&self.slot, Mutex::<SchemaHistory>::default) {
      GetOrInitResult::Existed(state) | GetOrInitResult::Inserted(state) => state,
    };
    // Serialize admission for this series only, not for the whole outflow. This guard is
    // released before batching or compressing requests.
    state.lock().encode(histogram, limits)
  }
}

//
// SchemaHistory
//

// Track both unchanged and downsampled schemas: a late point must not introduce a coarser
// schema before a newer point that was admitted at the original resolution.
#[derive(Default)]
struct SchemaHistory(Option<SchemaCeiling>);

struct SchemaCeiling {
  time_unix_nano: u64,
  start_time_unix_nano: Option<u64>,
  count: u64,
  schema: i32,
  // A late point must not be rewritten to this schema and inserted into an older segment.
  earliest_late_timestamp_ms: Option<u64>,
}

impl SchemaHistory {
  fn encode(
    &mut self,
    histogram: &ExponentialHistogramData,
    limits: HistogramLimits,
  ) -> Result<Histogram, &'static str> {
    let previous = self.0.as_ref();
    // Compare in destination precision. A late or same-millisecond point must not rewrite the
    // schema of the most recent point. A stale marker alone is not a counter reset.
    let timestamp_ms = histogram.time_unix_nano / 1_000_000;
    let in_order = previous.is_none_or(|last| timestamp_ms > last.time_unix_nano / 1_000_000);
    if previous
      .and_then(|last| last.earliest_late_timestamp_ms)
      .is_some_and(|earliest| timestamp_ms < earliest)
    {
      return Err("late histogram precedes schema change or reset");
    }
    let reset = in_order
      && previous.is_some_and(|last| {
        histogram.reset_hint == HistogramResetHint::Reset
          || histogram.count < last.count
          || histogram.start_time_unix_nano.is_some_and(|start| {
            Some(start) != last.start_time_unix_nano && start >= last.time_unix_nano
          })
      });
    // Increasing the schema mid-epoch can produce a false reset in rate()/increase().
    // https://prometheus.io/docs/specs/native_histograms/#counter-reset-considerations
    let ceiling = previous.filter(|_| !reset).map(|last| last.schema);
    let hint = if reset {
      HistogramResetHint::Reset
    } else {
      histogram.reset_hint
    };
    let wire = limits.encode(histogram, ceiling, hint)?;
    if !in_order {
      return if ceiling.is_some_and(|schema| wire.schema < schema) {
        Err("late histogram requires coarser schema")
      } else {
        Ok(wire)
      };
    }
    self.0 = Some(SchemaCeiling {
      time_unix_nano: histogram.time_unix_nano,
      start_time_unix_nano: histogram.start_time_unix_nano,
      count: histogram.count,
      schema: wire.schema,
      earliest_late_timestamp_ms: if reset {
        Some(timestamp_ms)
      } else {
        previous.and_then(|last| {
          if wire.schema < last.schema {
            Some(last.time_unix_nano / 1_000_000 + 1)
          } else {
            last.earliest_late_timestamp_ms
          }
        })
      },
    });
    Ok(wire)
  }
}
