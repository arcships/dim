pub mod cli;
pub mod config;
pub mod host;
pub mod registry;

pub(crate) mod admission;
pub(crate) mod peer;
pub(crate) mod plugin;

pub use host::{EndpointHostConfig, EndpointHostError, run_endpoint_host};
pub use plugin::EndpointLinkPlugin;
pub use registry::{ConnectionStatus, EndpointError, EndpointRegistry, EndpointStatus};

pub(crate) use rutis_bridge::LocalId;
