//! ZKTeco PUSH/ADMS driver — a stub for now. The structure is here so the
//! protocol lands in a later Edge release without touching the supervisor.

use async_trait::async_trait;
use edge_protocol::{DeviceConfig, DriverKind};

use super::{DeviceFacts, Driver, DriverError};

pub struct ZktecoPush {
    _config: DeviceConfig,
}

impl ZktecoPush {
    pub fn new(config: &DeviceConfig) -> Self {
        Self {
            _config: config.clone(),
        }
    }

    fn unsupported(&self) -> DriverError {
        DriverError::unsupported("ZKTeco PUSH/ADMS arrives in a later Edge release")
    }
}

#[async_trait]
impl Driver for ZktecoPush {
    fn kind(&self) -> DriverKind {
        DriverKind::ZktecoPush
    }

    async fn device_facts(&self) -> Result<DeviceFacts, DriverError> {
        Err(self.unsupported())
    }

    async fn capabilities(&self) -> Result<super::CapabilityProbe, DriverError> {
        Err(self.unsupported())
    }
}
