//! Small acceptance / smoke-test runner for `mdm-telegram`.
//!
//! ```text
//! cargo run -p mdm-telegram --features proxy --example tgdl_fetch -- \
//!   --credential bot.json --manifest file.tgmanifest.json --output out.bin \
//!   --connections 8 --proxy socks5://127.0.0.1:17890
//! ```
//!
//! It reads both files locally, never prints the credential, and stops with Paused after
//! `--pause-after-secs` so a second run with the same arguments can show Resume.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use mdm_telegram::{Config, Handle, Phase, StoredCredential};

fn arg(args: &[String], name: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == name)
        .map(|w| w[1].clone())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let credential_path = arg(&args, "--credential").expect("--credential FILE");
    let manifest_path = arg(&args, "--manifest").expect("--manifest FILE");
    let output = PathBuf::from(arg(&args, "--output").expect("--output FILE"));
    let connections: usize = arg(&args, "--connections")
        .map(|v| v.parse().expect("--connections N"))
        .unwrap_or(8);
    let proxy_url = arg(&args, "--proxy");
    let speed_limit = arg(&args, "--speed-limit").map(|v| v.parse().expect("--speed-limit BYTES"));
    let pause_after = arg(&args, "--pause-after-secs").map(|v| v.parse::<u64>().expect("seconds"));

    let credential_text = std::fs::read_to_string(&credential_path).expect("read credential");
    let credential = StoredCredential::from_json(&credential_text).expect("valid credential");
    let manifest = mdm_telegram::Manifest::from_file(std::path::Path::new(&manifest_path))
        .expect("valid manifest");
    let part_path = PathBuf::from(format!("{}.mdm.part", output.display()));
    let state_path = PathBuf::from(format!("{}.mdm.json", output.display()));
    let config = Config {
        credential,
        manifest,
        output,
        part_path,
        state_path,
        connections,
        proxy_url,
        speed_limit,
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let handle: Handle = Handle::start(config, rt.handle().clone()).expect("start download");
    let started = Instant::now();
    let mut paused = false;
    let stats = loop {
        let stats = handle.stats();
        match stats.phase {
            Phase::Done | Phase::Failed => break stats,
            Phase::Paused => break stats,
            _ => {}
        }
        if let Some(secs) = pause_after
            && !paused
            && started.elapsed() >= Duration::from_secs(secs)
        {
            paused = true;
            handle.cancel();
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let elapsed = started.elapsed().as_secs_f64();
    let mib = stats.downloaded as f64 / 1_048_576.0;
    let rate = if elapsed > 0.0 { mib / elapsed } else { 0.0 };
    let mut active = 0usize;
    let mut finished = 0usize;
    for c in &stats.connections {
        match c.state {
            mdm_telegram::ConnState::Finished => finished += 1,
            _ => active += 1,
        }
    }
    println!(
        "{{\"phase\":\"{:?}\",\"downloaded\":{},\"total\":{},\"chunks_done\":{},\"chunks_total\":{},\"resumed_chunks\":{},\"flood_waits\":{},\"flood_seconds\":{},\"retries\":{},\"elapsed_secs\":{:.3},\"mib_s\":{:.4},\"connections\":{},\"connections_finished\":{},\"error\":{}}}",
        stats.phase,
        stats.downloaded,
        stats.total,
        stats.chunks_done,
        stats.chunks_total,
        stats.resumed_chunks,
        stats.flood_waits,
        stats.flood_seconds,
        stats.retries,
        elapsed,
        rate,
        active,
        finished,
        match &stats.error {
            Some(e) => format!("\"{}\"", e.replace('"', "'")),
            None => "null".to_owned(),
        }
    );
    if matches!(stats.phase, Phase::Failed) {
        std::process::exit(1);
    }
}
