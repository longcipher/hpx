# hpx-dl

Segmented, resumable download engine built on `hpx`. Supports HTTP range
requests, multiple connections per file, a persistent SQLite queue, Metalink,
and graceful shutdown.

The engine can be used directly through `EngineBuilder`; the `hpx-cli dl`
commands are a thin wrapper around it.
