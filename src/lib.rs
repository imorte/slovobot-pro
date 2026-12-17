pub mod bot;
pub mod config;
pub mod db;
pub mod error;
pub mod features;
pub mod observability;
pub mod render;
#[cfg(feature = "miniapp")]
pub mod webapp;

mod http;
