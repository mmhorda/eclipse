//! `#2425`: the subscriber a long-running binary installs, so a record it writes is findable.
//!
//! The CLI has installed one since `#244`-era work — `RUST_LOG` drives it and an absent filter is
//! silence. Neither `eclipse-web` nor `eclipse-gateway` did, so every `tracing::info!` the runtime
//! emits (a turn's route, a fallback hop, a compaction, a session pin) went nowhere in production:
//! the records existed and the journal held none of them.
//!
//! One function and one filter, so the two binaries cannot disagree about what reaches the journal.
//! The default is `info` — the four lines `#2425` asks for are `info` — and `RUST_LOG` still wins
//! when a person wants less or more (`RUST_LOG=eclipse_core=debug`). Written to stderr, which is
//! where systemd's journal reads from; no file is opened, because a log file beside the state
//! directory is a second place to look and the journal is the one this install already has.

/// The filter in force when `RUST_LOG` says nothing: the records `#2425` asks for, and the
/// crates that emit them. Not `trace` — a gateway that traces every request is a disk bill.
pub const DEFAULT_FILTER: &str = "info";

/// Install the subscriber for a long-running binary. Idempotent and best-effort: a process that
/// already has one (a test, an embedder) keeps it, and the caller does not have to check.
pub fn install(binary: &str) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(DEFAULT_FILTER));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .try_init();
    tracing::debug!(binary = %binary, "tracing installed");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The default names the level the four records of `#2425` are written at, so a later edit
    /// cannot quietly drop them to a level nobody has switched on.
    #[test]
    fn the_default_filter_keeps_the_records_2425_asks_for() {
        let filter: tracing_subscriber::EnvFilter = DEFAULT_FILTER.parse().expect("a valid filter");
        assert!(
            filter.to_string().contains("info"),
            "the default must carry `info`: {filter}"
        );
    }
}
