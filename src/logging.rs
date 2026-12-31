/// Initialize the global tracing subscriber once at process start.
///
/// Without this, every `tracing::info!`/`warn!`/`error!` call in the
/// codebase (notably the API-server startup messages in `frontend::api`)
/// is silently dropped, which made `awman daemon start` look like it was
/// hanging until Ctrl-C. We write to stderr (so stdout stays clean for
/// `--json` callers), default to `info`-level for awman code, and honor
/// `RUST_LOG` for overrides. ANSI colors are auto-enabled by the `fmt`
/// layer when stderr is a TTY.
///
/// When the TUI is active, stderr writes would paint raw text over the
/// alternate-screen rendering. The writer gates on `is_tui_active()` and
/// redirects to `io::sink()` while the TUI owns the terminal.
pub(crate) fn init_tracing() {
    use tracing_subscriber::fmt::{format::Writer, time::FormatTime, MakeWriter};
    use tracing_subscriber::{fmt, EnvFilter};

    struct ShortLocalTime;
    impl FormatTime for ShortLocalTime {
        fn format_time(&self, w: &mut Writer<'_>) -> std::fmt::Result {
            write!(w, "{}", awman_time::Local::now().format("%H:%M:%S%.3f"))
        }
    }

    enum MaybeStderr {
        Stderr(std::io::Stderr),
        Sink(std::io::Sink),
    }
    impl std::io::Write for MaybeStderr {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            match self {
                Self::Stderr(w) => w.write(buf),
                Self::Sink(w) => w.write(buf),
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            match self {
                Self::Stderr(w) => w.flush(),
                Self::Sink(w) => w.flush(),
            }
        }
    }

    struct TuiAwareWriter;
    impl<'a> MakeWriter<'a> for TuiAwareWriter {
        type Writer = MaybeStderr;
        fn make_writer(&'a self) -> Self::Writer {
            if awman::frontend::tui::is_tui_active() {
                MaybeStderr::Sink(std::io::sink())
            } else {
                MaybeStderr::Stderr(std::io::stderr())
            }
        }
    }

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = fmt()
        .with_env_filter(filter)
        .with_writer(TuiAwareWriter)
        // Reporting a failed stderr write to stderr can panic again while unwinding.
        .log_internal_errors(false)
        .with_target(false)
        .with_timer(ShortLocalTime)
        .compact()
        .try_init();
}
