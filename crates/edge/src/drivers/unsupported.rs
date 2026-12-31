//! A driver for `DriverKind` values this Edge build does not know: the device
//! reports offline with an "update Edge" message instead of failing.

use async_trait::async_trait;
use edge_protocol::{DeviceConfig, DriverKind};

use super::{DeviceFacts, DeviceTime, Driver, DriverError};

pub struct UnknownDriver {
    config: DeviceConfig,
}

impl UnknownDriver {
    pub fn new(config: &DeviceConfig) -> Self {
        Self { config: config.clone() }
    }

    fn offline(&self) -> DriverError {
        DriverError::Offline(format!(
            "device '{}' uses a driver this Edge build does not know; update Edge",
            self.config.name
        ))
    }
}

#[async_trait]
impl Driver for UnknownDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Unknown
    }

    async fn device_facts(&self) -> Result<DeviceFacts, DriverError> {
        Err(self.offline())
    }

    async fn capabilities(&self) -> Result<super::CapabilityProbe, DriverError> {
        Err(self.offline())
    }

    async fn read_events(&self, _after: u64, _limit: u32) -> Result<Vec<edge_protocol::TerminalEvent>, DriverError> {
        Err(self.offline())
    }

    async fn get_time(&self) -> Result<DeviceTime, DriverError> {
        Err(self.offline())
    }
}
