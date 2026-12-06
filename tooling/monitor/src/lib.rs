// TODO: Handle this expects
#![allow(clippy::result_large_err)]
pub mod app;
pub mod config;
pub mod error;
pub mod utils;
pub mod widget;

pub use app::EthrexMonitor;
pub use config::MonitorConfig;
pub use error::MonitorError;
