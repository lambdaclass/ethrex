# DB observability

With metrics on, the node exports three `ethrex_db_*` gauges about its database. They are published to the same Prometheus endpoint as the rest of ethrex's metrics. A task updates them once a minute.

| Metric | Meaning |
| --- | --- |
| `ethrex_db_block_cache_usage_bytes` | Bytes in use in the caches of the chain history (values and index blocks) |
| `ethrex_db_block_cache_capacity_bytes` | Capacity of these caches |
| `ethrex_db_backfill_frontier_block` | Lowest block with full chain data on disk, i.e. how far the [history backfill](../../l1/fundamentals/history_backfill.md) has come |

To enable them, build with the `metrics` feature (on by default) and start the node with `--metrics`. See [Monitoring and metrics](../../l1/running/monitoring.md).

## The dashboard

Grafana loads the `ethrex DB Observability` dashboard from `metrics/provisioning/grafana/dashboards/common_dashboards/db_dashboard.json`, like the other [dashboards](./dashboards.md).

It was made for RocksDB, and only the panels that use the three gauges above show data with EthrexDB: those on the backfill frontier, its speed and the time left, and `Block Cache Usage vs Capacity` (without the pinned bytes). The panels on column family sizes, database growth, compactions, SST files, memtables and the cache hit ratio stay empty, because the node no longer exports their metrics. Use `du` on the datadir to follow its size.

`ETHREX_ROCKSDB_STATISTICS` has no effect any more.

## References

- [Monitoring and metrics](../../l1/running/monitoring.md): enabling metrics and the Docker monitoring stack.
- [Metrics](./metrics.md) and [Dashboards](./dashboards.md): the rest of ethrex's metrics and Grafana dashboards.
- [Historical chain backfill](../../l1/fundamentals/history_backfill.md): the feature the frontier metric tracks.
- [Databases](../../l1/fundamentals/databases.md): schema versions, offline checks and crash recovery.
