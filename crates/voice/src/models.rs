//! Model files: names, download source and checksums, and the first-run download.
//!
//! Two files are needed: the Whisper model chosen in settings (`base.en` or `small.en`) and the
//! small Silero voice-activity model that keeps noise from being transcribed.
//!
//! Models live in `<data dir>/models/` (`wikihelp_core::paths::MODELS_DIR`): the workspace
//! `data/models/` in development, the app data folder when installed. The app passes that
//! folder in; nothing here picks a machine path. Model files are never committed (`*.bin` is
//! gitignored).

use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncWriteExt, BufWriter};
use wikihelp_core::{Error, Result, WhisperModel};

/// Service name used in `Error::Api` for download failures.
const SERVICE: &str = "Hugging Face";

/// A downloadable model file, pinned to a Hugging Face repository commit so the checksum
/// always matches what is served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelFile {
    /// File name in the models folder, e.g. `ggml-base.en.bin`.
    pub file_name: &'static str,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 of the file, as published by Hugging Face (Git LFS object id).
    pub sha256: &'static str,
    repo: &'static str,
    revision: &'static str,
}

const WHISPER_REPO: &str = "ggerganov/whisper.cpp";
const WHISPER_REVISION: &str = "5359861c739e955e79d9a303bcbc70fb988958b1";

impl ModelFile {
    /// The Whisper model for a settings choice.
    pub fn for_model(model: WhisperModel) -> Self {
        match model {
            WhisperModel::BaseEn => Self {
                file_name: "ggml-base.en.bin",
                size: 147_964_211,
                sha256: "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002",
                repo: WHISPER_REPO,
                revision: WHISPER_REVISION,
            },
            WhisperModel::SmallEn => Self {
                file_name: "ggml-small.en.bin",
                size: 487_614_201,
                sha256: "c6138d6d58ecc8322097e0f987c32f1be8bb0a18532a3f88f734d1bbf9c41e5d",
                repo: WHISPER_REPO,
                revision: WHISPER_REVISION,
            },
        }
    }

    /// Silero voice-activity detection model (v6.2.0, 885 KB) for whisper.cpp.
    pub const VAD: Self = Self {
        file_name: "ggml-silero-v6.2.0.bin",
        size: 885_098,
        sha256: "2aa269b785eeb53a82983a20501ddf7c1d9c48e33ab63a41391ac6c9f7fb6987",
        repo: "ggml-org/whisper-vad",
        revision: "9ffd54a1e1ee413ddf265af9913beaf518d1639b",
    };

    pub fn url(&self) -> String {
        format!(
            "https://huggingface.co/{}/resolve/{}/{}",
            self.repo, self.revision, self.file_name
        )
    }

    /// Where the model lives inside `models_dir`.
    pub fn path(&self, models_dir: &Path) -> PathBuf {
        models_dir.join(self.file_name)
    }

    /// `true` if the file is present with the expected size. (The checksum is verified when
    /// downloading, not on every start: hashing 500 MB takes a second or two.)
    pub fn is_present(&self, models_dir: &Path) -> bool {
        std::fs::metadata(self.path(models_dir)).is_ok_and(|m| m.len() == self.size)
    }
}

/// `true` when everything [`download_model`] would fetch for `model` is already there.
pub fn is_downloaded(models_dir: &Path, model: WhisperModel) -> bool {
    ModelFile::for_model(model).is_present(models_dir) && ModelFile::VAD.is_present(models_dir)
}

/// First-run download: fetches the Whisper model for `model` and the VAD model into
/// `models_dir`, skipping files already there. Returns the Whisper model's path.
///
/// Each file is written to `<name>.part`, checked against the published size and SHA-256, then
/// renamed into place, so a half-finished or corrupt download is never loaded. `progress` gets
/// `(bytes so far, total bytes)` over all missing files after each chunk. Dropping the future
/// cancels the download.
///
/// Errors: `Error::Offline` if Hugging Face cannot be reached, `Error::Api` for an HTTP error
/// status, `Error::Other` for a size or checksum mismatch, `Error::Io` for disk errors.
pub async fn download_model(
    models_dir: &Path,
    model: WhisperModel,
    mut progress: impl FnMut(u64, u64) + Send,
) -> Result<PathBuf> {
    let whisper = ModelFile::for_model(model);
    let missing: Vec<ModelFile> = [ModelFile::VAD, whisper]
        .into_iter()
        .filter(|f| !f.is_present(models_dir))
        .collect();
    let total: u64 = missing.iter().map(|f| f.size).sum();
    let mut before = 0;
    for file in missing {
        tokio::fs::create_dir_all(models_dir).await?;
        let dest = file.path(models_dir);
        download_file(&file.url(), &dest, file.size, file.sha256, |done, _| {
            progress(before + done, total)
        })
        .await?;
        before += file.size;
    }
    Ok(whisper.path(models_dir))
}

/// Fetches `url` (Hugging Face) into `dest` through `dest.part`, verifying `size` and `sha256`.
/// Needs a tokio runtime (file writes go through `tokio::fs`).
pub(crate) async fn download_file(
    url: &str,
    dest: &Path,
    size: u64,
    sha256: &str,
    progress: impl FnMut(u64, u64) + Send,
) -> Result<()> {
    download_file_from(SERVICE, url, dest, size, sha256, progress).await
}

/// [`download_file`] from another host; `service` names it in `Error::Api`.
pub(crate) async fn download_file_from(
    service: &'static str,
    url: &str,
    dest: &Path,
    size: u64,
    sha256: &str,
    mut progress: impl FnMut(u64, u64) + Send,
) -> Result<()> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("WikiHelp/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(60))
        // Models come only over HTTPS (redirects included); the unit tests serve plain HTTP on
        // localhost.
        .https_only(!cfg!(test))
        .build()
        .map_err(|e| Error::Other(format!("HTTP client: {e}")))?;
    let mut response = client.get(url).send().await.map_err(net_err)?;
    let status = response.status();
    if !status.is_success() {
        return Err(Error::Api {
            service,
            status: status.as_u16(),
            message: format!("downloading {url}"),
        });
    }
    if let Some(len) = response.content_length()
        && len != size
    {
        return Err(Error::Other(format!(
            "{url}: server sent {len} bytes, expected {size}"
        )));
    }

    let part = dest.with_extension("bin.part");
    let result = async {
        let mut out = BufWriter::new(tokio::fs::File::create(&part).await?);
        let mut hasher = Sha256::new();
        let mut done = 0u64;
        while let Some(chunk) = response.chunk().await.map_err(net_err)? {
            done += chunk.len() as u64;
            if done > size {
                return Err(Error::Other(format!("{url}: more data than expected")));
            }
            hasher.update(&chunk);
            out.write_all(&chunk).await?;
            progress(done, size);
        }
        out.flush().await?;
        // Wait for the last write and close the file: Windows can't rename an open file.
        drop(out.into_inner().into_std().await);
        if done != size {
            return Err(Error::Other(format!(
                "{url}: download ended at {done} of {size} bytes"
            )));
        }
        let digest = hex(&hasher.finalize());
        if digest != sha256 {
            return Err(Error::Other(format!(
                "{url}: checksum mismatch (got {digest}, expected {sha256})"
            )));
        }
        tokio::fs::rename(&part, dest).await?;
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&part).await;
    }
    result
}

fn net_err(e: reqwest::Error) -> Error {
    if e.is_connect() || e.is_timeout() || e.is_request() || e.is_body() {
        Error::Offline(e.to_string())
    } else {
        Error::Other(e.to_string())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    /// Serves `body` once over plain HTTP on localhost with the given status line.
    fn serve_once(status: &'static str, body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 2 {
                line.clear();
            }
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(&body).unwrap();
        });
        format!("http://{addr}/ggml-test.bin")
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("voice-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sha(data: &[u8]) -> String {
        hex(&Sha256::digest(data))
    }

    #[test]
    fn model_files_are_pinned() {
        for model in [WhisperModel::BaseEn, WhisperModel::SmallEn] {
            let f = ModelFile::for_model(model);
            assert_eq!(f.file_name, format!("ggml-{}.bin", model.name()));
            assert!(f.url().contains(WHISPER_REVISION) && f.url().ends_with(f.file_name));
        }
        for f in [
            ModelFile::for_model(WhisperModel::BaseEn),
            ModelFile::for_model(WhisperModel::SmallEn),
            ModelFile::VAD,
        ] {
            assert!(
                f.url().starts_with("https://huggingface.co/"),
                "{}",
                f.url()
            );
            assert_eq!(f.sha256.len(), 64);
            assert_eq!(f.revision.len(), 40);
            assert_eq!(
                f.path(Path::new("models")),
                Path::new("models").join(f.file_name)
            );
        }
        assert!(!is_downloaded(
            Path::new("no/such/dir"),
            WhisperModel::BaseEn
        ));
    }

    #[tokio::test]
    async fn download_verifies_and_renames() {
        let body: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let url = serve_once("200 OK", body.clone());
        let dir = temp_dir("dl-ok");
        let dest = dir.join("ggml-test.bin");
        let mut last = (0, 0);
        download_file(&url, &dest, body.len() as u64, &sha(&body), |d, t| {
            last = (d, t)
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        assert_eq!(last, (body.len() as u64, body.len() as u64));
        assert!(!dest.with_extension("bin.part").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn checksum_mismatch_leaves_nothing() {
        let body = vec![7u8; 4096];
        let url = serve_once("200 OK", body.clone());
        let dir = temp_dir("dl-bad");
        let dest = dir.join("ggml-test.bin");
        let err = download_file(&url, &dest, 4096, &sha(b"other"), |_, _| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("checksum"), "{err}");
        assert!(!dest.exists());
        assert!(!dest.with_extension("bin.part").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn wrong_size_and_http_errors() {
        let dir = temp_dir("dl-err");
        let dest = dir.join("ggml-test.bin");

        let url = serve_once("200 OK", vec![1u8; 10]);
        let err = download_file(&url, &dest, 11, &sha(&[1u8; 10]), |_, _| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("expected 11"), "{err}");

        let url = serve_once("404 Not Found", b"nope".to_vec());
        let err = download_file(&url, &dest, 4, &sha(b"nope"), |_, _| {})
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Api { status: 404, .. }), "{err}");
        assert!(!dest.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn unreachable_server_is_offline() {
        // Bind then drop a listener, so the port is (almost certainly) closed.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let dir = temp_dir("dl-offline");
        let err = download_file(
            &format!("http://127.0.0.1:{port}/x.bin"),
            &dir.join("x.bin"),
            1,
            "00",
            |_, _| {},
        )
        .await
        .unwrap_err();
        assert!(matches!(err, Error::Offline(_)), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
