use prometheus::{HistogramTimer, HistogramVec, register_histogram_vec};
use std::sync::LazyLock;
use tracing::{
    Metadata, Subscriber,
    field::{Field, Visit},
    level_filters::LevelFilter,
    span::{Attributes, Id},
    subscriber::Interest,
};
use tracing_subscriber::{
    Layer,
    layer::{Context, Filter},
    registry::LookupSpan,
};

pub static METRICS_BLOCK_PROCESSING_PROFILE: LazyLock<HistogramVec> =
    LazyLock::new(initialize_histogram_vec);

// Metrics defined in this module register into the Prometheus default registry.
// The metrics API exposes them by calling `gather_default_metrics()`.

fn initialize_histogram_vec() -> HistogramVec {
    register_histogram_vec!(
        "function_duration_seconds",
        "Histogram of the run time of the functions in block processing and RPC handling",
        &["namespace", "function_name"]
    )
    .unwrap()
}

// We use this struct to simplify accumulating the time spent doing each task and publishing the metric only when the sync cycle is finished
// We need to do this because things like database reads and writes are spread out throughout the code, so we need to gather multiple measurements to publish
#[derive(Default)]
pub struct FunctionProfilingLayer;

/// Wrapper around [`HistogramTimer`] to avoid conflicts with other layers
struct ProfileTimer(HistogramTimer);

/// Span extension storing the profiling namespace selected by instrumentation. This needs to
/// be a String instead of a &'static str because using the span macros we could recieve dynamically
/// generated names and can't rely on only string literals.
struct Namespace(String);

#[derive(Default)]
struct NamespaceVisitor {
    namespace: Option<String>,
}

impl Visit for NamespaceVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "namespace" {
            self.namespace = Some(value.to_owned());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "namespace" {
            let rendered = format!("{value:?}");
            let cleaned = rendered
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(&rendered);
            self.namespace = Some(cleaned.to_owned());
        }
    }
}

impl<S> Layer<S> for FunctionProfilingLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut visitor = NamespaceVisitor::default();
        attrs.record(&mut visitor);

        if let (Some(span), Some(namespace)) = (ctx.span(id), visitor.namespace) {
            span.extensions_mut().insert(Namespace(namespace));
        }
    }

    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id)
            && span.metadata().target().starts_with("ethrex")
        {
            let target = span.metadata().target();

            // Skip RPC modules; RPC timing is recorded explicitly at the call sites.
            if target.contains("::rpc") {
                return;
            }
            let timer = {
                let extensions = span.extensions();
                let namespace = extensions
                    .get::<Namespace>()
                    .map(|ns| ns.0.as_str())
                    .unwrap_or("default");

                let function_name = span.metadata().name();

                METRICS_BLOCK_PROCESSING_PROFILE
                    .with_label_values(&[namespace, function_name])
                    .start_timer()
            };

            // PERF: `extensions_mut` uses a Mutex internally (per span)
            span.extensions_mut().insert(ProfileTimer(timer));
        }
    }

    fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
        let timer = ctx
            .span(id)
            // PERF: `extensions_mut` uses a Mutex internally (per span)
            .and_then(|span| span.extensions_mut().remove::<ProfileTimer>());
        if let Some(ProfileTimer(timer)) = timer {
            timer.observe_duration();
        }
    }
}

/// Target of the spans around every state read during block execution (`Account read`,
/// `Storage read`, `Block hash read`, ...): the module of the store-backed VM database.
pub const STATE_READ_SPANS_TARGET: &str = "ethrex_blockchain::vm";

/// Which spans [`FunctionProfilingLayer`] times. Without it the layer would take every
/// callsite at every level, which raises the process-wide maximum level to `TRACE`: each
/// `trace!` event would then be built and dispatched, and each state read would open a
/// span, lock its extensions and look up a histogram, just to be discarded.
///
/// The filter admits only `ethrex` spans outside the RPC modules (RPC timing is recorded
/// at the call sites), never events, and leaves out the per-read spans of
/// [`STATE_READ_SPANS_TARGET`] unless asked for. Its interest is decided once per callsite,
/// so a callsite it leaves out costs nothing at run time.
#[derive(Debug, Clone, Copy, Default)]
pub struct FunctionProfilingFilter {
    state_reads: bool,
}

impl FunctionProfilingFilter {
    /// Block-level spans only: block execution, trie updates, the block's DB write.
    pub fn block_level() -> Self {
        Self { state_reads: false }
    }

    /// Block-level spans plus a span around every state read, which adds work to each
    /// read and so is opt-in.
    pub fn with_state_reads() -> Self {
        Self { state_reads: true }
    }

    fn admits(&self, metadata: &Metadata<'_>) -> bool {
        let target = metadata.target();
        metadata.is_span()
            && target.starts_with("ethrex")
            && !target.starts_with("ethrex_rpc")
            && !target.starts_with("ethrex_l2_rpc")
            && !target.contains("::rpc")
            && (self.state_reads || target != STATE_READ_SPANS_TARGET)
    }
}

impl<S> Filter<S> for FunctionProfilingFilter {
    fn enabled(&self, metadata: &Metadata<'_>, _ctx: &Context<'_, S>) -> bool {
        self.admits(metadata)
    }

    fn callsite_enabled(&self, metadata: &'static Metadata<'static>) -> Interest {
        if self.admits(metadata) {
            Interest::always()
        } else {
            Interest::never()
        }
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        // The profiled spans are declared at `trace` level.
        Some(LevelFilter::TRACE)
    }
}

pub fn initialize_block_processing_profile() {
    METRICS_BLOCK_PROCESSING_PROFILE.reset();
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing::{Level, callsite::Identifier, field::FieldSet, metadata::Kind};

    struct NoCallsite;
    static NO_CALLSITE: NoCallsite = NoCallsite;
    impl tracing::callsite::Callsite for NoCallsite {
        fn set_interest(&self, _: Interest) {}
        fn metadata(&self) -> &Metadata<'_> {
            unimplemented!("not used by the filter")
        }
    }

    fn metadata(target: &'static str, kind: Kind) -> Metadata<'static> {
        Metadata::new(
            "test",
            target,
            Level::TRACE,
            None,
            None,
            None,
            FieldSet::new(&[], Identifier(&NO_CALLSITE)),
            kind,
        )
    }

    #[test]
    fn block_level_filter_leaves_out_state_reads_and_events() {
        let filter = FunctionProfilingFilter::block_level();
        assert!(filter.admits(&metadata("ethrex_blockchain", Kind::SPAN)));
        assert!(filter.admits(&metadata("ethrex_vm::backends", Kind::SPAN)));
        assert!(!filter.admits(&metadata(STATE_READ_SPANS_TARGET, Kind::SPAN)));
        assert!(!filter.admits(&metadata("ethrex_blockchain", Kind::EVENT)));
        assert!(!filter.admits(&metadata("ethrex_rpc::rpc", Kind::SPAN)));
        assert!(!filter.admits(&metadata("ethrex_rpc::eth::block", Kind::SPAN)));
        assert!(!filter.admits(&metadata("ethrex_rpc::server", Kind::SPAN)));
        assert!(!filter.admits(&metadata("ethrex_rpc", Kind::SPAN)));
        assert!(!filter.admits(&metadata("ethrex_l2_rpc::l2::fees", Kind::SPAN)));
        assert!(!filter.admits(&metadata("hyper::proto", Kind::SPAN)));
    }

    #[test]
    fn state_reads_are_opt_in() {
        let filter = FunctionProfilingFilter::with_state_reads();
        assert!(filter.admits(&metadata(STATE_READ_SPANS_TARGET, Kind::SPAN)));
        assert!(!filter.admits(&metadata(STATE_READ_SPANS_TARGET, Kind::EVENT)));
    }
}
