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

    /// A writer that keeps what the subscriber formats, so a test can read it.
    struct Writer(std::sync::Arc<std::sync::Mutex<String>>);

    impl std::io::Write for Writer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap()
                .push_str(&String::from_utf8_lossy(buf));
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The default names the level the four records of `#2425` are written at, so a later edit
    /// cannot quietly drop them to a level nobody has switched on.
    ///
    /// `#2425` audit: this used to parse `DEFAULT_FILTER` and assert the parsed string contains
    /// `info` — a tautology that could not fail and proved nothing. It now installs the default
    /// filter on a capturing writer and emits the records the issue asks for at `info`, from the
    /// runtime's target and from this crate's: a bare `info` directive keeps both, and a directive
    /// scoped to one target would not.
    #[test]
    fn the_default_filter_keeps_the_records_2425_asks_for() {
        let capture = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let sink = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(DEFAULT_FILTER))
            .with_ansi(false)
            .with_writer(move || Writer(sink.clone()))
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        tracing::info!(
            target: "eclipse_core::runtime",
            "route hop: this turn was served by a fallback route"
        );
        tracing::info!(target: "eclipse_web", "the record this crate writes");

        let out = capture.lock().unwrap().clone();
        assert!(
            out.contains("route hop"),
            "the default filter keeps the runtime's info record: {out:?}"
        );
        assert!(
            out.contains("the record this crate writes"),
            "and the web crate's own: {out:?}"
        );
    }

    /// `RUST_LOG=eclipse_core=debug` is the advice the `eclipse-operations` skill gives, and it is
    /// only half true: with a target directive and nothing else, `EnvFilter` falls back to `ERROR`
    /// for every other target, so the `eclipse_web` records — a `route pick:` among them — would be
    /// dropped. The skill says so now; this pins the behaviour so the sentence stays true.
    #[test]
    fn a_target_only_rust_log_drops_the_other_targets_info_records() {
        let capture = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let sink = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::builder()
                    .with_default_directive(tracing_subscriber::filter::LevelFilter::ERROR.into())
                    .parse("eclipse_core=debug")
                    .expect("a valid filter"),
            )
            .with_ansi(false)
            .with_writer(move || Writer(sink.clone()))
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        tracing::info!(target: "eclipse_core::runtime", "kept by the target directive");
        tracing::info!(target: "eclipse_web", "dropped: no directive names this target");

        let out = capture.lock().unwrap().clone();
        assert!(out.contains("kept by the target directive"), "{out:?}");
        assert!(
            !out.contains("dropped: no directive names this target"),
            "a target-only RUST_LOG loses the other crate's info records: {out:?}"
        );
    }
}
