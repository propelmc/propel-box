//! Host files a recipe brings, hashed in place and uploaded as blobs (`docs/api-v1.md` "Blobs").
//!
//! Each input is hashed where it is (never copied), and uploaded only when the runtime lacks it
//! (`HEAD /v1/blobs/sha256:{hex}` first, then `POST /v1/blobs` with `Propel-Sha256`). The request
//! then names each by digest in its `inputs` ([`crate::api::UploadedInputs`]), under the recipe's
//! array index, exactly as the engine's own client does: the runtime never reads a host path.
//!
//! **A prune's grace** (`snapshots.prune_grace`): a blob no snapshot uses yet is kept by a sweep
//! only for a while after its last upload or check. Uploads may take long, so once any went, every
//! input is checked again (and one swept meanwhile uploaded again), as the engine's client does:
//! each one's grace then starts just before the build. A build that still finds one gone is
//! uploaded for and sent again once (`commands::run`).

use crate::api::{UploadedFile, UploadedInputs};
use crate::client::Client;
use crate::error::{Error, Result};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Where an input goes in [`UploadedInputs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Slot {
    Plugin(u32),
    Mod(u32),
    File(u32),
    World,
    ServerJar,
    ForwardingSecret,
}

/// One host file to upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Input {
    pub slot: Slot,
    pub path: PathBuf,
    /// A plugin's jar name (its name in `plugins/`), else what it is, for messages.
    pub name: String,
    pub sha256: String,
    pub bytes: u64,
}

/// The sha256 (bare hex) and length of `path`.
pub fn sha256_file(path: &Path) -> Result<(String, u64)> {
    let mut f = std::fs::File::open(path).map_err(|e| Error::io(path.display(), &e))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut n = 0u64;
    loop {
        let k = f.read(&mut buf).map_err(|e| Error::io(path.display(), &e))?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        n += k as u64;
    }
    Ok((hex::encode(h.finalize()), n))
}

/// An [`Input`] for `path`, hashed.
pub fn input(slot: Slot, path: &Path, name: &str) -> Result<Input> {
    let (sha256, bytes) = sha256_file(path)?;
    Ok(Input {
        slot,
        path: path.to_path_buf(),
        name: name.to_owned(),
        sha256,
        bytes,
    })
}

/// What the request names: each input's digest under its slot.
pub fn uploaded(inputs: &[Input]) -> UploadedInputs {
    let mut out = UploadedInputs::default();
    for i in inputs {
        let file = || UploadedFile {
            name: i.name.clone(),
            sha256: i.sha256.clone(),
        };
        match i.slot {
            Slot::Plugin(k) => out.plugins.entry(k).or_default().push(file()),
            Slot::Mod(k) => out.mods.entry(k).or_default().push(file()),
            Slot::File(k) => {
                out.files.insert(k, i.sha256.clone());
            }
            Slot::World => out.world = Some(i.sha256.clone()),
            Slot::ServerJar => out.server_jar = Some(i.sha256.clone()),
            Slot::ForwardingSecret => out.forwarding_secret = Some(i.sha256.clone()),
        }
    }
    out
}

/// Uploads each input the runtime lacks (each digest once), then, if any went, checks them all
/// again (module doc); returns how many bytes went.
pub fn upload(client: &Client<'_>, inputs: &[Input], progress: &mut dyn FnMut(&Input)) -> Result<u64> {
    let mut sent = upload_missing(client, inputs, progress)?;
    if sent > 0 {
        sent += upload_missing(client, inputs, progress)?;
    }
    Ok(sent)
}

/// One pass of [`upload`]: each digest checked once, uploaded when missing.
fn upload_missing(client: &Client<'_>, inputs: &[Input], progress: &mut dyn FnMut(&Input)) -> Result<u64> {
    let mut seen = Vec::new();
    let mut sent = 0;
    for i in inputs {
        if seen.contains(&&i.sha256) {
            continue;
        }
        seen.push(&i.sha256);
        if client.has_blob(&i.sha256)? {
            continue;
        }
        progress(i);
        // Hashed again as it is sent: a file that changed since is refused by the runtime.
        client.put_blob(&i.sha256, &i.path, i.bytes)?;
        sent += i.bytes;
    }
    Ok(sent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{Reply, TestEnv};

    #[test]
    fn hashes_and_names_inputs() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.jar");
        std::fs::write(&a, b"abc").unwrap();
        let i = input(Slot::Plugin(0), &a, "a.jar").unwrap();
        assert_eq!(
            i.sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(i.bytes, 3);
        assert!(sha256_file(&d.path().join("none")).is_err());
        let all = [
            i.clone(),
            Input {
                slot: Slot::Plugin(0),
                name: "b.jar".into(),
                ..i.clone()
            },
            Input {
                slot: Slot::Mod(1),
                ..i.clone()
            },
            Input {
                slot: Slot::File(2),
                ..i.clone()
            },
            Input {
                slot: Slot::World,
                ..i.clone()
            },
            Input {
                slot: Slot::ServerJar,
                ..i.clone()
            },
            Input {
                slot: Slot::ForwardingSecret,
                ..i.clone()
            },
        ];
        let u = serde_json::to_value(uploaded(&all)).unwrap();
        assert_eq!(u["plugins"]["0"][1]["name"], "b.jar");
        assert_eq!(u["mods"]["1"][0]["sha256"], i.sha256);
        assert_eq!(u["files"]["2"], i.sha256);
        assert_eq!(u["world"], i.sha256);
        assert_eq!(u["server_jar"], i.sha256);
        assert_eq!(u["forwarding_secret"], i.sha256);
    }

    #[test]
    fn uploads_only_what_is_missing() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.jar");
        std::fs::write(&a, b"abc").unwrap();
        let i = input(Slot::Plugin(0), &a, "a.jar").unwrap();
        let twice = [
            i.clone(),
            Input {
                slot: Slot::File(0),
                ..i.clone()
            },
        ];
        let mut shown = 0;
        assert_eq!(upload(&c, &twice, &mut |_| shown += 1).unwrap(), 3);
        assert_eq!(shown, 1);
        assert_eq!(upload(&c, &twice, &mut |_| shown += 1).unwrap(), 0);
        assert_eq!(t.engine.blob_posts(), 1);
        assert_eq!(
            t.engine.seen_of("HEAD /v1/blobs").len(),
            3,
            "checked, uploaded, checked again; then once, as nothing went"
        );
    }

    #[test]
    fn one_swept_between_the_upload_and_the_check_goes_again() {
        let t = TestEnv::new();
        let ctx = t.ctx();
        let c = Client::open(&ctx, &mut |_| {}).unwrap();
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.jar");
        std::fs::write(&a, b"abc").unwrap();
        let i = input(Slot::Plugin(0), &a, "a.jar").unwrap();
        // The first check finds it missing; after the upload a prune takes it before the second.
        t.engine.script_once("HEAD /v1/blobs", Reply::pass());
        t.engine.script_once("HEAD /v1/blobs", Reply::raw(404, ""));
        assert_eq!(upload(&c, &[i], &mut |_| {}).unwrap(), 6);
        assert_eq!(t.engine.blob_posts(), 2);
    }
}
