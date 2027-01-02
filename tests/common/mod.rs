use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

const PATIENCE: Duration = Duration::from_secs(40);

pub struct Server {
    pub port: u16,
    process: Child,
}

impl Server {
    /// Without a port the server takes a free one.
    pub async fn start(dir: &Path, port: Option<u16>) -> Self {
        let port = port.map_or("-1".to_string(), |port| port.to_string());
        let process = Command::new("nats-server")
            .args(["-js", "-a", "127.0.0.1", "-p", &port, "-sd"])
            .arg(dir.join("nats"))
            .arg("--ports_file_dir")
            .arg(dir)
            .stderr(Stdio::null())
            .spawn()
            .expect("nats-server is installed by mise");
        let file = dir.join(format!("nats-server_{}.ports", process.id()));
        let mut server = Self { port: 0, process };
        let started = Instant::now();
        while server.port == 0 {
            assert!(started.elapsed() < PATIENCE, "nats-server is silent");
            tokio::time::sleep(Duration::from_millis(20)).await;
            let text = std::fs::read(&file).unwrap_or_default();
            let ports: Value = serde_json::from_slice(&text).unwrap_or_default();
            if let Some(address) = ports["nats"][0].as_str() {
                server.port = address.rsplit_once(':').unwrap().1.parse().unwrap();
            }
        }
        server
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }
}
