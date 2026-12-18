//! Report real ledger migration work to the owning local service supervisor.
use aros_harness::{HarnessError, Result};
use aros_protocol::{ServiceMigration, ServiceReceipt};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
};

pub(super) struct Control {
    address: SocketAddr,
    token: String,
    instance_id: String,
}

impl Control {
    pub fn from_environment(instance_id: Option<&str>) -> Result<Option<Self>> {
        let Some(address) = std::env::var_os("AROS_CONTROL_ADDRESS") else {
            return Ok(None);
        };
        let token = std::env::var("AROS_CONTROL_TOKEN")
            .map_err(|_| HarnessError::Configuration("missing service control token".into()))?;
        // The channel belongs to this Host, not to workspace child processes.
        std::env::remove_var("AROS_CONTROL_ADDRESS");
        std::env::remove_var("AROS_CONTROL_TOKEN");
        let address: SocketAddr = address
            .to_string_lossy()
            .parse()
            .map_err(|_| HarnessError::Configuration("invalid service control address".into()))?;
        if !address.ip().is_loopback() {
            return Err(HarnessError::Configuration(
                "service control must use loopback".into(),
            ));
        }
        let instance_id = instance_id.ok_or_else(|| {
            HarnessError::Configuration("missing service instance identity".into())
        })?;
        Ok(Some(Self {
            address,
            token,
            instance_id: instance_id.into(),
        }))
    }

    pub fn migration(&self, migration: Option<ServiceMigration>) -> Result<()> {
        let mut stream = TcpStream::connect_timeout(&self.address, Duration::from_secs(5))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        serde_json::to_writer(
            &mut stream,
            &serde_json::json!({
                "operation": "migration",
                "token": self.token,
                "instance_id": self.instance_id,
                "pid": std::process::id(),
                "migration": migration,
            }),
        )?;
        stream.write_all(b"\n")?;
        let mut line = String::new();
        BufReader::new(stream.take(65_537)).read_line(&mut line)?;
        let receipt: ServiceReceipt = serde_json::from_str(&line)?;
        if receipt.instance_id.as_deref() != Some(self.instance_id.as_str())
            || receipt.state != "starting"
            || receipt.migration != migration
        {
            return Err(HarnessError::Configuration(
                "service supervisor did not accept the ledger migration".into(),
            ));
        }
        tracing::info!(?migration, "Local research ledger migration");
        Ok(())
    }
}
