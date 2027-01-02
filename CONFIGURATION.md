# Configuration overview

Pulse configuration is defined [canonically using Protobuf](pulse-protobuf/proto/pulse/config/).
The proxy loads the configuration in YAML which is internally converted to Protobuf using the
canonical proto3 to YAML mappings.

The root of the configuration is defined in the [bootstrap
config](pulse-protobuf/proto/pulse/config/bootstrap/v1/bootstrap.proto). The bootstrap contains
global configuration for things like the admin endpoint, meta metrics for the proxy, global
Kubernetes configuration, etc. The bootstrap is primarily a wrapper for a *pipeline* which is
a description of how metrics flow through the proxy. The pipeline has three major components:

* Inflows: Inflows receive metrics, either over the network, via scraping, etc.
* Processors: Processors transform metrics.
* Outflows: Outflows send metrics to a remote destination.

The pipeline is a graph in which inflows can send to any number of processors or outflows and
processors can send to any number of processors or outflows.

The proxy pipeline can either be specified inline within the bootstrap via the `pipeline` field,
or can be loaded via a watched filesystem location (typically a Kubernetes config map) via the
`fs_watched_pipeline` field. In the case of a filesystem watched pipeline, if a change is observed
on the filesystem the pipeline will be reloaded in a hitless fashion, thus allowing for seamless
in place configuration changes without restarts.

For further information see the Protobuf documentation and the [examples/](examples/).

## Native histograms

Pulse can forward standard integer counter histograms between OTLP and Prometheus Remote Write v1.
OTLP-to-OTLP forwarding preserves delta and cumulative points; Prometheus output requires a
cumulative point with a recorded sum (or a stale marker). Classic histograms still work unchanged.
Prometheus protobuf scraping and native histogram aggregation are not supported yet.

### Set resolution and budgets per Remote Write outflow

The optional `native_histogram_limits` settings affect only native histogram samples on that
outflow. Pulse does not choose limits based on the URL or authentication method.

| Setting | Default | Controls |
| --- | --- | --- |
| `max_schema` | `8` | Finest bucket spacing to send, from `-4` (coarsest) through `8` (finest). Lowering it usually reduces bucket use but does not cap the bucket count. |
| `max_populated_buckets` | Unset | Maximum nonempty buckets per histogram, across positive, negative, and nonempty zero buckets. Empty gaps do not count. A positive integer bounds work and metered buckets per histogram point, not the number of points or series. |
| `max_encoded_sample_bytes` | Unset | Maximum bytes of the uncompressed `Histogram` protobuf. A positive integer limits the sample alone, before labels, exemplars, request framing, and Snappy. It is independent from `batch_max_size`, which is a compressed whole-request setting. |

Schema (called scale in OTLP) specifies exponential spacing. For example, schema 3 has eight
possible buckets between 1 and 2, while schema 2 has four. One step down merges each adjacent pair
of buckets by adding their counts. The positive and negative sides are reduced independently, and
the zero threshold, zero count, total count, and sum are unchanged. This preserves the
observations but makes quantiles and arbitrary thresholds less precise. Pulse never splits a
bucket to create a finer schema.
[Prometheus native histogram schema](https://prometheus.io/docs/specs/native_histograms/#schema) ·
[OTLP-to-Prometheus conversion](https://opentelemetry.io/docs/specs/otel/compatibility/prometheus_and_openmetrics/#exponential-histograms)

Pulse starts at the lower of the input schema and `max_schema`, then coarsens as needed to meet both budgets. If none of the supported schemas fit, Pulse drops the sample and
reports the reason. A source scale above 8 can be coarsened even when no budgets are set; a
recorded source scale below -4 cannot be converted to Prometheus without inventing resolution.

When the route uses `populate_cache` and either adaptive budget is set, each Remote Write outflow
stores its schema history in Pulse's metric cache. Place `populate_cache` after any name or tag
mutation and after any internode hop, on the node doing the export. A later sample that fits at a
finer schema stays coarse until there is evidence of a reset, such as a reset hint, lower total
count, or a new start time. The cache also lets Pulse reject a late point that would create a
spurious schema increase in timestamp order. The history follows the shared cache's eviction and
capacity rules (`advanced.max_cached_metrics`), and is not carried over when the outflow is rebuilt.
If Remote Write name conversion changes the series identity, its normalized key also counts
toward the shared cache limit.

When a sample has no cache entry or cannot get one because the cache is full, Pulse still applies
the configured limits to each point independently. If history is unavailable or has been evicted,
a later point may use a finer schema. Prometheus can interpret that increase as a counter reset, affecting `rate()` and
`increase()`. A schema-only limit does not use history.
[Prometheus reset detection](https://prometheus.io/docs/specs/native_histograms/#counter-reset-considerations)

When exporting a sparse Prometheus histogram as OTLP, Pulse merges adjacent buckets at the finest
scale that fits the dense OTLP representation instead of dropping a point with wide gaps.

### Send native histograms to AMP

Example `prom_remote_write` outflow settings:

```yaml
prom_remote_write:
  send_to: "https://aps-workspaces.us-east-1.amazonaws.com/workspaces/<workspace-id>/api/v1/remote_write"
  auth:
    aws:
      default: {}
  native_histogram_limits:
    max_schema: 8
    max_populated_buckets: 200
    max_encoded_sample_bytes: 2048
```

AMP documents schemas -4 through 8, 200 total buckets after resolution reduction, and a
2,048-byte sample limit. The settings above enforce those limits locally using Pulse's count
and wire size; AMP may account for size differently, so check receiver discards and resolution
reductions. It meters one quarter of a regular sample per populated bucket. For example, a
budget of 80 buckets bounds that cost to 20 regular samples per histogram point. Use a lower
schema cap to reduce resolution consistently rather than relying only on adaptive reductions.
[AMP quotas](https://docs.aws.amazon.com/prometheus/latest/userguide/AMP_quotas.html) ·
[AMP pricing](https://aws.amazon.com/prometheus/pricing/)
