//! Signs and checks the update packages of a release (see docs/RELEASE.md, "Update signing").
//! Run from the repository root with `cargo run --manifest-path tools/update-sign/Cargo.toml --`
//! (or build it once and run the binary):
//!
//!   update-sign keygen <private-key-file>
//!       Writes a new private key (64 hex digits, readable by you only) and prints the public key
//!       to put in src/gui/update_key.hex.
//!   UPDATE_SIGNING_KEY=<64 hex digits> update-sign sign <file>...
//!       Writes <file>.sig next to each file.
//!   update-sign verify <public-key-hex> <file>...
//!       Checks each file against its .sig.

use ed25519_dalek::{Signer, SigningKey};
use std::io::Read;
use std::path::Path;
use std::process::ExitCode;

#[allow(dead_code)]
#[path = "../../../src/update_sig.rs"]
mod update_sig;

fn file_name(p: &Path) -> Result<&str, String> {
    p.file_name().and_then(|n| n.to_str()).ok_or_else(|| format!("{}: no file name", p.display()))
}

fn keygen(out: &Path) -> Result<(), String> {
    if out.exists() {
        return Err(format!("{} exists; not overwriting it", out.display()));
    }
    let mut seed = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut seed))
        .map_err(|e| format!("reading /dev/urandom: {e}"))?;
    let key = SigningKey::from_bytes(&seed);
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(out)
            .map_err(|e| format!("{}: {e}", out.display()))?;
        writeln!(f, "{}", hex::encode(seed)).map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    std::fs::write(out, format!("{}\n", hex::encode(seed))).map_err(|e| e.to_string())?;
    println!("private key written to {}", out.display());
    println!("public key (src/gui/update_key.hex): {}", hex::encode(key.verifying_key().to_bytes()));
    Ok(())
}

fn sign(files: &[String]) -> Result<(), String> {
    let seed = std::env::var("UPDATE_SIGNING_KEY").map_err(|_| "UPDATE_SIGNING_KEY is not set".to_string())?;
    let seed = update_sig::decode_hex::<32>(&seed).ok_or("UPDATE_SIGNING_KEY is not 64 hex digits")?;
    let key = SigningKey::from_bytes(&seed);
    for f in files {
        let path = Path::new(f);
        let data = std::fs::read(path).map_err(|e| format!("{f}: {e}"))?;
        let sig = key.sign(&update_sig::message(file_name(path)?, &data));
        let out = format!("{f}.sig");
        std::fs::write(&out, format!("{}\n", hex::encode(sig.to_bytes()))).map_err(|e| format!("{out}: {e}"))?;
        println!("signed {f}");
    }
    Ok(())
}

fn verify(public: &str, files: &[String]) -> Result<(), String> {
    for f in files {
        let path = Path::new(f);
        let data = std::fs::read(path).map_err(|e| format!("{f}: {e}"))?;
        let sig = std::fs::read_to_string(format!("{f}.sig")).map_err(|e| format!("{f}.sig: {e}"))?;
        update_sig::verify(public, file_name(path)?, &data, &sig).map_err(|e| format!("{f}: {e}"))?;
        println!("ok {f}");
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.as_slice() {
        [c, out] if c == "keygen" => keygen(Path::new(out)),
        [c, files @ ..] if c == "sign" && !files.is_empty() => sign(files),
        [c, public, files @ ..] if c == "verify" && !files.is_empty() => verify(public, files),
        _ => Err("usage: update-sign keygen <file> | sign <file>... | verify <public-key-hex> <file>...".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
