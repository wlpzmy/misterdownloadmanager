//! Resolve a public/private t.me message link into a Telegram manifest without printing secrets.
//!
//! ```text
//! cargo run -p mdm-telegram --features proxy --example tgdl_resolve -- \
//!   --credential bot.json --link https://t.me/channel/123 --out file.tgmanifest.json \
//!   [--proxy socks5://127.0.0.1:17890]
//! ```
//!
//! Prints only presence and lengths of the document locator, never its values.

use mdm_telegram::{Manifest, StoredCredential, TelegramLink, resolve_link};

fn arg(args: &[String], name: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let credential_path = arg(&args, "--credential").expect("--credential FILE");
    let link = arg(&args, "--link").expect("--link URL");
    let out = arg(&args, "--out").expect("--out FILE");
    let proxy_url = arg(&args, "--proxy");

    let text = std::fs::read_to_string(&credential_path).expect("read credential");
    let credential = StoredCredential::from_json(&text).expect("valid credential");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    match rt.block_on(resolve_link(&credential, proxy_url, &link)) {
        Ok(resolved) => {
            let canonical = TelegramLink::parse(&link).expect("valid link").canonical_url();
            let json = resolved.manifest.to_json_pretty().expect("manifest json");
            std::fs::write(&out, json).expect("write manifest");
            let p = &resolved.manifest.parts[0];
            let hash_abs = p.access_hash.to_string();
            let digits = hash_abs.trim_start_matches('-').len();
            println!(
                "{{\"ok\":true,\"link\":\"{}\",\"mime_type\":\"{}\",\"size\":{},\"dc_id\":{},\"document_id_present\":{},\"document_id_digits\":{},\"access_hash_present\":{},\"access_hash_digits\":{},\"file_reference_present\":{},\"file_reference_bytes\":{},\"part_count\":{},\"name_length\":{},\"manifest\":\"{}\",\"sha256_supplied\":{}}}",
                canonical,
                resolved.mime_type.replace('"', "'"),
                resolved.size,
                resolved.dc_id,
                p.document_id != 0,
                p.document_id.to_string().trim_start_matches('-').len(),
                p.access_hash != 0,
                digits,
                !p.file_reference_hex.is_empty(),
                p.file_reference_hex.len() / 2,
                resolved.manifest.parts.len(),
                resolved.manifest.name.chars().count(),
                out.replace('\\', "\\\\").replace('"', "\\\""),
                !resolved.manifest.sha256.is_empty(),
            );
        }
        Err(err) => {
            println!("{{\"ok\":false,\"error\":\"{}\"}}", err.to_string().replace('"', "'").replace('\n', " "));
            std::process::exit(1);
        }
    }
    let _ = Manifest::from_file(std::path::Path::new(&out));
}
