//! Older launchers only extract a fixed set of files. Keep the solver in the
//! application so an in-place upgrade also works offline on first playback.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::OnceLock,
};

static ARCHIVE: OnceLock<&'static [u8]> = OnceLock::new();
static DIRECTORY: OnceLock<Option<PathBuf>> = OnceLock::new();

pub fn register_playback_bundle(bytes: &'static [u8]) {
    let _ = ARCHIVE.set(bytes);
}

pub(crate) fn directory() -> Option<&'static Path> {
    DIRECTORY
        .get_or_init(|| {
            let archive = ARCHIVE.get()?;
            let project = directories::ProjectDirs::from("app", "Mousa", "Mousa")?;
            install(archive, &project.cache_dir().join("playback"))
                .map_err(|e| {
                    eprintln!("Could not prepare playback tools: {e:#}");
                })
                .ok()
        })
        .as_deref()
}

fn complete(dir: &Path) -> bool {
    dir.join(deno_name()).is_file() && (cfg!(windows) || dir.join("yt-dlp").is_file())
}

fn install(bytes: &[u8], root: &Path) -> Result<PathBuf> {
    let destination = root.join(format!("{:x}", Sha256::digest(bytes)));
    if complete(&destination) {
        return Ok(destination);
    }
    fs::create_dir_all(root)?;
    let staging = tempfile::tempdir_in(root)?;
    tar::Archive::new(flate2::read::GzDecoder::new(bytes)).unpack(staging.path())?;
    ensure!(complete(staging.path()), "Incomplete playback tools");
    // Move complete files into place. A racing launch can finish first, and
    // clearing just one cached executable must not break the next launch.
    fs::create_dir_all(&destination)?;
    for entry in fs::read_dir(staging.path())? {
        let entry = entry?;
        let path = destination.join(entry.file_name());
        if !path.is_file()
            && let Err(error) = fs::rename(entry.path(), &path)
            && !path.is_file()
        {
            return Err(error).context("Installing playback tools");
        }
    }
    Ok(destination)
}

fn deno_name() -> &'static str {
    if cfg!(windows) { "deno.exe" } else { "deno" }
}

pub(crate) fn runtime() -> String {
    match directory() {
        Some(dir) => format!("deno:{}", dir.join(deno_name()).display()),
        // Unpackaged builds retain yt-dlp's default Deno detection and may use Node.
        None => "node".to_owned(),
    }
}

#[cfg(all(test, bundled_playback))]
mod tests {
    use super::*;

    #[test]
    fn packaged_tools_work_without_a_system_runtime_and_repair_missing_files() {
        let archive = include_bytes!(env!("MOUSA_PLAYBACK_BUNDLE"));
        let cache = tempfile::tempdir().unwrap();
        let root = cache.path().join("Mousa test, cache");
        let dir = install(archive, &root).unwrap();
        assert!(dir.join("Deno-License.txt").is_file());
        let deno = dir.join(deno_name());
        let version = std::process::Command::new(&deno)
            .arg("--version")
            .output()
            .unwrap();
        assert!(version.status.success());
        assert!(version.stdout.starts_with(b"deno "));
        assert_eq!(install(archive, &root).unwrap(), dir);
        fs::remove_file(&deno).unwrap();
        assert_eq!(install(archive, &root).unwrap(), dir);
        assert!(deno.is_file());
        #[cfg(target_os = "linux")]
        assert!(
            std::process::Command::new(dir.join("yt-dlp"))
                .arg("--version")
                .status()
                .unwrap()
                .success()
        );
    }
}
