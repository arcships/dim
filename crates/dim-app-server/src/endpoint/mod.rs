pub mod config;
pub mod registry;

pub(crate) mod admission;
pub(crate) mod peer;
pub(crate) mod plugin;

pub use plugin::EndpointLinkPlugin;
pub use registry::{ConnectionStatus, EndpointError, EndpointRegistry, EndpointStatus};

pub(crate) use rutis_bridge::LocalId;
