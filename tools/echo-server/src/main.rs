use clap::Parser;
use wsi_echo::EchoServer;

/// WebSocket echo server with the RTT test page, for trying ws-inspector locally.
#[derive(Parser)]
struct Args {
    /// Port for http:// and ws://
    #[arg(long, default_value_t = 8080)]
    port: u16,
    /// Port for https:// and wss:// with a self-signed certificate
    #[arg(long, default_value_t = 8443)]
    tls_port: u16,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let server = EchoServer::start(args.port, Some(args.tls_port)).await?;
    let http = server.http.port();
    println!("Test page: http://localhost:{http}/   (WebSocket ws://localhost:{http}/ws)");
    if let Some(https) = server.https {
        let https = https.port();
        println!("TLS page:  https://localhost:{https}/  (WebSocket wss://localhost:{https}/ws)");
        println!("The certificate is self-signed: accept the warning once in the browser.");
    }
    println!("Counters:  http://localhost:{http}/stats");
    println!("Ctrl+C to stop.");
    tokio::signal::ctrl_c().await?;
    Ok(())
}
