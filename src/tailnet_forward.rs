use std::io::Write;
use std::time::Duration;

use clap::Args as ClapArgs;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpSocket, TcpStream};

use crate::util::{csv_env, nonempty_env, parse_csv};

const DEFAULT_FORWARD_PORTS: &str = "3773,18796";
const DEFAULT_FORWARD_TARGET_HOST: &str = "127.0.0.1";

#[derive(ClapArgs, Debug, Default, Clone)]
pub struct Args {
    /// Comma-separated listen hosts/IPs (overrides FORWARD_LISTEN_HOSTS)
    #[arg(long)]
    pub listen_hosts: Option<String>,
    /// Comma-separated TCP ports to forward (overrides FORWARD_PORTS)
    #[arg(long)]
    pub ports: Option<String>,
    /// Upstream target host (overrides FORWARD_TARGET_HOST)
    #[arg(long)]
    pub target_host: Option<String>,
}

async fn bind_listener(host: &str, port: u16) -> Result<Vec<TcpListener>, std::io::Error> {
    let addrs: Vec<_> = tokio::net::lookup_host((host, port)).await?.collect();
    if addrs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "no address",
        ));
    }
    let mut listeners = Vec::new();
    let mut last_err = None;
    for addr in addrs {
        let socket = if addr.is_ipv4() {
            TcpSocket::new_v4()
        } else {
            TcpSocket::new_v6()
        };
        let socket = match socket {
            Ok(s) => s,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };
        let _ = socket.set_reuseaddr(true);
        match socket.bind(addr) {
            Ok(()) => match socket.listen(1024) {
                Ok(listener) => listeners.push(listener),
                Err(e) => last_err = Some(e),
            },
            Err(e) => last_err = Some(e),
        }
    }
    if listeners.is_empty() {
        return Err(last_err.unwrap_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "bind failed")
        }));
    }
    Ok(listeners)
}

async fn handle_client(mut client: TcpStream, target_host: String, port: u16) {
    let upstream = tokio::time::timeout(
        Duration::from_secs(10),
        TcpStream::connect((target_host.as_str(), port)),
    )
    .await;
    let mut upstream = match upstream {
        Ok(Ok(stream)) => stream,
        Ok(Err(err)) => {
            eprintln!("upstream {target_host}:{port} connect failed: {err}");
            return;
        }
        Err(_) => {
            eprintln!("upstream {target_host}:{port} connect failed: timed out");
            return;
        }
    };
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    let _ = client.shutdown().await;
    let _ = upstream.shutdown().await;
}

pub async fn run(args: &Args) -> i32 {
    let listen_hosts = args
        .listen_hosts
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(parse_csv)
        .unwrap_or_else(|| csv_env("FORWARD_LISTEN_HOSTS", ""));
    if listen_hosts.is_empty() {
        eprintln!("FORWARD_LISTEN_HOSTS is required");
        return 2;
    }
    let ports_raw = args
        .ports
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(parse_csv)
        .unwrap_or_else(|| csv_env("FORWARD_PORTS", DEFAULT_FORWARD_PORTS));
    let mut ports = Vec::new();
    for raw in &ports_raw {
        match raw.parse::<u16>() {
            Ok(port) => ports.push(port),
            Err(err) => {
                eprintln!("invalid port {raw}: {err}");
                return 2;
            }
        }
    }
    let target_host = args
        .target_host
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| nonempty_env("FORWARD_TARGET_HOST"))
        .unwrap_or_else(|| DEFAULT_FORWARD_TARGET_HOST.to_string());

    let mut listeners: Vec<(u16, TcpListener)> = Vec::new();
    for port in ports {
        for host in &listen_hosts {
            match bind_listener(host, port).await {
                Ok(bound) => {
                    for listener in bound {
                        listeners.push((port, listener));
                        println!("listening on {host}:{port}");
                        let _ = std::io::stdout().flush();
                    }
                }
                Err(err) => {
                    eprintln!("bind failed on {host}:{port}: {err}");
                    let _ = std::io::stderr().flush();
                }
            }
        }
    }
    if listeners.is_empty() {
        return 1;
    }

    let target_host = std::sync::Arc::new(target_host);
    let mut tasks = Vec::new();
    for (port, listener) in listeners {
        let target_host = target_host.clone();
        tasks.push(tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((client, _peer)) => {
                        let host = target_host.clone();
                        tokio::spawn(async move {
                            handle_client(client, host.as_ref().clone(), port).await;
                        });
                    }
                    Err(err) => {
                        eprintln!("accept failed on port {port}: {err}");
                    }
                }
            }
        }));
    }
    for task in tasks {
        let _ = task.await;
    }
    0
}
