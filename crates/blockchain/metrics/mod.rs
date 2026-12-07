#[cfg(feature = "api")]
pub mod api;
#[cfg(any(feature = "api", feature = "metrics"))]
pub mod bal;
#[cfg(any(feature = "api", feature = "metrics"))]
pub mod blocks;
#[cfg(any(feature = "api", feature = "metrics"))]
pub mod db;
#[cfg(feature = "api")]
pub mod l2;
#[cfg(feature = "api")]
pub mod node;
#[cfg(any(feature = "api", feature = "metrics"))]
pub mod p2p;
#[cfg(any(feature = "api", feature = "metrics"))]
pub mod process;
#[cfg(feature = "api")]
pub mod profiling;
#[cfg(any(feature = "api", feature = "metrics"))]
pub mod reorg;
#[cfg(feature = "api")]
pub mod rpc;
#[cfg(any(feature = "api", feature = "metrics"))]
pub mod sync;
#[cfg(any(feature = "api", feature = "transactions"))]
pub mod transactions;

use std::sync::LazyLock;
use std::time::Instant;

/// Shared monotonic boot timestamp used by both Prometheus restart-window histograms and
/// per-block correlation logs so both agree on the exact restart age and window.
static PROCESS_BOOT_INSTANT: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Anchors the shared monotonic boot clock if not yet initialized.
#[inline]
pub fn init_boot_instant() -> Instant {
    *PROCESS_BOOT_INSTANT
}

/// Monotonic age in seconds since [`init_boot_instant`].
#[inline]
pub fn restart_age_secs() -> u64 {
    PROCESS_BOOT_INSTANT.elapsed().as_secs()
}

/// Monotonic age in seconds at a captured monotonic timestamp `at`.
#[inline]
pub fn restart_age_secs_at(at: Instant) -> u64 {
    at.saturating_duration_since(*PROCESS_BOOT_INSTANT)
        .as_secs()
}

/// Gas-used upper boundary for the light gas tier (`< 15M`).
pub const GAS_TIER_LIGHT_MAX: u64 = 15_000_000;
/// Gas-used upper boundary for the medium gas tier (`15M..25M`).
pub const GAS_TIER_MEDIUM_MAX: u64 = 25_000_000;
/// Gas-used lower boundary for the heavy gas tier (`>= 35M`).
pub const GAS_TIER_HEAVY_MIN: u64 = 35_000_000;

/// Restart-age upper boundary (seconds) for the cold restart window (`0..5m`).
pub const RESTART_WINDOW_COLD_MAX_SECS: u64 = 5 * 60;
/// Restart-age upper boundary (seconds) for the warming restart window (`5..15m`).
pub const RESTART_WINDOW_WARMING_MAX_SECS: u64 = 15 * 60;

/// Origin of a block import through the unified execution pipeline, keeping live Engine API
/// payloads separated from bulk sync / replay imports in Prometheus series and logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportSource {
    NewPayload,
    Pipeline,
}

impl ImportSource {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NewPayload => "new_payload",
            Self::Pipeline => "pipeline",
        }
    }
}

/// Coarse gas-used tier for low-cardinality Prometheus slicing and per-block correlation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GasTier {
    Lt15M,
    From15MTo25M,
    From25MTo35M,
    Ge35M,
}

impl GasTier {
    #[inline]
    pub const fn from_gas_used(gas_used: u64) -> Self {
        if gas_used < GAS_TIER_LIGHT_MAX {
            Self::Lt15M
        } else if gas_used < GAS_TIER_MEDIUM_MAX {
            Self::From15MTo25M
        } else if gas_used < GAS_TIER_HEAVY_MIN {
            Self::From25MTo35M
        } else {
            Self::Ge35M
        }
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lt15M => "lt_15m",
            Self::From15MTo25M => "15m_to_25m",
            Self::From25MTo35M => "25m_to_35m",
            Self::Ge35M => "ge_35m",
        }
    }
}

/// Process restart-age window for separating cold/warming start-up penalties from warm steady state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartWindow {
    Cold0To5m,
    Warming5To15m,
    Warm15mPlus,
}

impl RestartWindow {
    #[inline]
    pub const fn from_age_secs(age_secs: u64) -> Self {
        if age_secs < RESTART_WINDOW_COLD_MAX_SECS {
            Self::Cold0To5m
        } else if age_secs < RESTART_WINDOW_WARMING_MAX_SECS {
            Self::Warming5To15m
        } else {
            Self::Warm15mPlus
        }
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cold0To5m => "cold_0_5m",
            Self::Warming5To15m => "warming_5_15m",
            Self::Warm15mPlus => "warm_15m_plus",
        }
    }
}

/// A macro to conditionally enable metrics-related code.
///
/// This macro wraps the provided code block with a `#[cfg(feature = "metrics")]` attribute.
/// The enclosed code will only be compiled and executed if the `metrics` feature is enabled in the
/// `Cargo.toml` file.
///
/// ## Usage
///
/// If the `metrics` feature is enabled, the code inside the macro will be executed. Otherwise,
/// it will be excluded from the compilation. This is useful for enabling/disabling metrics collection
/// code without cluttering the source with manual feature conditionals.
///
/// ## In `Cargo.toml`
/// The `metrics` feature has to be set in the Cargo.toml of the crate we desire to take metrics from.
///
/// To enable the `metrics` feature, add the following to your `Cargo.toml`:
/// ```toml
/// ethrex-metrics = { path = "./metrics", default-features = false }
/// [features]
/// metrics = ["ethrex-metrics/transactions"]
/// ```
///
/// In this way, when the `metrics` feature is enabled for that crate, the macro is triggered and the metrics_api is also used.
///
/// Example In Code:
/// ```sh
/// use ethrex_metrics::metrics;
// #[cfg(feature = "metrics")]
// use ethrex_metrics::metrics_transactions::{METRICS_TX};
///
/// metrics!(METRICS_TX.inc());
/// ```
///
/// If you build without the `metrics` feature, the code inside `metrics!` will not be compiled, nor will the Prometheus crate.
#[macro_export]
macro_rules! metrics {
    ($($code:tt)*) => {
        #[cfg(feature = "metrics")]
        {
            $($code)*
        }
    };
}

#[derive(Debug, thiserror::Error)]
pub enum MetricsApiError {
    #[error("{0}")]
    TcpError(#[from] std::io::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum MetricsError {
    #[error("MetricsL2Error: {0}")]
    PrometheusErr(String),
    #[error("MetricsL2Error {0}")]
    TryInto(#[from] std::num::TryFromIntError),
    #[error("MetricsL2Error {0}")]
    FromUtf8Error(#[from] std::string::FromUtf8Error),
}

#[cfg(feature = "api")]
/// Returns all metrics currently registered in Prometheus' default registry.
///
/// Both profiling and RPC metrics register with this default registry, and the
/// metrics API surfaces them by calling this helper.
pub fn gather_default_metrics() -> Result<String, MetricsError> {
    use prometheus::{Encoder, TextEncoder};

    let encoder = TextEncoder::new();
    let metric_families = prometheus::gather();

    let mut buffer = Vec::new();
    encoder
        .encode(&metric_families, &mut buffer)
        .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;

    let res = String::from_utf8(buffer)?;

    Ok(res)
}
