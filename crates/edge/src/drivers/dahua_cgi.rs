//! Dahua HTTP CGI driver — a stub for now.

use async_trait::async_trait;
use edge_protocol::{DeviceConfig, DriverKind};

use super::{DeviceFacts, Driver, DriverError};

pub struct DahuaCgi {
    _config: DeviceConfig,
}

impl DahuaCgi {
    pub fn new(config: &DeviceConfig) -> Self {
        Self {
            _config: config.clone(),
        }
    }

    fn unsupported(&self) -> DriverError {
        DriverError::unsupported("Dahua CGI arrives in a later Edge release")
    }
}

#[async_trait]
impl Driver for DahuaCgi {
    fn kind(&self) -> DriverKind {
        DriverKind::DahuaCgi
    }

    async fn device_facts(&self) -> Result<DeviceFacts, DriverError> {
        Err(self.unsupported())
    }

    async fn capabilities(&self) -> Result<super::CapabilityProbe, DriverError> {
        Err(self.unsupported())
    }
}
