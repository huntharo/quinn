use std::{
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream, UdpSocket},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{ensure, Context, Result};
use clap::{Parser, ValueEnum};
use quinn::{Connection, Endpoint, EndpointConfig, TokioRuntime, TransportConfig};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

#[derive(Clone, Copy, ValueEnum)]
enum Role {
    Server,
    Client,
    Relay,
}

#[derive(Clone, Copy, ValueEnum)]
enum Controller {
    Cubic,
    Legacy,
    V1,
    V2,
    V3,
}

#[derive(Clone, Copy, ValueEnum)]
enum MtuSearch {
    Binary,
    UpperBoundFirst,
}

#[derive(Parser)]
struct Args {
    role: Role,
    /// Bind address for a server, server or relay address for a client, target for a relay.
    address: SocketAddr,
    /// Server publishes its certificate here for the client.
    #[arg(long, default_value = "transport.der")]
    cert: PathBuf,
    #[arg(long, default_value_t = 256)]
    mib: u32,
    /// UDP payload size, excluding the IP and UDP headers.
    #[arg(long, default_value_t = 1452, value_parser = clap::value_parser!(u16).range(1200..=16356))]
    mtu: u16,
    /// Discover the path MTU from 1200 bytes, up to the limit given by --mtu.
    #[arg(long)]
    mtu_search: Option<MtuSearch>,
    /// Requested socket send and receive buffer sizes in MiB.
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=1024))]
    udp_buffer_mib: Option<u16>,
    /// Advertised per-stream receive window, in KiB.
    #[arg(long, conflicts_with = "tcp", value_parser = clap::value_parser!(u16).range(1..))]
    stream_window_kib: Option<u16>,
    /// Opt into Windows UDP receive coalescing for this trial.
    #[cfg(windows)]
    #[arg(long)]
    windows_uro: bool,
    /// Zero uses a current-thread runtime. Positive values use the work-stealing runtime.
    #[arg(long, default_value_t = 0)]
    workers: usize,
    /// Probe interval in milliseconds. Zero disables the interactive stream.
    #[arg(long, default_value_t = 0)]
    probe_ms: u64,
    /// Set a negotiated ACK-eliciting threshold. Omit to use the transport default.
    #[arg(long)]
    ack_threshold: Option<u32>,
    /// Use Quinn's BBR controller for both QUIC peers.
    #[arg(long, conflicts_with = "tcp")]
    bbr: bool,
    /// Compare congestion controllers with a common initial window.
    #[arg(long, value_enum, conflicts_with_all = ["tcp", "bbr"])]
    controller: Option<Controller>,
    /// Observe a cold BBR transfer for a later Careful Resume run.
    #[arg(long, requires = "bbr", conflicts_with = "resume_rtt_us")]
    observe_bbr: bool,
    /// Saved minimum RTT of the loopback test peer in microseconds.
    #[arg(long, requires_all = ["bbr", "resume_cwnd"])]
    resume_rtt_us: Option<u64>,
    /// Bytes delivered in a previously observed RTT.
    #[arg(long, requires = "resume_rtt_us")]
    resume_cwnd: Option<u64>,
    /// Submit individual datagrams so netem can drop packets independently.
    #[arg(long, conflicts_with = "tcp")]
    no_gso: bool,
    /// Connect this dedicated loopback UDP socket to its sole peer before registration.
    #[cfg(all(target_os = "macos", feature = "fast-apple-datapath"))]
    #[arg(long, conflicts_with = "tcp")]
    connect_udp: bool,
    /// Send every Nth server-to-client UDP datagram to the loss counter instead.
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(2..))]
    drop_every: u32,
    /// Compare bulk transfer over TCP with TLS 1.3 and AES-128-GCM.
    #[arg(long)]
    tcp: bool,
    /// Emit packet numbers for loss diagnosis on stderr. Exclude from timing.
    #[arg(long, conflicts_with = "tcp")]
    trace_loss: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();
    if args.trace_loss {
        tracing_subscriber::fmt()
            .with_env_filter("quinn_proto::loss=trace")
            .without_time()
            .with_ansi(false)
            .with_writer(std::io::stderr)
            .init();
    }
    ensure!(args.mib != 0, "transfer size must be positive");
    if matches!(args.role, Role::Relay) {
        return relay(&args);
    }
    if args.tcp {
        ensure!(args.probe_ms == 0, "TCP mode supports bulk only");
        return tcp(&args);
    }
    let mut runtime = if args.workers == 0 {
        tokio::runtime::Builder::new_current_thread()
    } else {
        let mut runtime = tokio::runtime::Builder::new_multi_thread();
        runtime.worker_threads(args.workers);
        runtime
    };
    runtime.enable_all().build()?.block_on(quic(&args))
}

fn certificate(args: &Args) -> Result<(CertificateDer<'static>, PrivatePkcs8KeyDer<'static>)> {
    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let key = PrivatePkcs8KeyDer::from(certificate.signing_key.serialize_der());
    let cert = CertificateDer::from(certificate.cert);
    fs::write(&args.cert, &cert)?;
    Ok((cert, key))
}

fn roots(args: &Args) -> Result<rustls::RootCertStore> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(fs::read(&args.cert)?))?;
    Ok(roots)
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::CryptoProvider {
        cipher_suites: vec![rustls::crypto::ring::cipher_suite::TLS13_AES_128_GCM_SHA256],
        ..rustls::crypto::ring::default_provider()
    })
}

fn server_tls(args: &Args) -> Result<rustls::ServerConfig> {
    let (cert, key) = certificate(args)?;
    Ok(rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key.into())?)
}

fn client_tls(args: &Args) -> Result<rustls::ClientConfig> {
    Ok(rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots(args)?)
        .with_no_client_auth())
}

fn ready(address: SocketAddr) -> Result<()> {
    println!("ready {address}");
    std::io::stdout().flush()?;
    Ok(())
}

async fn quic(args: &Args) -> Result<()> {
    let server = matches!(args.role, Role::Server);
    #[cfg(all(target_os = "macos", feature = "fast-apple-datapath"))]
    let connect_udp = args.connect_udp;
    #[cfg(not(all(target_os = "macos", feature = "fast-apple-datapath")))]
    let connect_udp = false;
    if connect_udp {
        ensure!(
            args.address.ip().is_loopback(),
            "connected UDP requires loopback"
        );
    }
    let mut config = EndpointConfig::default();
    config.max_udp_payload_size(args.mtu)?;
    let mut transport = TransportConfig::default();
    transport.enable_segmentation_offload(!args.no_gso);
    if let Some(kib) = args.stream_window_kib {
        transport.stream_receive_window((u32::from(kib) * 1024).into());
    }
    if let Some(controller) = args.controller {
        use quinn::congestion::{BbrConfig, BbrVersion, CubicConfig, ModelBbrConfig};
        let mtu = u64::from(args.mtu);
        let iw = (10 * mtu).min(14720u64.max(2 * mtu)).max(4 * mtu);
        match controller {
            Controller::Cubic => {
                let mut config = CubicConfig::default();
                config.initial_window(iw);
                transport.congestion_controller_factory(Arc::new(config));
            }
            Controller::Legacy => {
                let mut config = BbrConfig::default();
                config.initial_window(iw);
                transport.congestion_controller_factory(Arc::new(config));
            }
            other => {
                let version = match other {
                    Controller::V1 => BbrVersion::V1,
                    Controller::V2 => BbrVersion::V2,
                    Controller::V3 => BbrVersion::V3,
                    _ => unreachable!(),
                };
                let mut config = ModelBbrConfig::new(version);
                config.initial_window(iw);
                transport.congestion_controller_factory(Arc::new(config));
            }
        }
    }
    if args.bbr {
        let mut bbr = quinn::congestion::BbrConfig::default();
        if server && (args.observe_bbr || args.resume_rtt_us.is_some()) {
            ensure!(args.address.ip().is_loopback(), "resume requires loopback");
            let saved = if let Some(us) = args.resume_rtt_us {
                Some(
                    quinn::congestion::BbrResume::new(
                        args.address.ip(),
                        Duration::from_micros(us),
                        args.resume_cwnd.unwrap(),
                        Instant::now(),
                    )
                    .context("invalid resume parameters")?,
                )
            } else {
                None
            };
            bbr.careful_resume(saved);
        }
        transport.congestion_controller_factory(Arc::new(bbr));
    }
    if let Some(search) = args.mtu_search {
        let mut discovery = quinn::MtuDiscoveryConfig::default();
        discovery
            .upper_bound(args.mtu)
            .probe_upper_bound_first(matches!(search, MtuSearch::UpperBoundFirst));
        transport.mtu_discovery_config(Some(discovery));
    } else {
        transport
            .initial_mtu(args.mtu)
            .min_mtu(args.mtu)
            .mtu_discovery_config(None);
    }
    if let Some(threshold) = args.ack_threshold {
        let mut acks = quinn::AckFrequencyConfig::default();
        acks.ack_eliciting_threshold(threshold.into());
        transport.ack_frequency_config(Some(acks));
    }
    let transport = Arc::new(transport);
    let server_config = if server {
        let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(server_tls(args)?)?;
        let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        if connect_udp {
            config.migration(false);
        }
        config.transport = transport.clone();
        Some(config)
    } else {
        None
    };
    let bind = if server {
        args.address
    } else if args.address.is_ipv4() {
        "0.0.0.0:0".parse()?
    } else {
        "[::]:0".parse()?
    };
    let socket = UdpSocket::bind(bind)?;
    // A connected server needs the peer address before socket registration.
    // Only the single-peer loopback benchmark can use the first datagram
    // for this purpose. Leave it in the queue for the QUIC handshake.
    if connect_udp {
        let remote = if server {
            ready(socket.local_addr()?)?;
            socket.set_read_timeout(Some(Duration::from_secs(10)))?;
            let (_, peer) = socket.peek_from(&mut [0; 1])?;
            socket.set_read_timeout(None)?;
            ensure!(peer.ip().is_loopback(), "unexpected UDP peer");
            peer
        } else {
            args.address
        };
        socket.connect(remote)?;
    }
    let runtime = Arc::new(TokioRuntime);
    #[cfg(all(target_os = "macos", feature = "fast-apple-datapath"))]
    {
        let os = std::process::Command::new("/usr/bin/uname")
            .arg("-r")
            .output()?;
        let major = std::str::from_utf8(&os.stdout)?
            .split('.')
            .next()
            .context("missing Darwin version")?
            .parse::<u32>()?;
        ensure!(
            os.status.success() && major >= 20,
            "requires macOS 11 or newer"
        );
    }
    let socket = runtime.wrap_udp_socket_with(socket, |socket, udp| {
        if let Some(mib) = args.udp_buffer_mib {
            let bytes = usize::from(mib) * 1024 * 1024;
            udp.set_send_buffer_size(socket.into(), bytes)?;
            udp.set_recv_buffer_size(socket.into(), bytes)?;
        }
        #[cfg(windows)]
        if args.windows_uro {
            udp.set_gro(socket.into(), true)?;
        }
        #[cfg(all(target_os = "macos", feature = "fast-apple-datapath"))]
        {
            // SAFETY: the benchmark requires macOS 11 or later. Quinn's UDP
            // backend resolves both private API symbols before use.
            unsafe { udp.set_apple_fast_path() };
        }
        Ok(())
    })?;
    let endpoint = Endpoint::new_with_abstract_socket(config, server_config, socket, runtime)?;

    let bytes = u64::from(args.mib) * 1024 * 1024;
    if server {
        if !connect_udp {
            ready(endpoint.local_addr()?)?;
        }
        let connection = endpoint.accept().await.context("endpoint closed")?.await?;
        quic_server(&connection, args.probe_ms != 0, bytes).await?;
        print_stats(&connection);
        // Wait for the client's close after it has consumed the entire stream.
        connection.closed().await;
    } else {
        let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(client_tls(args)?)?;
        let mut config = quinn::ClientConfig::new(Arc::new(crypto));
        config.transport_config(transport);
        let connection = endpoint
            .connect_with(config, args.address, "localhost")?
            .await?;
        quic_client(&connection, args.probe_ms, bytes).await?;
        print_stats(&connection);
        connection.close(0u32.into(), b"transfer complete");
        endpoint.wait_idle().await;
    }
    Ok(())
}

async fn quic_server(connection: &Connection, mixed: bool, bytes: u64) -> Result<()> {
    let echo = if mixed {
        let (mut send, mut recv) = connection.accept_bi().await?;
        send.set_priority(1)?;
        let mut byte = [0];
        recv.read_exact(&mut byte).await?;
        send.write_all(&byte).await?;
        Some(tokio::spawn(async move {
            while recv.read(&mut byte).await? == Some(1) {
                send.write_all(&byte).await?;
            }
            send.finish()?;
            Ok::<_, anyhow::Error>(())
        }))
    } else {
        None
    };
    let mut start = connection.accept_uni().await?;
    start.read_exact(&mut [0]).await?;
    let mut bulk = connection.open_uni().await?;
    bench::send_data_on_stream(&mut bulk, bytes).await?;
    if let Some(echo) = echo {
        echo.await??;
    }
    Ok(())
}

async fn quic_client(connection: &Connection, probe_ms: u64, expected: u64) -> Result<()> {
    let probe = if probe_ms == 0 {
        None
    } else {
        let (mut send, mut recv) = connection.open_bi().await?;
        send.set_priority(1)?;
        send.write_all(&[0]).await?;
        recv.read_exact(&mut [0]).await?;
        Some((send, recv))
    };
    let mut start = connection.open_uni().await?;
    let began = Instant::now();
    start.write_all(&[0]).await?;
    start.finish()?;

    let (stop, stopped) = tokio::sync::oneshot::channel();
    let probe = probe.map(|(send, recv)| {
        tokio::spawn(probe_round_trips(
            send,
            recv,
            Duration::from_millis(probe_ms),
            stopped,
        ))
    });
    let mut bulk = connection.accept_uni().await?;
    let actual = bench::drain_stream(&mut bulk, false).await? as u64;
    let elapsed = began.elapsed();
    ensure!(
        actual == expected,
        "expected {expected} bytes, received {actual}"
    );
    println!("transfer {actual} {}", elapsed.as_nanos());
    let _ = stop.send(());
    if let Some(probe) = probe {
        let (mut samples, missed) = probe.await??;
        samples.sort_unstable();
        if !samples.is_empty() {
            let p50 = samples[(samples.len() * 50).div_ceil(100) - 1];
            let p99 = samples[(samples.len() * 99).div_ceil(100) - 1];
            println!("probe {} {missed} {p50} {p99}", samples.len());
        }
    }
    Ok(())
}

async fn probe_round_trips(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    period: Duration,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) -> Result<(Vec<u128>, u128)> {
    let mut samples = Vec::new();
    let mut missed = 0;
    let mut deadline = tokio::time::Instant::now() + period;
    loop {
        tokio::select! {
            biased;
            _ = &mut stop => break,
            _ = tokio::time::sleep_until(deadline) => {}
        }
        send.write_all(&[0xAB]).await?;
        let mut response = [0];
        recv.read_exact(&mut response).await?;
        ensure!(response == [0xAB], "incorrect probe response");
        let elapsed = deadline.elapsed();
        samples.push(elapsed.as_nanos());
        let skipped = elapsed.as_nanos() / period.as_nanos();
        missed += skipped;
        let remainder = Duration::from_nanos((elapsed.as_nanos() % period.as_nanos()) as u64);
        deadline = tokio::time::Instant::now() + (period - remainder);
    }
    send.finish()?;
    ensure!(
        recv.read(&mut [0]).await?.is_none(),
        "unexpected probe data"
    );
    Ok((samples, missed))
}

fn print_stats(connection: &Connection) {
    let stats = connection.stats();
    if let Some((phase, bbr)) = connection
        .congestion_state()
        .into_any()
        .downcast::<quinn::congestion::Bbr>()
        .ok()
        .and_then(|bbr| bbr.resume_phase().map(|phase| (phase, bbr)))
    {
        let (rtt, window) = bbr
            .resume_snapshot()
            .map(|s| s.parameters())
            .unwrap_or_default();
        println!(
            "resume {phase:?} {:?} {} {} {}",
            bbr.resume_outcome(),
            bbr.resume_jump().unwrap_or_default(),
            rtt.as_micros(),
            window
        );
    }
    println!(
        "path {} {} {}",
        stats.path.rtt.as_micros(),
        stats.path.cwnd,
        stats.udp_rx.ios,
    );
    println!(
        "quic {} {} {} {} {} {} {}",
        stats.path.current_mtu,
        stats.udp_tx.datagrams,
        stats.udp_rx.datagrams,
        stats.udp_tx.ios,
        stats.frame_tx.acks,
        stats.path.lost_packets,
        stats.path.congestion_events,
    );
    println!(
        "loss_detail {} {} {}",
        stats.path.spurious_lost_packets,
        stats.path.packet_threshold_only_losses,
        stats.path.spurious_congestion_events,
    );
    println!(
        "mtu_probes {} {}",
        stats.path.sent_plpmtud_probes, stats.path.lost_plpmtud_probes,
    );
}

fn relay(args: &Args) -> Result<()> {
    let bind = if args.address.is_ipv4() {
        "127.0.0.1:0"
    } else {
        "[::1]:0"
    };
    let socket = UdpSocket::bind(bind)?;
    ready(socket.local_addr()?)?;
    let mut client = None;
    let mut remaining = args.drop_every;
    let mut buffer = vec![0; u16::MAX as usize];
    loop {
        let (len, source) = socket.recv_from(&mut buffer)?;
        if source == args.address {
            remaining -= 1;
            if remaining == 0 {
                remaining = args.drop_every;
            } else if let Some(client) = client {
                socket.send_to(&buffer[..len], client)?;
            }
        } else {
            client = Some(source);
            socket.send_to(&buffer[..len], args.address)?;
        }
    }
}

fn tcp(args: &Args) -> Result<()> {
    const BUFFER: &[u8] = &[0xAB; 64 * 1024];
    let bytes = u64::from(args.mib) * 1024 * 1024;
    if matches!(args.role, Role::Server) {
        let tls = Arc::new(server_tls(args)?);
        let listener = TcpListener::bind(args.address)?;
        ready(listener.local_addr()?)?;
        let (socket, _) = listener.accept()?;
        socket.set_nodelay(true)?;
        let tls = rustls::ServerConnection::new(tls)?;
        let mut stream = rustls::StreamOwned::new(tls, socket);
        stream.read_exact(&mut [0])?;
        for _ in 0..bytes / BUFFER.len() as u64 {
            stream.write_all(BUFFER)?;
        }
        stream.flush()?;
        stream.read_exact(&mut [0])?;
    } else {
        let socket = TcpStream::connect(args.address)?;
        socket.set_nodelay(true)?;
        let tls =
            rustls::ClientConnection::new(Arc::new(client_tls(args)?), "localhost".try_into()?)?;
        let mut stream = rustls::StreamOwned::new(tls, socket);
        stream.conn.complete_io(&mut stream.sock)?;
        let began = Instant::now();
        stream.write_all(&[0])?;
        let mut buffer = vec![0; BUFFER.len()];
        let mut remaining = bytes;
        while remaining > 0 {
            let capacity = remaining.min(buffer.len() as u64) as usize;
            let n = stream.read(&mut buffer[..capacity])?;
            ensure!(n != 0, "TCP stream closed with {remaining} bytes remaining");
            remaining -= n as u64;
        }
        println!("transfer {bytes} {}", began.elapsed().as_nanos());
        stream.write_all(&[0])?;
    }
    Ok(())
}
