//! `pcsuite` — headless CLI over `pcsuite-core`.
//!
//! Pure-Rust replacement for the Python screen-mirror scripts: get a token onto
//! the phone (LAN ConnectFlow, or USB via adb), open the screen-mirror data
//! plane, and either count frames (self-test) or dump the raw HEVC bitstream.
//!
//! Usage:
//!   pcsuite screen --usb [--seconds <N>] [--out <file.h265>]
//!   pcsuite screen --phone <IP> [--reg-ip <IP>] [--data-ip <IP>]
//!                  [--remote] [--seconds <N>] [--out <file.h265>]
//!
//!   --usb       wired path: adb forward + launch app + /version (no --phone needed)
//!   --phone     phone IP (LAN or Tailscale); default for both reg-ip and data-ip
//!   --reg-ip    IP for the 10191 sign registration (default: --phone)
//!   --data-ip   IP for control+video (default: --phone) — can be a Tailscale IP
//!   --remote    use connectType=1 (no pre-shared seed; works on any network)
//!   --seconds   run duration; 0 = run until Ctrl-C (default: 6)
//!   --out       append raw HEVC frames to this file (playable later with ffplay)

use std::io::IsTerminal;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use pcsuite_core::{
    cloud, cloudshare, config, device, mdfs, pair, presence_once, register, run_clipboard,
    run_notify,
    run_verify, usb, ClipboardBackend, ClipboardConfig, ConnectAnswer, ListKind, NotifyConfig,
    PresenceConfig,
    RegisterConfig, Registration, Screen, ScreenParams, Session, UsbConfig, VerifyConfig,
};

struct Args {
    cmd: String,
    usb: bool,
    /// Pair via QR (local `ls=true` variant): show a QR, wait for the phone to scan
    /// and report its IP to `:9199/notifyConnection`, then run any feature over it.
    pair: bool,
    /// This machine's LAN IP to advertise in the QR (`lip=`); auto-detected if unset.
    lip: Option<String>,
    phone: Option<String>,
    reg_ip: Option<String>,
    data_ip: Option<String>,
    remote: bool,
    seconds: Option<f64>,
    out: Option<String>,
    input_test: bool,
    feat_screen: bool,
    feat_clipboard: bool,
    feat_verify: bool,
    feat_notify: bool,
    /// `ls` category: recent|image|video|audio|file|doc|home.
    list_type: Option<String>,
    /// `pull` phone-side absolute path.
    path: Option<String>,
    /// `ls` phone directory to browse (instead of a category).
    dir: Option<String>,
    /// `probe` JSON request body (omit for a GET).
    body: Option<String>,
    /// `push` local files (positional args).
    files: Vec<String>,
    /// `push` phone-side target directory ("" = phone default).
    to: Option<String>,
    /// `push` duplicate-name policy: overwrite instead of rename.
    overwrite: bool,
    /// `cloud` subcommand: status|login|register|devices|logout.
    sub: Option<String>,
    /// `cloud login` credentials (from the app's QR login, or a captured session).
    open_id: Option<String>,
    token: Option<String>,
    /// Account region (`hk`, `sg`, `de`, …). Decides which cloud-transfer relay
    /// host is used; `cloud login` stores it, other `cloud` commands override it
    /// for one run.
    country: Option<String>,
    /// `cloud register` probe: publish this push clientId instead of the stored one.
    push_client_id: Option<String>,
    /// `cloud events` probe: fetch one event by id (omit to try enumerating).
    event_id: Option<String>,
    /// `cloud recv`: receive only this transfer instead of everything waiting.
    task: Option<String>,
    /// `cloud presence` / connect: per-IP stored seed (connectType=2); else read
    /// from the phone's published `ext.seeds`, then config.
    seed: Option<String>,
}

fn parse_args() -> Args {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let cmd = raw.first().cloned().unwrap_or_default();
    let mut a = Args {
        cmd,
        usb: false,
        pair: false,
        lip: None,
        phone: None,
        reg_ip: None,
        data_ip: None,
        remote: false,
        seconds: None,
        out: None,
        input_test: false,
        feat_screen: false,
        feat_clipboard: false,
        feat_verify: false,
        feat_notify: false,
        list_type: None,
        path: None,
        dir: None,
        body: None,
        files: Vec::new(),
        to: None,
        overwrite: false,
        sub: None,
        open_id: None,
        token: None,
        country: None,
        push_client_id: None,
        event_id: None,
        task: None,
        seed: None,
    };
    let mut i = 1;
    while i < raw.len() {
        let flag = raw[i].clone();
        match flag.as_str() {
            "--usb" => a.usb = true,
            "--pair" => a.pair = true,
            "--remote" => a.remote = true,
            "--lip" => {
                i += 1;
                a.lip = raw.get(i).cloned();
            }
            "--input-test" => a.input_test = true,
            "--screen" => a.feat_screen = true,
            "--clipboard" => a.feat_clipboard = true,
            "--verify" => a.feat_verify = true,
            "--notify" => a.feat_notify = true,
            "--phone" => {
                i += 1;
                a.phone = raw.get(i).cloned();
            }
            "--reg-ip" => {
                i += 1;
                a.reg_ip = raw.get(i).cloned();
            }
            "--data-ip" => {
                i += 1;
                a.data_ip = raw.get(i).cloned();
            }
            "--seconds" => {
                i += 1;
                a.seconds = raw.get(i).and_then(|s| s.parse().ok());
            }
            "--out" => {
                i += 1;
                a.out = raw.get(i).cloned();
            }
            "--type" => {
                i += 1;
                a.list_type = raw.get(i).cloned();
            }
            "--path" => {
                i += 1;
                a.path = raw.get(i).cloned();
            }
            "--body" => {
                i += 1;
                a.body = raw.get(i).cloned();
            }
            "--dir" => {
                i += 1;
                a.dir = raw.get(i).cloned();
            }
            "--to" => {
                i += 1;
                a.to = raw.get(i).cloned();
            }
            "--overwrite" => a.overwrite = true,
            "--open-id" => {
                i += 1;
                a.open_id = raw.get(i).cloned();
            }
            "--token" => {
                i += 1;
                a.token = raw.get(i).cloned();
            }
            "--country" => {
                i += 1;
                a.country = raw.get(i).cloned();
            }
            "--task" => {
                i += 1;
                a.task = raw.get(i).cloned();
            }
            "--push-client-id" => {
                i += 1;
                a.push_client_id = raw.get(i).cloned();
            }
            "--event-id" => {
                i += 1;
                a.event_id = raw.get(i).cloned();
            }
            "--seed" => {
                i += 1;
                a.seed = raw.get(i).cloned();
            }
            _ => {
                // Positional args (push 的本地文件列表 / cloud 的子命令)；未知 --flag 照旧忽略。
                if !flag.starts_with("--") {
                    if a.cmd == "cloud" && a.sub.is_none() {
                        a.sub = Some(flag);
                    } else {
                        a.files.push(flag);
                    }
                }
            }
        }
        i += 1;
    }
    a
}

fn print_help() {
    eprintln!(
        "pcsuite — headless phone screen-mirror core (pure Rust)\n\n\
         USAGE:\n  \
         pcsuite screen --usb [--seconds <N>] [--out <file.h265>]\n  \
         pcsuite screen --phone <IP> [--reg-ip <IP>] [--data-ip <IP>] [--remote] \
         [--seconds <N>] [--out <file.h265>] [--input-test]\n  \
         pcsuite clipboard  (--usb | --phone <IP> [--remote]) [--seconds <N>]\n  \
         pcsuite verify-code (--usb | --phone <IP> [--remote]) [--seconds <N>]\n  \
         pcsuite notify (--usb | --phone <IP> [--remote]) [--seconds <N>]\n  \
         pcsuite info (--usb | --phone <IP> [--remote])   (device model/OS + storage capacity)\n  \
         pcsuite ls (--usb | --phone <IP> [--remote]) [--type recent|image|video|audio|file|doc|home | --dir <手机目录>]\n  \
         pcsuite get (--usb | --phone <IP> [--remote]) <手机路径...> [--out <本地目录> 默认 .]   (文件或文件夹, 边收边写盘)\n  \
         pcsuite thumb (--usb | --phone <IP> [--remote]) <手机路径...> [--out <本地目录> 默认 .]\n  \
         pcsuite pull (--usb | --phone <IP> [--remote]) --path <phone-path> [--out <file>]\n  \
         pcsuite push (--usb | --phone <IP> [--remote]) <local-file...> [--to <手机目录>] [--overwrite]\n  \
         pcsuite recv (--usb | --phone <IP> [--remote]) [--out <本地目录> 默认 ~/Downloads]\n  \
         pcsuite share-recv [--out <本地目录>]   (互传/EasyShare 接收：独立 10191 监听，无需连接会话)\n  \
         pcsuite all (--usb | --phone <IP> [--remote]) [--screen|--clipboard|--verify|--notify] \
         [--seconds <N>] [--out <f>]\n  \
         pcsuite cloud status|login|region|register|presence|transfers|recv|devices|events|logout\n  \
         \x20    (vivo 账号模式)\n  \
         pcsuite cloud presence [--phone <IP>] [--seed <SEED>] [--remote]   (保持在线, 手机显示「可连」; 先 register)\n  \
         pcsuite cloud login --open-id <ID> --token <TOKEN>   (凭据来自 app 的扫码登录)\n  \
         pcsuite cloud transfers [--country <代码>]   (云传输: 列出等本机接收的文件)\n  \
         pcsuite cloud recv [--out <本地目录>] [--task <taskId>] [--seconds <N> 轮询间隔]   (云传输: 下载并回执)\n  \
         pcsuite cloud region --country <代码>   (账号区域, 决定云传输中转服务器: hk/sg/de/in/br…)\n\
         \x20                                       (clipboard+verify+notify in the background; type\n\
         \x20                                        `screen on`/`screen off` at the prompt to\n\
         \x20                                        toggle mirroring. --screen starts it on.)\n\n\
         Transports: --usb (adb forward/reverse), --phone <IP> (LAN ConnectFlow;\n\
         add --remote for connectType=1 / Tailscale), or --pair (QR: show a code,\n\
         scan it with the phone's PCSuite 扫码连接电脑; no IP/seed needed — works on\n\
         any command, e.g. `pcsuite screen --pair`, `pcsuite all --pair`; --lip <IP>\n\
         overrides the auto-detected LAN IP). Over LAN the phone reverse-connects to\n\
         this machine's IP for clipboard + images, so allow inbound 8904/5679 if a\n\
         firewall is on. --input-test scrolls to verify injection."
    );
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let args = parse_args();
    // Signed in, the account's openId is the one the phone checks a LAN sign
    // against (and the one the shared clipboard is scoped by), so every command
    // gets it without a PCSUITE_OPEN_ID of its own. The env var, when set, is an
    // explicit choice and still wins, matching the documented precedence.
    if std::env::var("PCSUITE_OPEN_ID").is_err() {
        if let Some(acc) = cloud::load_account() {
            tracing::debug!(open_id = %acc.open_id, "openId from the signed-in account");
            config::set_open_id(acc.open_id);
        }
    }
    match args.cmd.as_str() {
        "screen" => cmd_screen(args).await,
        "clipboard" => cmd_clipboard(args).await,
        "verify-code" => cmd_verify(args).await,
        "notify" => cmd_notify(args).await,
        "info" => cmd_info(args).await,
        "ls" => cmd_ls(args).await,
        "pull" => cmd_pull(args).await,
        "get" => cmd_get(args).await,
        "thumb" => cmd_thumb(args).await,
        "probe" => cmd_probe(args).await,
        "push" => cmd_push(args).await,
        "install" => cmd_install(args).await,
        "recv" => cmd_recv(args).await,
        "share-recv" => cmd_share_recv(args).await,
        "all" => cmd_all(args).await,
        "cloud" => cmd_cloud(args).await,
        "" | "help" | "-h" | "--help" => {
            print_help();
            Ok(())
        }
        other => {
            eprintln!("unknown command: {other}\n");
            print_help();
            Ok(())
        }
    }
}

/// Everything a feature needs, resolved for either transport (USB adb / LAN-remote).
struct Transport {
    /// Control + video host (and the 8904-handshake host).
    data_ip: String,
    token: String,
    /// IP the phone uses to reverse-connect to our 8904/5679 (SHADOW_LIKE `pcInfo.ip`).
    pc_ip: String,
    /// Where we bind our 8904/5679 servers.
    bind_addr: String,
    /// SHADOW_LIKE `pcInfo.connectType`: `"USB"` or `"WLAN"`.
    connect_type: String,
    /// Host:port of the phone's vdfs server for image fetch (phone→PC).
    vdfs_fetch_host: String,
    vdfs_fetch_port: u16,
    /// `Some(adb)` over USB — drives the clipboard port forwards + cleanup.
    usb_adb: Option<String>,
    /// Holds the LAN SSDP-presence task alive until the session ends.
    _reg: Option<Registration>,
}

/// Resolve the transport: USB (adb) when `--usb`, else LAN/remote ConnectFlow.
///
/// USB tunnels everything through `127.0.0.1` (the phone reaches our servers over
/// `adb reverse`, we reach the phone's vdfs over `adb forward`). LAN binds our
/// servers on all interfaces and tells the phone our real interface IP; image
/// fetch goes straight to `<phone>:5678`.
async fn resolve_transport(args: &Args, feature: &str) -> Result<Transport> {
    if args.pair {
        // QR pairing (local ls=true): show a QR, wait for the phone to scan + report
        // its IP, then run the normal LAN data plane with the QR-delivered token.
        let identity = config::default_identity();
        let lip = args
            .lip
            .clone()
            .or_else(local_lan_ip)
            .context("could not auto-detect this machine's LAN IP — pass --lip <IP>")?;
        let token = pair::random_token();
        let url = pair::qr_url(&token, &lip, &identity);
        tracing::info!(feature, %lip, "QR pairing mode");
        println!("\n📲 扫码配对 — 用手机 vivo PCSuite「扫码连接电脑」扫这个码:\n");
        render_qr(&url);
        println!("    (手动转码也行)  {url}");
        println!("    本机 LAN IP(lip)={lip}   监听 :{}   等手机扫码(最多 180s)…\n", pair::NOTIFY_PORT);

        let notify = pair::wait_for_phone(pair::NOTIFY_PORT, Duration::from_secs(180)).await?;
        println!(
            "✅ 手机已回投: {} (phoneIp={}, bleId={}, {})",
            notify.device_name, notify.phone_ip, notify.ble_id, notify.device_type
        );
        let data_ip = notify.phone_ip.clone();
        let pc_ip = local_ip_toward(&data_ip).unwrap_or(lip);
        return Ok(Transport {
            data_ip: data_ip.clone(),
            token,
            pc_ip,
            bind_addr: "0.0.0.0".into(),
            connect_type: "WLAN".into(),
            vdfs_fetch_host: data_ip,
            vdfs_fetch_port: 5678,
            usb_adb: None,
            _reg: None,
        });
    }
    if args.usb {
        tracing::info!(feature, "USB (adb) mode");
        let session = usb::prepare(UsbConfig {
            pc_name: Some(pcsuite_core::config::default_identity().device_name),
            ..UsbConfig::default()
        })
        .await?;
        // Full `/version` + `/base-info` before the WS, as on LAN: without the
        // account fields the phone's connection center doesn't count a USB
        // session as connected (and sends file shares via 云传输).
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            pcsuite_core::pre_ws_probe("127.0.0.1", &session.token, &session.conn_id),
        )
        .await;
        Ok(Transport {
            data_ip: "127.0.0.1".into(),
            token: session.token,
            pc_ip: "127.0.0.1".into(),
            bind_addr: "127.0.0.1".into(),
            connect_type: "USB".into(),
            vdfs_fetch_host: "127.0.0.1".into(),
            vdfs_fetch_port: 10382,
            usb_adb: Some(session.adb),
            _reg: None,
        })
    } else {
        let phone = args.phone.clone().context("--phone <IP> is required (or use --usb)")?;
        let reg_ip = args.reg_ip.clone().unwrap_or_else(|| phone.clone());
        let data_ip = args.data_ip.clone().unwrap_or_else(|| phone.clone());
        let stored_seed = if args.remote {
            None
        } else {
            config::default_stored_seed(&reg_ip)
        };
        tracing::info!(feature, %reg_ip, %data_ip, remote = args.remote, "LAN mode");
        let reg = register(RegisterConfig {
            reg_ip,
            identity: config::default_identity(),
            stored_seed,
            remote: args.remote,
            token: None,
            conn_id: None,
            presence: true,
        })
        .await?;
        let token = reg.token.clone();
        let pc_ip = local_ip_toward(&data_ip)
            .context("could not determine this machine's IP toward the phone")?;
        tracing::info!(%pc_ip, "phone will reverse-connect to this IP for clipboard/images");
        Ok(Transport {
            data_ip: data_ip.clone(),
            token,
            pc_ip,
            bind_addr: "0.0.0.0".into(),
            connect_type: "WLAN".into(),
            vdfs_fetch_host: data_ip,
            vdfs_fetch_port: 5678,
            usb_adb: None,
            _reg: Some(reg),
        })
    }
}

/// Tear down whatever [`resolve_transport`] set up. `clipboard` removes the
/// clipboard-specific USB forwards too.
async fn cleanup_transport(t: &Transport, clipboard: bool) {
    if let Some(adb) = &t.usb_adb {
        if clipboard {
            teardown_clipboard_forwards(adb).await;
        }
        usb::cleanup(adb).await;
    }
}

/// The local interface IP that routes toward `peer` (UDP "connect" picks the route
/// without sending a packet). Works for both LAN and Tailscale peers.
fn local_ip_toward(peer: &str) -> Option<String> {
    use std::net::UdpSocket;
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect((peer, 9)).ok()?; // discard service; no traffic sent
    Some(sock.local_addr().ok()?.ip().to_string())
}

/// This machine's LAN IPv4 (en0/en1/en2), skipping Tailscale (100.x). macOS path via
/// `ipconfig getifaddr`; falls back to the route toward a private LAN address.
fn local_lan_ip() -> Option<String> {
    for iface in ["en0", "en1", "en2"] {
        if let Ok(out) = std::process::Command::new("ipconfig")
            .args(["getifaddr", iface])
            .output()
        {
            let ip = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !ip.is_empty() && !ip.starts_with("100.") {
                return Some(ip);
            }
        }
    }
    local_ip_toward("192.168.0.1").filter(|ip| !ip.starts_with("100."))
}

/// Render the pairing QR for scanning (best-effort). On macOS, generate a PNG via
/// CoreImage (`swift`) and open it in Preview; the caller always prints the URL too,
/// so a headless box can still turn it into a QR by hand.
fn render_qr(url: &str) {
    if let Err(e) = render_qr_macos(url) {
        tracing::debug!(err = %e, "QR PNG render unavailable — scan the URL above");
    }
}

fn render_qr_macos(url: &str) -> Result<()> {
    let dir = std::env::temp_dir();
    let swift = dir.join("pcsuite_qrgen.swift");
    let png = dir.join("pcsuite_pair_qr.png");
    std::fs::write(&swift, QRGEN_SWIFT)?;
    let out = std::process::Command::new("swift")
        .arg(&swift)
        .arg(url)
        .arg(&png)
        .output()
        .context("run swift (needs Xcode CLT) to render QR")?;
    if !out.status.success() {
        anyhow::bail!("qrgen: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let _ = std::process::Command::new("open").arg(&png).status();
    println!("    🟦 QR 已生成并打开预览: {}", png.display());
    Ok(())
}

/// Offline CoreImage QR generator (mirrors `re/lan/qrgen.swift`). Embedded so the CLI
/// has no extra crate dependency for QR rendering.
const QRGEN_SWIFT: &str = r#"import Foundation
import CoreImage
import AppKit
let args = CommandLine.arguments
guard args.count >= 3 else { exit(2) }
guard let f = CIFilter(name: "CIQRCodeGenerator") else { exit(3) }
f.setValue(args[1].data(using: .utf8)!, forKey: "inputMessage")
f.setValue("M", forKey: "inputCorrectionLevel")
guard let base = f.outputImage else { exit(4) }
let img = base.transformed(by: CGAffineTransform(scaleX: 12, y: 12))
let ctx = CIContext()
guard let cg = ctx.createCGImage(img, from: img.extent) else { exit(5) }
let rep = NSBitmapImageRep(cgImage: cg)
guard let png = rep.representation(using: .png, properties: [:]) else { exit(6) }
try! png.write(to: URL(fileURLWithPath: args[2]))
"#;

async fn cmd_screen(args: Args) -> Result<()> {
    let t = resolve_transport(&args, "screen").await?;
    tracing::info!(token = %&t.token[..10.min(t.token.len())], "token ready (…)");
    let result = stream_screen(&t.data_ip, &t.token, &args).await;
    cleanup_transport(&t, false).await;
    result
}

/// Open the data plane and consume frames (count / dump) for the configured time.
async fn stream_screen(data_ip: &str, token: &str, args: &Args) -> Result<()> {
    let mut screen = Screen::open(data_ip, token, ScreenParams::default()).await?;

    // Optional: prove control input works by scrolling the phone at screen centre.
    if args.input_test {
        match screen.input() {
            Some(handle) => {
                tracing::info!("input-test: scrolling phone centre (watch the device)");
                tokio::spawn(async move {
                    // reference frame 1000x2000 -> centre = (500, 1000)
                    for i in 0..10 {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        let dir = if i < 5 { -1 } else { 1 };
                        let _ = handle.scroll(dir, 500, 1000, 1000, 2000).await;
                    }
                });
            }
            None => tracing::warn!("--input-test: control-input channel unavailable"),
        }
    }

    let mut out = match &args.out {
        Some(path) => Some(std::fs::File::create(path)?),
        None => None,
    };
    let seconds = args.seconds.unwrap_or(6.0);
    let t0 = Instant::now();
    let limit = (seconds > 0.0).then(|| Duration::from_secs_f64(seconds));
    let mut frames = 0u64;
    let mut bytes = 0u64;

    loop {
        if let Some(lim) = limit {
            if t0.elapsed() >= lim {
                break;
            }
        }
        let next = match limit {
            Some(lim) => {
                let remaining = lim.saturating_sub(t0.elapsed()).max(Duration::from_millis(1));
                match tokio::time::timeout(remaining, screen.next_frame()).await {
                    Ok(f) => f,
                    Err(_) => break,
                }
            }
            None => screen.next_frame().await,
        };
        let Some(frame) = next else { break };
        frames += 1;
        bytes += frame.len() as u64;
        if let Some(f) = out.as_mut() {
            use std::io::Write;
            f.write_all(&frame)?;
        }
        if frames % 30 == 0 {
            tracing::info!(frames, kb = bytes / 1024, secs = t0.elapsed().as_secs_f64(), "…streaming");
        }
    }

    let dt = t0.elapsed().as_secs_f64();
    let fps = if dt > 0.0 { frames as f64 / dt } else { 0.0 };
    tracing::info!(frames, kb = bytes / 1024, secs = dt, fps, "done");
    if frames > 0 {
        println!(
            "✅ pure-Rust core: token ok → control WS → req_authrity → mirror WS → {frames} HEVC frames ({} KB, {fps:.1} fps)",
            bytes / 1024
        );
    } else {
        println!("⚠ connected but received 0 frames (screen static? permission prompt?)");
    }
    Ok(())
}

async fn cmd_clipboard(args: Args) -> Result<()> {
    let identity = config::default_identity();
    let t = resolve_transport(&args, "clipboard").await?;
    if let Some(adb) = &t.usb_adb {
        setup_clipboard_forwards(adb).await;
    }

    let cfg = ClipboardConfig {
        data_ip: t.data_ip.clone(),
        pc_ip: t.pc_ip.clone(),
        bind_addr: t.bind_addr.clone(),
        token: t.token.clone(),
        open_id: identity.open_id.clone(),
        device_name: identity.device_name.clone(),
        connect_type: t.connect_type.clone(),
        vdfs_fetch_host: t.vdfs_fetch_host.clone(),
        vdfs_fetch_port: t.vdfs_fetch_port,
        recv_from_phone: true,
        send_to_phone: true,
    };
    let backend: Arc<dyn ClipboardBackend> = Arc::new(MacClipboard);

    println!("📋 clipboard relay running — copy text or an image on Mac or phone to sync. Ctrl-C to stop.");
    let run = run_clipboard(cfg, backend);
    let seconds = args.seconds.unwrap_or(0.0); // clipboard default: run forever
    let result = if seconds > 0.0 {
        match tokio::time::timeout(Duration::from_secs_f64(seconds), run).await {
            Ok(r) => r,
            Err(_) => {
                tracing::info!("clipboard: time limit reached");
                Ok(())
            }
        }
    } else {
        run.await
    };

    cleanup_transport(&t, true).await;
    result
}

/// Wire up the USB port plumbing the clipboard relay needs:
/// - reverse 8904: phone reverse-connects to our 8904 relay
/// - reverse 5679: phone fetches PC images from our vdfs server (PC→phone paste)
/// - forward 10382→5678: we fetch phone images from its vdfs server (phone→PC paste)
async fn setup_clipboard_forwards(adb: &str) {
    pcsuite_core::adb::run_ok(adb, &["reverse", "tcp:8904", "tcp:8904"]).await;
    pcsuite_core::adb::run_ok(adb, &["reverse", "tcp:5679", "tcp:5679"]).await;
    pcsuite_core::adb::run_ok(adb, &["forward", "tcp:10382", "tcp:5678"]).await;
}

async fn teardown_clipboard_forwards(adb: &str) {
    pcsuite_core::adb::run_ok(adb, &["reverse", "--remove", "tcp:8904"]).await;
    pcsuite_core::adb::run_ok(adb, &["reverse", "--remove", "tcp:5679"]).await;
    pcsuite_core::adb::run_ok(adb, &["forward", "--remove", "tcp:10382"]).await;
}

/// macOS clipboard backend via `pbpaste`/`pbcopy` (text) and `osascript` (images).
struct MacClipboard;

impl ClipboardBackend for MacClipboard {
    fn get_text(&self) -> Option<String> {
        let out = std::process::Command::new("pbpaste").output().ok()?;
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn set_text(&self, text: &str) -> Result<()> {
        use std::io::Write;
        let mut child = std::process::Command::new("pbcopy")
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        if let Some(stdin) = child.stdin.as_mut() {
            stdin.write_all(text.as_bytes())?;
        }
        child.wait()?;
        Ok(())
    }

    fn image_signature(&self) -> Option<String> {
        // `clipboard info` is cheap and changes with the image; gate on an image class.
        let out = std::process::Command::new("osascript")
            .args(["-e", "clipboard info"])
            .output()
            .ok()?;
        let info = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let is_image = ["picture", "PNGf", "TIFF", "8BPS", "JPEG"]
            .iter()
            .any(|k| info.contains(k));
        is_image.then_some(info)
    }

    fn get_image(&self) -> Option<Vec<u8>> {
        // Coerce the clipboard to JPEG, write to a temp file, read it back. Fails
        // (→ None) when the clipboard holds no image.
        let dest = std::env::temp_dir().join("pcsuite_clip_get.jpeg");
        let dest_s = dest.to_string_lossy();
        let script = format!(
            "set d to (the clipboard as JPEG picture)\n\
             set f to (open for access (POSIX file \"{dest_s}\") with write permission)\n\
             set eof f to 0\nwrite d to f\nclose access f"
        );
        let ok = std::process::Command::new("osascript")
            .args(["-e", &script])
            .output()
            .ok()
            .is_some_and(|o| o.status.success());
        if !ok {
            return None;
        }
        std::fs::read(&dest).ok().filter(|b| !b.is_empty())
    }

    fn set_image(&self, data: &[u8], mime: &str) -> Result<()> {
        let (ext, class) = match mime {
            "image/png" => ("png", "«class PNGf»"),
            "image/gif" => ("gif", "GIF picture"),
            "image/tiff" => ("tiff", "TIFF picture"),
            "image/bmp" => ("bmp", "«class BMP »"),
            _ => ("jpeg", "JPEG picture"),
        };
        let path = std::env::temp_dir().join(format!("pcsuite_clip_set.{ext}"));
        std::fs::write(&path, data)?;
        let path_s = path.to_string_lossy();
        let script = format!("set the clipboard to (read (POSIX file \"{path_s}\") as {class})");
        let out = std::process::Command::new("osascript")
            .args(["-e", &script])
            .output()?;
        if !out.status.success() {
            anyhow::bail!("osascript set image: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }
}

async fn cmd_verify(args: Args) -> Result<()> {
    let t = resolve_transport(&args, "verify-code").await?;
    let cfg = VerifyConfig {
        data_ip: t.data_ip.clone(),
        token: t.token.clone(),
    };
    println!("🔑 verify-code relay running — receive an SMS code on the phone; it'll be copied to the Mac clipboard. Ctrl-C to stop.");
    let run = run_verify(cfg, |code, sign| {
        println!("★ SMS code: {code}  (from: {sign})");
        copy_to_clipboard(code);
    });
    let seconds = args.seconds.unwrap_or(0.0);
    let result = if seconds > 0.0 {
        match tokio::time::timeout(Duration::from_secs_f64(seconds), run).await {
            Ok(r) => r,
            Err(_) => {
                tracing::info!("verify-code: time limit reached");
                Ok(())
            }
        }
    } else {
        run.await
    };
    cleanup_transport(&t, false).await;
    result
}

fn copy_to_clipboard(text: &str) {
    use std::io::Write;
    if let Ok(mut child) = std::process::Command::new("pbcopy")
        .stdin(std::process::Stdio::piped())
        .spawn()
    {
        if let Some(stdin) = child.stdin.as_mut() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    }
}

/// Relay phone notifications: each one the phone forwards is printed and shown as a
/// native macOS notification.
async fn cmd_notify(args: Args) -> Result<()> {
    let t = resolve_transport(&args, "notify").await?;
    let cfg = NotifyConfig {
        data_ip: t.data_ip.clone(),
        token: t.token.clone(),
    };
    println!("🔔 notification relay running — phone notifications will appear on the Mac. Ctrl-C to stop.");
    let run = run_notify(cfg, show_phone_notification);
    let seconds = args.seconds.unwrap_or(0.0);
    let result = if seconds > 0.0 {
        match tokio::time::timeout(Duration::from_secs_f64(seconds), run).await {
            Ok(r) => r,
            Err(_) => {
                tracing::info!("notify: time limit reached");
                Ok(())
            }
        }
    } else {
        run.await
    };
    cleanup_transport(&t, false).await;
    result
}

/// Print a forwarded phone notification and surface it as a native macOS banner.
fn show_phone_notification(n: &pcsuite_core::Notification) {
    let title = if n.title.is_empty() { &n.app_name } else { &n.title };
    println!("🔔 [{}] {} — {}", n.app_name, title, n.content);
    display_mac_notification(title, &n.app_name, &n.content);
}

/// Post a native macOS notification via `osascript` (best-effort, fire-and-forget).
fn display_mac_notification(title: &str, subtitle: &str, body: &str) {
    // Escape backslashes and double-quotes for the AppleScript string literals.
    fn esc(s: &str) -> String {
        s.replace('\\', "\\\\").replace('"', "\\\"")
    }
    let script = format!(
        "display notification \"{}\" with title \"{}\" subtitle \"{}\"",
        esc(body),
        esc(title),
        esc(subtitle),
    );
    let _ = std::process::Command::new("osascript")
        .arg("-e")
        .arg(script)
        .output();
}

/// Show phone device info (storage capacity, model, OS) via the 10380 `/base-info`
/// gateway — the desktop app's device-panel data. Opens the control session to learn
/// the phone's `mobileDeviceId`, then fetches.
async fn cmd_info(args: Args) -> Result<()> {
    let identity = config::default_identity();
    let t = resolve_transport(&args, "info").await?;
    let session = Session::connect(&t.data_ip, &t.token).await?;
    let phone = session.phone_info(&t.pc_ip, &t.connect_type, &identity).await?;

    let result = device::fetch(&t.data_ip, &t.token, &phone.mobile_device_id).await;
    drop(session);
    cleanup_transport(&t, false).await;

    let info = result?;
    let brand = if info.mobile_brand.is_empty() { String::new() } else { format!(" ({})", info.mobile_brand) };
    println!("📱 {}{}", phone.mobile_device_name, brand);
    if !info.product.is_empty() || !info.android_version.is_empty() {
        println!("   型号 {}   Android {}   OS {}", info.product, info.android_version, info.os_version);
    }
    if info.width_pixels > 0 {
        let fold = if info.fold_screen { "  折叠屏" } else { "" };
        println!("   屏幕 {}×{}{}", info.width_pixels, info.height_pixels, fold);
    }
    println!(
        "   存储 {} GB 可用 / {} GB 总  ({} 可用)",
        info.available_storage_gb, info.total_storage_gb, human_size(info.available_bytes)
    );
    if !info.vivo_account.is_empty() {
        println!("   账号 {}", info.vivo_account);
    }
    if !info.open_id.is_empty() {
        println!("   openId {}", info.open_id);
    }
    Ok(())
}

/// Browse a phone file/media category over the mdfs HTTP API (10380). Opens the
/// control session (to learn the phone's `mobileDeviceId`), then lists.
async fn cmd_ls(args: Args) -> Result<()> {
    let identity = config::default_identity();
    let kind = match args.list_type.as_deref() {
        Some(s) => ListKind::parse(s)
            .with_context(|| format!("unknown --type {s:?} (recent|image|video|audio|file|doc|home)"))?,
        None => ListKind::Recent,
    };

    let t = resolve_transport(&args, "ls").await?;
    let session = Session::connect(&t.data_ip, &t.token).await?;
    let phone = session.phone_info(&t.pc_ip, &t.connect_type, &identity).await?;
    tracing::info!(device = %phone.mobile_device_id, name = %phone.mobile_device_name, "phone session resolved");

    let result = match args.dir.as_deref() {
        Some(dir) => mdfs::list_dir(&t.data_ip, &t.token, &phone.mobile_device_id, dir, 0, 500)
            .await
            .map(|p| {
                println!("📂 {dir} — {} of {} item(s)", p.entries.len(), p.total);
                p.entries
            }),
        None => mdfs::list(&t.data_ip, &t.token, &phone.mobile_device_id, kind, 0, 500).await,
    };
    drop(session);
    cleanup_transport(&t, false).await;

    let entries = result?;
    if args.dir.is_none() {
        println!("📂 {:?} — {} item(s) on {}", kind, entries.len(), phone.mobile_device_name);
    }
    for e in &entries {
        let tag = if e.is_dir { "d" } else { "-" };
        let extra = if e.duration_ms > 0 {
            format!("  [{}s]", e.duration_ms / 1000)
        } else {
            String::new()
        };
        println!("{tag} {:>9}  {}{}", human_size(e.size), e.path, extra);
    }
    Ok(())
}

/// Download one phone file by path over the mdfs HTTP plane (`download_info` +
/// `download` tar stream on 10380) — the desktop app's path, which works without the
/// vdfs (5678) serving gate.
async fn cmd_pull(args: Args) -> Result<()> {
    let identity = config::default_identity();
    let path = args.path.clone().context("--path <phone-path> is required")?;

    let t = resolve_transport(&args, "pull").await?;
    let session = Session::connect(&t.data_ip, &t.token).await?;
    let phone = session.phone_info(&t.pc_ip, &t.connect_type, &identity).await?;
    tracing::info!(device = %phone.mobile_device_id, %path, "pulling");

    let fetched = mdfs::download(&t.data_ip, &t.token, &phone.mobile_device_id, &path).await;
    drop(session);
    cleanup_transport(&t, false).await;

    let bytes = fetched?;
    let out = args.out.clone().unwrap_or_else(|| {
        std::path::Path::new(&path)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "pulled.bin".into())
    });
    std::fs::write(&out, &bytes).with_context(|| format!("write {out}"))?;
    println!("✅ pulled {} → {out} ({} bytes)", path, bytes.len());
    Ok(())
}

/// Download phone files/folders into a local directory over mdfs, streaming the
/// tar to disk with a progress line.
async fn cmd_get(args: Args) -> Result<()> {
    let identity = config::default_identity();
    if args.files.is_empty() {
        anyhow::bail!("用法: pcsuite get (--usb | --phone <IP> [--remote]) <手机路径...> [--out <本地目录>]");
    }
    let out_dir = std::path::PathBuf::from(args.out.clone().unwrap_or_else(|| ".".into()));

    let t = resolve_transport(&args, "get").await?;
    let session = Session::connect(&t.data_ip, &t.token).await?;
    let phone = session.phone_info(&t.pc_ip, &t.connect_type, &identity).await?;

    // Folders are told apart by listing their parent (the phone reports isDirectory).
    let mut items = Vec::new();
    for path in &args.files {
        let parent = std::path::Path::new(path)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".into());
        let listed = mdfs::list_dir(&t.data_ip, &t.token, &phone.mobile_device_id, &parent, 0, 5000).await;
        let found = listed.ok().and_then(|p| p.entries.into_iter().find(|e| &e.path == path));
        items.push(mdfs::DownloadItem {
            path: path.clone(),
            is_dir: found.as_ref().is_some_and(|e| e.is_dir),
            size: found.map_or(0, |e| e.size),
        });
    }
    let total: u64 = items.iter().map(|i| i.size).sum();
    let started = Instant::now();
    let mut last = Instant::now();
    let result = mdfs::download_to_dir(
        &t.data_ip,
        &t.token,
        &phone.mobile_device_id,
        &items,
        &out_dir,
        move |done| {
            if last.elapsed() >= Duration::from_millis(500) {
                last = Instant::now();
                let mbps = done as f64 / 1e6 / started.elapsed().as_secs_f64().max(0.001);
                eprint!("\r  {} / {}  {mbps:.1} MB/s   ", human_size(done), human_size(total));
            }
        },
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .await;
    eprintln!();
    drop(session);
    cleanup_transport(&t, false).await;

    for p in result? {
        println!("✅ {}", p.display());
    }
    println!("   {:.1}s", started.elapsed().as_secs_f64());
    Ok(())
}

/// Fetch thumbnails for phone paths and write them as `<n>-<name>.jpg`.
/// Send raw requests to 10380 routes over one session and print the replies.
/// Each positional arg is a route (`/pc_file_manager/...?a=b`); `--body` makes
/// them POSTs with that JSON. Reverse-engineering aid.
async fn cmd_probe(args: Args) -> Result<()> {
    let identity = config::default_identity();
    if args.files.is_empty() {
        anyhow::bail!("用法: pcsuite probe (--usb | --phone <IP> [--remote]) <route...> [--body <json>]");
    }
    let body: Option<serde_json::Value> = args
        .body
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .context("--body is not JSON")?;
    let t = resolve_transport(&args, "probe").await?;
    let session = Session::connect(&t.data_ip, &t.token).await?;
    let phone = session.phone_info(&t.pc_ip, &t.connect_type, &identity).await?;
    for route in &args.files {
        let method = if body.is_some() { "POST" } else { "GET" };
        match mdfs::raw_request(&t.data_ip, &t.token, &phone.mobile_device_id, method, route, body.as_ref()).await {
            Ok((status, resp)) => {
                let text = String::from_utf8_lossy(&resp);
                let shown: String = text.chars().take(3000).collect();
                println!("== {method} {route} → {status} ({} bytes)\n{shown}", resp.len());
            }
            Err(e) => println!("== {method} {route} → error: {e:#}"),
        }
    }
    drop(session);
    cleanup_transport(&t, false).await;
    Ok(())
}

async fn cmd_thumb(args: Args) -> Result<()> {
    let identity = config::default_identity();
    if args.files.is_empty() {
        anyhow::bail!("用法: pcsuite thumb (--usb | --phone <IP> [--remote]) <手机路径...> [--out <本地目录>]");
    }
    let out_dir = std::path::PathBuf::from(args.out.clone().unwrap_or_else(|| ".".into()));
    std::fs::create_dir_all(&out_dir)?;

    let t = resolve_transport(&args, "thumb").await?;
    let session = Session::connect(&t.data_ip, &t.token).await?;
    let phone = session.phone_info(&t.pc_ip, &t.connect_type, &identity).await?;
    let result = mdfs::thumbnails(&t.data_ip, &t.token, &phone.mobile_device_id, &args.files).await;
    drop(session);
    cleanup_transport(&t, false).await;

    let thumbs = result?;
    println!("🖼  {} of {} thumbnail(s)", thumbs.len(), args.files.len());
    for (i, (path, bytes)) in thumbs.iter().enumerate() {
        let name = std::path::Path::new(path)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let out = out_dir.join(format!("{i}-{name}.jpg"));
        std::fs::write(&out, bytes)?;
        println!("  {:>9}  {} → {}", human_size(bytes.len() as u64), path, out.display());
    }
    Ok(())
}

/// Upload local files to the phone (desktop 拖拽上传路径): `drop_files_info` 登记 +
/// `/upload/drop_file_to_phone` 流式 tar(chunked)。v1 只收普通文件。
async fn cmd_push(args: Args) -> Result<()> {
    let identity = config::default_identity();
    if args.files.is_empty() {
        anyhow::bail!("用法: pcsuite push (--usb | --phone <IP> [--remote]) <本地文件...> [--to <手机目录>] [--overwrite]");
    }

    let paths: Vec<std::path::PathBuf> = args.files.iter().map(std::path::PathBuf::from).collect();
    let items = mdfs::upload_items(&paths)?;
    if items.is_empty() {
        anyhow::bail!("没有可上传的文件（文件夹是空的？）");
    }

    let t = resolve_transport(&args, "push").await?;
    let session = Session::connect(&t.data_ip, &t.token).await?;
    let phone = session.phone_info(&t.pc_ip, &t.connect_type, &identity).await?;
    let total: u64 = items.iter().map(|it| it.size).sum();
    tracing::info!(device = %phone.mobile_device_id, files = items.len(), bytes = total, "pushing");

    let result = mdfs::upload_files(
        &t.data_ip,
        &t.token,
        &phone.mobile_device_id,
        args.to.as_deref().unwrap_or(""),
        args.overwrite,
        &items,
    )
    .await;
    drop(session);
    cleanup_transport(&t, false).await;

    result?;
    let dest = args.to.as_deref().unwrap_or("手机默认目录(Download/vivo办公套件)");
    println!(
        "✅ pushed {} file(s) ({}) → {dest}",
        items.iter().filter(|it| !it.is_dir).count(),
        human_size(total)
    );
    Ok(())
}

/// Install a local APK by streaming it to the phone's pcsuite `/upload/install-apk`
/// control-plane endpoint (the same channel the official desktop uses to push its
/// own updates). The phone saves the body to `Download/<name>` and installs it under
/// pcsuite's authorised identity. Keeps the session alive across the upload.
async fn cmd_install(args: Args) -> Result<()> {
    let identity = config::default_identity();
    if args.files.is_empty() {
        anyhow::bail!("用法: pcsuite install (--usb | --phone <IP> [--remote]) <本地APK>");
    }
    let apk_path = std::path::PathBuf::from(&args.files[0]);
    let apk_name = apk_path
        .file_name()
        .and_then(|s| s.to_str())
        .context("APK 文件名无效")?
        .to_string();
    let apk_bytes =
        std::fs::read(&apk_path).with_context(|| format!("读取 APK 失败: {}", apk_path.display()))?;
    tracing::info!(name = %apk_name, bytes = apk_bytes.len(), "pcsuite install-apk");

    let t = resolve_transport(&args, "install").await?;
    let session = Session::connect(&t.data_ip, &t.token).await?;
    let phone = session.phone_info(&t.pc_ip, &t.connect_type, &identity).await?;

    let result =
        mdfs::install_apk(&t.data_ip, &t.token, &phone.mobile_device_id, &apk_name, &apk_bytes).await;
    drop(session);
    cleanup_transport(&t, false).await;

    let (status, resp) = result?;
    let text = String::from_utf8_lossy(&resp);
    println!("install-apk → HTTP {status} ({} bytes): {}", resp.len(), text.trim());
    Ok(())
}

/// Receive phone-initiated「快传 / 发送到电脑」batches: the phone announces
/// `FILE_TRANS_TAG:[...]` on the control WS, we pull the files over the mdfs
/// download plane and ack on the same WS. Batches are handled one at a time
/// (inline), so a transfer already in progress naturally queues later ones.
async fn cmd_recv(args: Args) -> Result<()> {
    use pcsuite_core::filetrans;
    use tokio::sync::broadcast::error::RecvError;

    let identity = config::default_identity();
    let out_dir = args.out.clone().unwrap_or_else(|| {
        let home = std::env::var("HOME").unwrap_or_default();
        let dl = format!("{home}/Downloads");
        if !home.is_empty() && std::path::Path::new(&dl).is_dir() {
            dl
        } else {
            ".".to_string()
        }
    });
    std::fs::create_dir_all(&out_dir).with_context(|| format!("mkdir {out_dir}"))?;

    let t = resolve_transport(&args, "recv").await?;
    let session = Session::connect(&t.data_ip, &t.token).await?;
    let phone = session.phone_info(&t.pc_ip, &t.connect_type, &identity).await?;
    tracing::info!(device = %phone.mobile_device_id, name = %phone.mobile_device_name, "recv session resolved");

    println!("📥 等待手机「快传/发送到电脑」…  保存到 {out_dir}   Ctrl-C 退出");
    let mut rx = session.control().subscribe();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            msg = rx.recv() => match msg {
                Err(RecvError::Closed) => break,
                Err(RecvError::Lagged(n)) => {
                    tracing::warn!(skipped = n, "control messages lagged");
                }
                Ok(text) => {
                    if filetrans::is_cancel(&text) {
                        println!("⚠ 手机取消了当前传输");
                        continue;
                    }
                    let Some(batch) = filetrans::parse_file_trans_tag(&text) else {
                        continue;
                    };
                    if batch.is_empty() {
                        continue;
                    }
                    println!("📥 收到 {} 个文件:", batch.len());
                    for it in &batch {
                        println!("   {:>9}  {}", human_size(it.size), it.file_name);
                    }
                    // Same id on both mdfs requests and in the receipt (official behaviour).
                    let task_id = mdfs::new_transfer_id();
                    let ok = recv_batch(&t.data_ip, &t.token, &phone.mobile_device_id, &task_id, &batch, &out_dir).await;
                    let receipt = match ok {
                        Ok(n) => filetrans::success_receipt(&task_id, n),
                        Err(e) => {
                            println!("✗ 接收失败: {e:#}");
                            filetrans::fail_receipt(&task_id, batch.len() as u32, 0)
                        }
                    };
                    if let Err(e) = session.control().send(receipt).await {
                        tracing::warn!(err = %e, "receipt send failed");
                    }
                    if !rx.is_empty() {
                        println!("· 还有排队的控制消息，继续处理");
                    }
                }
            },
        }
    }

    drop(session);
    cleanup_transport(&t, false).await;
    Ok(())
}

/// Receive vivo 互传 (EasyShare) batches: standalone 10191 listener, no session
/// needed — the phone discovers this Mac via the SSDP presence and connects to
/// *us*. Events arrive as FileTransEvent (started/done/failed).
async fn cmd_share_recv(args: Args) -> Result<()> {
    let out_dir = args.out.clone().unwrap_or_else(|| {
        let home = std::env::var("HOME").unwrap_or_default();
        let dl = format!("{home}/Downloads");
        if !home.is_empty() && std::path::Path::new(&dl).is_dir() {
            dl
        } else {
            ".".to_string()
        }
    });
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let cfg = pcsuite_core::ShareConfig {
        save_dir: out_dir.clone(),
    };
    let _recv = pcsuite_core::ShareReceiver::start(cfg, move |ev| {
        let _ = tx.send(ev.to_json());
    })
    .await
    .context("互传 receiver 启动失败")?;
    println!("📥 互传接收就绪 :10191 — 手机上点「互传→我的设备→本机」发送。保存到 {out_dir}   Ctrl-C 退出");
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            msg = rx.recv() => match msg {
                None => break,
                Some(json) => println!("📥 {json}"),
            },
        }
    }
    Ok(())
}

/// Pull one announced batch over mdfs and write every tar entry into `out_dir`.
/// Returns the number of files written.
async fn recv_batch(
    data_ip: &str,
    token: &str,
    device_id: &str,
    task_id: &str,
    batch: &[pcsuite_core::filetrans::FileTransItem],
    out_dir: &str,
) -> Result<u32> {
    let paths: Vec<String> = batch.iter().map(|it| it.path.clone()).collect();
    let total: u64 = batch.iter().map(|it| it.size).sum();
    let files = mdfs::download_batch(data_ip, token, device_id, task_id, &paths, total).await?;
    let mut written = 0u32;
    for (name, bytes) in &files {
        // Tar entry names come from the phone — keep only the basename.
        let safe = std::path::Path::new(name)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("recv-{written}.bin"));
        let dest = format!("{out_dir}/{safe}");
        std::fs::write(&dest, bytes).with_context(|| format!("write {dest}"))?;
        println!("   ✅ {safe} ({} bytes) → {dest}", bytes.len());
        written += 1;
    }
    println!("✅ 本批完成: {written}/{} 个文件", batch.len());
    Ok(written)
}

/// Human-readable byte count.
fn human_size(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// Unified session: screen + clipboard + verify-code over one control connection.
/// `pcsuite cloud …` — the vivo-account mode: sign in with credentials the app's
/// QR login produced, register this PC with the connection center, and list the
/// account's devices (each phone's LAN address comes back with it, so it can be
/// fed straight to `--phone`).
///
/// Serverless mode never runs any of this; the commands here are the only place
/// the CLI talks to a vendor server.
async fn cmd_cloud(args: Args) -> Result<()> {
    let sub = args.sub.clone().unwrap_or_else(|| "status".into());
    match sub.as_str() {
        "login" => {
            let (Some(open_id), Some(token)) = (args.open_id.clone(), args.token.clone()) else {
                anyhow::bail!(
                    "cloud login needs --open-id <ID> --token <TOKEN>\n\
                     Both come from the QR login (app menu → 「vivo 账号…」→ 扫码登录);\n\
                     the CLI cannot show the login page itself."
                );
            };
            let mut acc = cloud::Account::new(open_id, token);
            if let Some(cc) = args.country.clone() {
                acc.country_code = cc;
            }
            cloud::save_account(&acc)?;
            println!("✅ 已保存账号凭据 → {}", show_account_path());
            println!("   openId  {}", acc.open_id);
            println!("   区域    {}  (用 --country 改)", acc.country_code);
            println!("   本机 deviceId {}", cloud::pc_device_id()?);
            println!("   下一步: pcsuite cloud register");
            Ok(())
        }
        "logout" => {
            cloud::clear_account()?;
            println!("✅ 已清除本机保存的账号凭据");
            Ok(())
        }
        "status" => {
            let device_id = cloud::pc_device_id()?;
            println!("模式        {}", config::mode().as_str());
            println!("deviceId    {device_id}");
            println!("clipPcId    {}  (deviceId 前 6 位)", cloud::derived_clip_pc_id()?);
            println!("本机 LAN IP {}", cloud::local_ipv4s().join(", "));
            match cloud::load_account() {
                Some(a) => {
                    println!("账号        已登录 openId={}", a.open_id);
                    // The region decides which relay host cloud transfer talks
                    // to; a wrong one looks like an auth failure, so show it.
                    println!("区域        {}", a.country_code);
                    println!("云传输中转  {}", cloudshare::bridge_host(&a.country_code));
                    if let Some(ms) = a.token_issued_at() {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as i64)
                            .unwrap_or(0);
                        let age_days = (now - ms) as f64 / 86_400_000.0;
                        println!("token 签发  约 {age_days:.1} 天前");
                    }
                }
                None => println!("账号        未登录  (先跑 pcsuite cloud login)"),
            }
            Ok(())
        }
        "register" => {
            let cc = cloud::ConnectCenter::new(require_account()?)?;
            cc.register_self_with(args.push_client_id.as_deref()).await?;
            // Persist the (real) businessId so `cloud presence` reuses it without
            // an env var — the two MUST agree or the phone shows 「未发现」.
            let mac = config::default_identity().pc_mac;
            if !config::is_pc_mac_placeholder(&mac) {
                match config::persist_pc_mac(&mac) {
                    Ok(p) => println!("   businessId {mac} 已写入 {}", p.display()),
                    Err(e) => println!("   (提示: businessId {mac} 未能持久化: {e})"),
                }
            }
            println!("✅ 已把本机注册到连接中心, deviceId={}", cc.device_id());
            if let Some(id) = &args.push_client_id {
                println!("   pushInfo.clientId = {id}");
            }
            println!("   下一步: pcsuite cloud presence   (保持在线, 让手机显示「可连」)");
            Ok(())
        }
        "presence" => cmd_cloud_presence(&args).await,
        "raw" => {
            let cc = cloud::ConnectCenter::new(require_account()?)?;
            let path = args.path.clone().unwrap_or_else(|| "/device/list".into());
            let v = cc.raw(if args.remote { "GET" } else { "POST" }, &path).await?;
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(())
        }
        "events" => {
            // Probe: can a client without a push channel pull the connect
            // request the phone created, instead of being pushed its id?
            let cc = cloud::ConnectCenter::new(require_account()?)?;
            let v = cc.events(args.event_id.as_deref()).await?;
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(())
        }
        "devices" => {
            let cc = cloud::ConnectCenter::new(require_account()?)?;
            let list = cc.device_list().await?;
            if list.is_empty() {
                println!("(账号下没有设备)");
                return Ok(());
            }
            for d in &list {
                let kind = if d.is_phone() { "📱" } else { "💻" };
                let ip = d.ip().unwrap_or("-");
                println!("{kind} {:<22} {ip:<16} {:<10} 上报 {}", d.name, d.model, d.report_time);
                // The phone publishes its own connectType=2 seeds here — the values
                // that otherwise have to be copied out of an official pairing.
                for (ip, seed) in &d.seeds {
                    println!("   seed {ip} = {seed}");
                }
            }
            println!("\n提示: 手机的 IP 可直接喂给 `pcsuite screen --phone <IP> --remote`");
            println!("      上面列出的 seed 可写进 pcsuite.json 的 \"seeds\"(connectType=2)");
            Ok(())
        }
        "region" => {
            let Some(cc) = args.country.clone() else {
                anyhow::bail!("cloud region needs --country <代码>，例如 --country hk");
            };
            let mut acc = require_account()?;
            acc.country_code = cc;
            cloud::save_account(&acc)?;
            println!("✅ 区域已设为 {}", acc.country_code);
            println!("   云传输中转 {}", cloudshare::bridge_host(&acc.country_code));
            Ok(())
        }
        "transfers" => cmd_cloud_transfers(&args).await,
        "recv" => cmd_cloud_recv(&args).await,
        other => {
            anyhow::bail!(
                "unknown cloud subcommand: {other} \
                 (status|login|register|presence|transfers|recv|devices|events|logout)"
            )
        }
    }
}

/// `pcsuite cloud transfers` — what the relay is holding for this PC.
///
/// This is the first call worth making after signing in: it exercises the host
/// choice, all nine auth headers and the signature in one round trip, so a
/// `code: 0` here means the rest of the cloud API is reachable.
async fn cmd_cloud_transfers(args: &Args) -> Result<()> {
    let cs = cloudshare::CloudShare::new(cloud_account_for(args)?)?;
    println!("中转服务器  {}", cs.host());
    println!("本机 deviceId {}", cs.device_id());

    let list = cs
        .records(&[cloudshare::STATUS_PENDING, cloudshare::STATUS_CANCELLED])
        .await?;
    if list.is_empty() {
        println!("\n(中转服务器上没有等待接收的文件)");
        println!("提示: 在手机上对本机发一次文件 — 设备条目要带「云传输」角标。");
        return Ok(());
    }
    for r in &list {
        let expired = if r.is_expired() { "  ⚠️ 已过期" } else { "" };
        let sender = if r.sender.is_empty() { "-" } else { &r.sender };
        println!(
            "\n📦 taskId {}{expired}\n   来自 {sender}   {} 个文件   {}\n   首个文件 {}",
            r.task_id,
            r.total_count,
            human_size(r.total_size),
            r.first_file_name
        );
    }
    println!("\n下一步: pcsuite cloud recv   (下载全部未过期的传输)");
    Ok(())
}

/// `pcsuite cloud recv` — download everything waiting, then acknowledge it.
///
/// With `--seconds N` it keeps checking every N seconds instead of running once.
/// Polling is our own addition: the official client only ever checks when the
/// user opens its transfer-history page, or when its push daemon pokes it.
async fn cmd_cloud_recv(args: &Args) -> Result<()> {
    let out_dir = args.out.clone().unwrap_or_else(default_download_dir);
    std::fs::create_dir_all(&out_dir).with_context(|| format!("mkdir {out_dir}"))?;

    let cs = cloudshare::CloudShare::new(cloud_account_for(args)?)?;
    println!("中转服务器  {}", cs.host());
    println!("保存到      {out_dir}");

    let report = |ev: cloudshare::CloudEvent| match ev {
        cloudshare::CloudEvent::Started { task_id, files } => {
            println!("\n📦 开始接收 taskId {task_id} — {} 个文件", files.len());
        }
        cloudshare::CloudEvent::FileDone { name, bytes, .. } => {
            println!("   ✅ {name}  {}", human_size(bytes));
        }
        cloudshare::CloudEvent::Done { task_id, files, .. } => {
            println!("📥 taskId {task_id} 完成, 共 {} 个文件", files.len());
        }
        cloudshare::CloudEvent::Failed { task_id, error } => {
            println!("❌ taskId {task_id} 失败: {error}");
        }
    };

    if let Some(task_id) = args.task.clone() {
        let n = cs.receive_task(&task_id, &out_dir, &report).await?;
        println!("\n共 {n} 个文件");
        return Ok(());
    }

    let Some(interval) = args.seconds else {
        let n = cs.receive_pending(&out_dir, &report).await?;
        if n == 0 {
            println!("\n(没有等待接收的文件)");
        }
        return Ok(());
    };

    let interval = Duration::from_secs_f64(interval.max(1.0));
    println!("每 {:.0}s 检查一次   Ctrl-C 退出", interval.as_secs_f64());
    loop {
        if let Err(e) = cs.receive_pending(&out_dir, &report).await {
            println!("⚠️  查询失败: {e:#}");
        }
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = tokio::time::sleep(interval) => {}
        }
    }
    Ok(())
}

/// The signed-in account, with `--country` applied for this run only.
///
/// The region is not derivable from the credentials, and picking the wrong one
/// makes every cloud-transfer call fail against a relay that has never heard of
/// the account — so it is worth being able to try one without rewriting the
/// stored file (`cloud region --country <代码>` does that once and for all).
fn cloud_account_for(args: &Args) -> Result<cloud::Account> {
    let mut acc = require_account()?;
    if let Some(cc) = args.country.clone() {
        acc.country_code = cc;
    }
    Ok(acc)
}

/// Where received files go when `--out` is not given: `~/Downloads` if it
/// exists, else the working directory.
fn default_download_dir() -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    let dl = format!("{home}/Downloads");
    if !home.is_empty() && std::path::Path::new(&dl).is_dir() {
        dl
    } else {
        ".".to_string()
    }
}


/// `pcsuite cloud presence` — hold a 10191 ConnectFlow connection to the phone so
/// it lists this PC as discoverable ("可连"), reconnecting on drop. This is the
/// discovery mechanism the official Windows service (`vivoesService`) uses;
/// vpush / cloud heartbeat / SSDP are all unnecessary. Runs until Ctrl+C.
async fn cmd_cloud_presence(args: &Args) -> Result<()> {
    // The LAN sign carries the openId the phone checks against its own account
    // (connbase rejects a mismatch with bytes:[28]). In account mode that openId
    // lives in the account, not the config identity — main() fed it into the
    // identity before dispatching here.
    let identity = config::default_identity();
    if config::is_pc_mac_placeholder(&identity.pc_mac) {
        anyhow::bail!(
            "no real businessId configured (pc_mac = {:?}). Run \
             `PCSUITE_PC_MAC=<12hex> pcsuite cloud register` first — the phone matches the held \
             connection to this PC by that id.",
            identity.pc_mac
        );
    }

    // Resolve phone IP + seed: explicit flags win, else the connection center's
    // device list (which also publishes the phone's connectType=2 seed).
    let (phone_ip, seed) = if args.remote {
        // remote path needs no seed; still needs a phone IP.
        let ip = resolve_phone_ip(args).await?;
        (ip, None)
    } else {
        match (args.phone.clone(), args.seed.clone()) {
            (Some(ip), Some(s)) => (ip, Some(s)),
            _ => resolve_phone_and_seed(args).await?,
        }
    };

    // How to hold, and how to answer the phone's 「连接」 tap. Two things were measured
    // on a real phone and shape these modes:
    //   * the phone keeps ONE 10191 connection per PC — opening a second one for the
    //     formal ConnectFlow closes the held one within ~12ms, taking the
    //     `bytes:[25]`/`[27]` answers with it;
    //   * announcing a connect while merely holding leaves a 「正在连接 …」 notification
    //     on the phone that never completes.
    // So the default reproduces the official service exactly: hold with the device_info
    // exchange alone, and turn that same connection into a formal connect when asked.
    //   official (default) — device_info-only hold, connect frame on ask
    //   hold-connect       — also announce a connect while holding (old behaviour)
    //   reuse              — announce while holding, then hand that token to the session
    //   register           — second 10191 connection (known to kill the hold)
    let ask_mode = std::env::var("PCSUITE_ASK_CONNECT").unwrap_or_else(|_| "official".into());
    println!("   (presence 模式: {ask_mode})");
    let mut cfg = PresenceConfig {
        phone_ip: phone_ip.clone(),
        identity,
        stored_seed: seed,
        remote: args.remote,
        connect_frame_on_hold: ask_mode != "official",
        reregister_on_ask: matches!(ask_mode.as_str(), "official" | "hold-connect"),
    };
    println!(
        "🟢 presence: 保持 10191 连接到手机 {} (businessId={})，Ctrl+C 停止",
        phone_ip, cfg.identity.pc_mac
    );

    // When the phone taps 「连接」 it pushes bytes:[24] on the held connection.
    // `presence_once` answers it (`[25]`, then `[27]` with the outcome) and keeps the
    // connection open throughout — that connection *is* how the phone sees this PC, so
    // a worker just brings the 10380 control session up with the token from it (connect
    // only, no mirror) and holds the session object.
    let second_connection = ask_mode == "register";
    // Each request carries a one-shot sender for the outcome: `presence_once` keeps
    // the held connection open and reports it to the phone as `bytes:[27]`.
    type AskConnect = (String, tokio::sync::oneshot::Sender<ConnectAnswer>);
    let (req_tx, mut req_rx) = tokio::sync::mpsc::unbounded_channel::<AskConnect>();
    let conn_ip = phone_ip.clone();
    let worker_identity = cfg.identity.clone();
    let worker_seed = cfg.stored_seed.clone();
    let worker_remote = cfg.remote;
    tokio::spawn(async move {
        while let Some((token, answer_tx)) = req_rx.recv().await {
            let opened = if !second_connection {
                // The token comes from the held connection — either the one presence
                // registered (mode `reuse`) or the one it just re-registered in place
                // (mode `inplace`). Either way no new 10191 connection is opened, so the
                // link stays up to carry the answer.
                println!("📲 手机请求连接 → 用握手连接上的 token 开控制会话(不新开 10191)…");
                // Official parity: /version + /base-info before the WS.
                pcsuite_core::pre_ws_probe(&conn_ip, &token, &official_conn_id()).await;
                Session::connect(&conn_ip, &token).await.map(|s| (s, None))
            } else {
                println!(
                    "📲 手机请求连接 → 另开一条 10191 正式注册(已知会踢掉 presence, 仅对照用: connectType={})…",
                    if worker_remote { 1 } else { 2 }
                );
                match register(RegisterConfig {
                    reg_ip: conn_ip.clone(),
                    identity: worker_identity.clone(),
                    stored_seed: worker_seed.clone(),
                    remote: worker_remote,
                    token: None,
                    conn_id: Some(official_conn_id()),
                    presence: false,
                })
                .await
                {
                    Ok(reg) => {
                        let t = reg.token.clone();
                        Session::connect(&conn_ip, &t).await.map(|s| (s, Some(reg)))
                    }
                    Err(e) => Err(e),
                }
            };
            match opened {
                // Hold the session (and its registration) until the phone or the
                // link ends it, then let presence take the link back.
                Ok((mut session, _reg)) => {
                    println!(
                        "   ✅ 已连接 (10380 控制会话) → 在 presence 连接上回报 retCode=0;手机此时应翻成功能按钮。"
                    );
                    // Report *before* parking on the session: the phone gives up on the
                    // ask-connect in ~5s. The `ended` channel tells presence when to stop
                    // presenting this PC as connected.
                    let (ended_tx, ended_rx) = tokio::sync::oneshot::channel();
                    let _ = answer_tx.send(ConnectAnswer::ok_until(ended_rx));
                    // The phone's function buttons arrive here as
                    // `connectCenterMsg:{name,msgId,…}`; 「投屏」 is `openVivoScreen`.
                    // Start the mirror (authority source 2 = the connection center asked,
                    // like the official desktop) and answer with the same msgId, or the
                    // phone's button never settles.
                    let mut rx = session.control().subscribe();
                    // The mirror stream needs a consumer: this CLI has no window, so a
                    // task drains the frames (and reports) instead of letting the
                    // channel back up.
                    let mut screen: Option<tokio::task::JoinHandle<()>> = None;
                    let mut dead = session.dead_signal();
                    let reason = loop {
                        let cur = *dead.borrow();
                        if cur.is_some() {
                            break cur;
                        }
                        tokio::select! {
                            changed = dead.changed() => {
                                if changed.is_err() { break None; }
                            }
                            msg = rx.recv() => {
                                let Ok(msg) = msg else { continue };
                                let Some(req) = pcsuite_core::parse_connect_center(&msg) else {
                                    continue;
                                };
                                println!("   📲 手机请求: {} (msgId={})", req.name, req.msg_id);
                                match req.name.as_str() {
                                    "openVivoScreen" => {
                                        let params = ScreenParams::default();
                                        match session.enable_screen_from(params, 2).await {
                                            Ok(mut s) => {
                                                println!("   ✅ 投屏已开启(手机发起), 开始收帧…");
                                                screen = Some(tokio::spawn(async move {
                                                    let mut n: u64 = 0;
                                                    while s.next_frame().await.is_some() {
                                                        n += 1;
                                                        if n % 200 == 0 {
                                                            println!("   … 已收 {n} 帧");
                                                        }
                                                    }
                                                }));
                                                let _ = session
                                                    .reply_connect_center(&req.name, &req.msg_id, 0, "")
                                                    .await;
                                            }
                                            Err(e) => {
                                                println!("   投屏失败: {e:#}");
                                                let _ = session
                                                    .reply_connect_center(
                                                        &req.name,
                                                        &req.msg_id,
                                                        -1,
                                                        &format!("{e:#}"),
                                                    )
                                                    .await;
                                            }
                                        }
                                    }
                                    "closeVivoScreen" => {
                                        if let Some(h) = screen.take() {
                                            h.abort();   // drops the stream → ends it
                                        }
                                        println!("   ⏹  投屏已关闭(手机发起)");
                                        let _ = session
                                            .reply_connect_center(&req.name, &req.msg_id, 0, "")
                                            .await;
                                    }
                                    other => println!("   (未实现: {other})"),
                                }
                            }
                        }
                    };
                    if let Some(h) = screen.take() {
                        h.abort();
                    }
                    // Hand presence back: it drops the connection it upgraded for this
                    // session and re-holds a plain pre-connect, so the phone shows
                    // 「可连」 again instead of a connected PC with dead buttons.
                    let _ = ended_tx.send(());
                    println!("   会话结束({reason:?}) → presence 重新保活(手机回到「可连」)。");
                }
                Err(e) => {
                    println!("   控制会话失败: {e:#}");
                    let _ = answer_tx.send(ConnectAnswer::failed(format!("{e:#}")));
                }
            }
        }
    });

    // Reconnect loop with backoff; Ctrl+C exits. The phone is not always there — it gets
    // pocketed, leaves the Wi-Fi, comes back on another address — so every retry after the
    // first re-asks the connection center where it is now (its connectType=2 seed is
    // per-address, so a stale pair would also break the upgrade).
    let run = async {
        let mut backoff = Duration::from_secs(1);
        let mut refresh = false;
        let mut phone_name: Option<String> = None;
        loop {
            if refresh {
                match cloud::load_account()
                    .context("not signed in")
                    .and_then(cloud::ConnectCenter::new)
                {
                    Ok(cc) => match cc.phone_lan_target(phone_name.as_deref()).await {
                        Ok(t) => {
                            if t.ip != cfg.phone_ip {
                                println!("   设备列表新地址: {} → {}", cfg.phone_ip, t.ip);
                            }
                            phone_name = Some(t.name);
                            cfg.phone_ip = t.ip;
                            if !cfg.remote && args.seed.is_none() {
                                cfg.stored_seed = t.seed;
                            }
                        }
                        Err(e) => println!("   (设备列表刷新失败: {e:#})"),
                    },
                    Err(e) => println!("   (没有可用的连接中心凭据: {e:#})"),
                }
            }
            refresh = true;
            let req_tx = req_tx.clone();
            match presence_once(
                &cfg,
                || {
                    println!("   ✅ 握手被接受，正在保持连接 = 手机应显示「可连」(断/连 wifi 刷新)");
                },
                move |token: &str| {
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let _ = req_tx.send((token.to_string(), tx));
                    rx
                },
                None,   // `cloud presence` has no local connect of its own
            )
            .await
            {
                Ok(()) => {
                    println!("   连接被手机关闭，1s 后重连…");
                    backoff = Duration::from_secs(1);
                }
                Err(e) => {
                    eprintln!("   presence 断开: {e:#}；{}s 后重连…", backoff.as_secs());
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    };

    tokio::select! {
        _ = run => Ok(()),
        r = tokio::signal::ctrl_c() => {
            r.ok();
            println!("\n🔴 停止 presence — 连接已断，手机刷新后将变「未发现」");
            Ok(())
        }
    }
}

/// A connection id shaped like the official desktop's — `<4 hex>_<epoch ms>`, from
/// Electron `pre-connect-mode`: `${createRandomStr(4)}_${Date.now()}`. It goes into
/// the sign plaintext (`openId|connId|token`), so matching the shape removes one
/// more difference between our connect and the official one.
fn official_conn_id() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{:04x}_{}", now.subsec_nanos() as u16, now.as_millis())
}

/// The `a.b.c` /24 prefix of a dotted IPv4, for same-subnet matching.
fn subnet24(ip: &str) -> Option<String> {
    let mut it = ip.split('.');
    let (a, b, c) = (it.next()?, it.next()?, it.next()?);
    it.next()?; // require a 4th octet
    Some(format!("{a}.{b}.{c}"))
}

/// Pick the phone LAN IP reachable from this machine: prefer one sharing a /24
/// with a local address (the device list can carry stale addresses from other
/// networks — e.g. a `192.168.1.x` left over when we're now on `192.168.31.x`).
fn pick_reachable_ip(inets: &[String]) -> Option<String> {
    let locals = cloud::local_ipv4s();
    let local_subnets: Vec<String> = locals.iter().filter_map(|s| subnet24(s)).collect();
    inets
        .iter()
        .find(|ip| subnet24(ip).map(|s| local_subnets.contains(&s)).unwrap_or(false))
        .or_else(|| inets.first())
        .cloned()
}

/// Find the account's phone IP from the connection center device list.
async fn resolve_phone_ip(args: &Args) -> Result<String> {
    if let Some(ip) = args.phone.clone() {
        return Ok(ip);
    }
    let cc = cloud::ConnectCenter::new(require_account()?)?;
    let list = cc.device_list().await?;
    list.iter()
        .filter(|d| d.is_phone())
        .find_map(|d| pick_reachable_ip(&d.inets))
        .context("device list has no reachable phone; pass --phone <IP>")
}

/// Find the phone IP and its published connectType=2 seed from the device list.
async fn resolve_phone_and_seed(args: &Args) -> Result<(String, Option<String>)> {
    let cc = cloud::ConnectCenter::new(require_account()?)?;
    let list = cc.device_list().await?;
    let phone = list
        .iter()
        .find(|d| d.is_phone() && !d.inets.is_empty())
        .context("device list has no reachable phone; pass --phone <IP> [--seed <SEED>]")?;
    let ip = args
        .phone
        .clone()
        .or_else(|| pick_reachable_ip(&phone.inets))
        .context("no phone IP")?;
    // Seed: explicit flag, else the phone's published seed for its own IP, else
    // whatever the config holds for this IP.
    let seed = args.seed.clone().or_else(|| {
        phone
            .seeds
            .get(&ip)
            .or_else(|| phone.seeds.values().next())
            .cloned()
            .or_else(|| config::default_stored_seed(&ip))
    });
    Ok((ip, seed))
}

fn require_account() -> Result<cloud::Account> {
    cloud::load_account().context("未登录：先跑 `pcsuite cloud login --open-id … --token …`")
}

fn show_account_path() -> String {
    cloud::account_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<no HOME>".into())
}

async fn cmd_all(args: Args) -> Result<()> {
    // Background features (clipboard + verify + notify) default on; screen does NOT
    // auto-start — toggle it at runtime from the prompt (or pass --screen to start on).
    let any = args.feat_screen || args.feat_clipboard || args.feat_verify || args.feat_notify;
    let (start_screen, do_clip, do_verify, do_notify) = if any {
        (args.feat_screen, args.feat_clipboard, args.feat_verify, args.feat_notify)
    } else {
        (false, true, true, true)
    };
    let identity = config::default_identity();
    tracing::info!(
        screen = start_screen,
        clipboard = do_clip,
        verify = do_verify,
        notify = do_notify,
        "pcsuite all"
    );

    let t = resolve_transport(&args, "all").await?;
    if do_clip {
        if let Some(adb) = &t.usb_adb {
            setup_clipboard_forwards(adb).await;
        }
    }

    let mut session = Session::connect(&t.data_ip, &t.token).await?;

    if do_verify {
        session.enable_verify(|code, sign| {
            println!("★ SMS code: {code}  (from: {sign})");
            copy_to_clipboard(code);
        });
    }
    if do_notify {
        session.enable_notify(show_phone_notification);
    }
    if do_clip {
        let cfg = ClipboardConfig {
            data_ip: t.data_ip.clone(),
            pc_ip: t.pc_ip.clone(),
            bind_addr: t.bind_addr.clone(),
            token: t.token.clone(),
            open_id: identity.open_id.clone(),
            device_name: identity.device_name.clone(),
            connect_type: t.connect_type.clone(),
            vdfs_fetch_host: t.vdfs_fetch_host.clone(),
            vdfs_fetch_port: t.vdfs_fetch_port,
            recv_from_phone: true,
            send_to_phone: true,
        };
        session.enable_clipboard(cfg, Arc::new(MacClipboard)).await?;
    }

    let bg = format!(
        "{}{}{}",
        if do_clip { "clipboard " } else { "" },
        if do_verify { "verify-code " } else { "" },
        if do_notify { "notify" } else { "" }
    );
    let interactive = args.seconds.is_none() && std::io::stdin().is_terminal();
    let result = run_session(&mut session, &args, start_screen, bg.trim(), interactive).await;

    drop(session); // aborts all feature tasks
    cleanup_transport(&t, do_clip).await;
    result
}

/// Runtime control of the screen feature over the live unified session: a handle
/// whose presence means mirroring is on (dropping/aborting it stops mirroring).
#[derive(Default)]
struct ScreenToggle {
    task: Option<tokio::task::JoinHandle<()>>,
    frames: Arc<std::sync::atomic::AtomicU64>,
}

impl ScreenToggle {
    fn is_on(&self) -> bool {
        self.task.is_some()
    }

    async fn on(&mut self, session: &mut Session, args: &Args) {
        use std::sync::atomic::{AtomicU64, Ordering};
        if self.task.is_some() {
            println!("· screen already on");
            return;
        }
        let mut stream = match session.enable_screen(ScreenParams::default()).await {
            Ok(s) => s,
            Err(e) => {
                println!("✗ screen failed: {e}");
                return;
            }
        };
        let frames = Arc::new(AtomicU64::new(0));
        let fc = frames.clone();
        let out_path = args.out.clone();
        let task = tokio::spawn(async move {
            let mut out = out_path.and_then(|p| std::fs::File::create(p).ok());
            while let Some(frame) = stream.next_frame().await {
                let n = fc.fetch_add(1, Ordering::Relaxed) + 1;
                if let Some(f) = out.as_mut() {
                    use std::io::Write;
                    let _ = f.write_all(&frame);
                }
                if n % 120 == 0 {
                    tracing::info!(frames = n, "…streaming");
                }
            }
        });
        self.frames = frames;
        self.task = Some(task);
        let note = args.out.as_deref().map(|p| format!(" → {p}")).unwrap_or_default();
        println!("▶ screen ON{note}");
    }

    fn off(&mut self) {
        use std::sync::atomic::Ordering;
        match self.task.take() {
            Some(t) => {
                t.abort();
                println!("⏹ screen OFF ({} frames)", self.frames.load(Ordering::Relaxed));
            }
            None => println!("· screen already off"),
        }
    }
}

/// Drive the live session: start `start_screen`, then either block (non-interactive)
/// or run a tiny prompt to toggle screen on demand (interactive TTY, no --seconds).
async fn run_session(
    session: &mut Session,
    args: &Args,
    start_screen: bool,
    bg: &str,
    interactive: bool,
) -> Result<()> {
    let mut screen = ScreenToggle::default();
    if start_screen {
        screen.on(session, args).await;
    }

    if !interactive {
        println!("🚀 unified session running (background: {bg}) — Ctrl-C to stop.");
        let seconds = args.seconds.unwrap_or(0.0);
        if seconds > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
        if screen.is_on() {
            screen.off();
        }
        return Ok(());
    }

    println!("🚀 unified session running (background: {bg}).");
    print_repl_help();

    // Read stdin lines on a blocking thread; deliver them to the async loop.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(8);
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::stdin().lock().lines() {
            match line {
                Ok(l) => {
                    if tx.blocking_send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    loop {
        tokio::select! {
            maybe = rx.recv() => {
                let Some(line) = maybe else { break }; // stdin closed (EOF / Ctrl-D)
                match line.trim() {
                    "" => {}
                    "screen on" | "s on" | "on" => screen.on(session, args).await,
                    "screen off" | "s off" | "off" => screen.off(),
                    "status" | "st" => println!(
                        "─ background: {bg} | screen: {}",
                        if screen.is_on() {
                            format!("ON ({} frames)", screen.frames.load(std::sync::atomic::Ordering::Relaxed))
                        } else {
                            "off".to_string()
                        }
                    ),
                    "help" | "h" | "?" => print_repl_help(),
                    "quit" | "exit" | "q" => break,
                    other => println!("? unknown: {other:?}  (screen on | screen off | status | quit)"),
                }
            }
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    if screen.is_on() {
        screen.off();
    }
    Ok(())
}

fn print_repl_help() {
    println!("  commands: screen on | screen off | status | help | quit   (clipboard/verify/notify run in the background)");
}
