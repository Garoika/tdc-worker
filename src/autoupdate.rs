use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{debug, info, warn};

const REPO_URL: &str = "https://github.com/Garoika/tdc-worker";
const COMPILED_BUILD_NUMBER: &str = include_str!("../BUILD_NUMBER");

fn current_build_number() -> u64 {
    COMPILED_BUILD_NUMBER.trim().parse::<u64>().unwrap_or(0)
}

fn parse_build_tag(tag: &str) -> Option<u64> {
    let trimmed = tag.trim().trim_start_matches('v');
    if let Some(num) = trimmed.strip_prefix("build-") {
        return num.parse::<u64>().ok();
    }
    trimmed.parse::<u64>().ok()
}

pub fn cleanup_old_binaries() {
    let Ok(exe_path) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe_path.parent() else {
        return;
    };
    for name in [
        "tdc-worker.old.exe",
        "tdc-dashboard.old.exe",
        "tdc-worker.new",
        "tdc-worker.new.exe",
        "tdc-dashboard.new.exe",
    ] {
        let p = dir.join(name);
        if p.exists() {
            let _ = std::fs::remove_file(&p);
        }
    }
}

pub async fn start_autoupdate_loop(check_interval: Duration) {
    cleanup_old_binaries();
    let cur = current_build_number();
    info!(
        "🔄 Auto-updater service active (build #{}, checking GitHub Releases every {}s)",
        cur,
        check_interval.as_secs()
    );

    tokio::time::sleep(Duration::from_secs(10)).await;

    loop {
        if let Err(e) = check_and_update().await {
            debug!("[AutoUpdate] Check error: {}", e);
        }
        tokio::time::sleep(check_interval).await;
    }
}

pub async fn check_and_update() -> anyhow::Result<bool> {
    let current_build = current_build_number();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?;

    // Use /releases/latest HTML redirect instead of api.github.com to avoid 60 req/hr IP rate limits.
    let latest_url = format!("{}/releases/latest", REPO_URL);
    let resp = client
        .get(&latest_url)
        .header("User-Agent", "TDC-Worker-AutoUpdater")
        .send()
        .await?;

    if !resp.status().is_success() {
        return Ok(false);
    }

    let final_url = resp.url().as_str();
    let Some((_, tag)) = final_url.rsplit_once("/releases/tag/") else {
        return Ok(false);
    };
    let tag = tag.split(['?', '#']).next().unwrap_or("").trim();
    let Some(remote_build) = parse_build_tag(tag) else {
        return Ok(false);
    };

    if remote_build <= current_build {
        return Ok(false);
    }

    info!(
        "🔄 [AutoUpdate] New release detected: {} (build #{} -> #{})! Downloading...",
        tag, current_build, remote_build
    );

    let exe_path = std::env::current_exe()?;
    let exe_dir = exe_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Cannot resolve executable directory"))?;

    #[cfg(windows)]
    let worker_asset = "tdc-worker-windows-x86_64.exe";
    #[cfg(not(windows))]
    let worker_asset = "tdc-worker-linux-x86_64";

    let download_url = format!("{}/releases/download/{}/{}", REPO_URL, tag, worker_asset);
    let new_worker_path = exe_dir.join(if cfg!(windows) {
        "tdc-worker.new.exe"
    } else {
        "tdc-worker.new"
    });

    download_binary(&client, &download_url, &new_worker_path).await?;

    #[cfg(windows)]
    {
        let dash_path = exe_dir.join("tdc-dashboard.exe");
        if dash_path.exists() {
            let dash_url = format!(
                "{}/releases/download/{}/tdc-dashboard-windows-x86_64.exe",
                REPO_URL, tag
            );
            let new_dash_path = exe_dir.join("tdc-dashboard.new.exe");
            if let Err(e) = download_binary(&client, &dash_url, &new_dash_path).await {
                warn!("[AutoUpdate] Failed to download tdc-dashboard update: {}", e);
            } else {
                let _ = tokio::process::Command::new("taskkill")
                    .args(["/F", "/IM", "tdc-dashboard.exe"])
                    .output()
                    .await;
                let old_dash_path = exe_dir.join("tdc-dashboard.old.exe");
                let _ = std::fs::remove_file(&old_dash_path);
                if std::fs::rename(&dash_path, &old_dash_path).is_ok() {
                    if let Err(e) = std::fs::rename(&new_dash_path, &dash_path) {
                        warn!("[AutoUpdate] Failed to swap tdc-dashboard.exe: {}", e);
                        let _ = std::fs::rename(&old_dash_path, &dash_path);
                    }
                }
            }
        }
    }

    replace_running_binary(&exe_path, &new_worker_path)?;
    info!(
        "✅ [AutoUpdate] Updated to build #{}. Restarting process...",
        remote_build
    );
    std::process::exit(0);
}

async fn download_binary(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
) -> anyhow::Result<()> {
    let resp = client
        .get(url)
        .header("User-Agent", "TDC-Worker-AutoUpdater")
        .send()
        .await?;

    if !resp.status().is_success() {
        anyhow::bail!("HTTP {} downloading {}", resp.status(), url);
    }

    let bytes = resp.bytes().await?;
    if bytes.len() < 1_000_000 {
        anyhow::bail!("Downloaded file too small ({} bytes): {}", bytes.len(), url);
    }

    tokio::fs::write(dest, &bytes).await?;

    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(dest, perms)?;
    }

    Ok(())
}

fn replace_running_binary(current_exe: &Path, new_exe: &Path) -> anyhow::Result<()> {
    #[cfg(not(windows))]
    {
        std::fs::rename(new_exe, current_exe)?;
    }

    #[cfg(windows)]
    {
        let old_exe: PathBuf = current_exe
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("tdc-worker.old.exe");
        let _ = std::fs::remove_file(&old_exe);
        std::fs::rename(current_exe, &old_exe)?;
        if let Err(e) = std::fs::rename(new_exe, current_exe) {
            let _ = std::fs::rename(&old_exe, current_exe);
            return Err(e.into());
        }
    }

    Ok(())
}
