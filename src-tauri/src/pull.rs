//! Farm image pulls with a real download progress bar.
//!
//! Pulls go through the Docker Engine API (bollard), not the `docker pull` CLI:
//!  - the API streams per-layer byte progress (`progressDetail.current/total`); the CLI's non-TTY
//!    output only has status lines, no bytes;
//!  - the API talks to the daemon socket / named pipe directly; it never reads docker's own config, so
//!    no credential helper ever runs (no macOS privacy prompt). The images are going private: the
//!    license's read-only login (registry.rs) is passed with each pull instead;
//!  - it works the same on macOS (unix socket) and Windows (named pipe).
//! The daemon only reports a layer's size once that layer starts downloading (3 at a time), so
//! the overall total comes from the registry manifests (ghcr token, a few small GETs)
//! fetched up front. If the manifests can't be read, the bar is marked indeterminate and the UI
//! shows its step text instead. If the Engine API can't be reached at all, the pull falls back to
//! the CLI (with the isolated docker config) — the old behaviour, without a bar.

use bollard::auth::DockerCredentials;
use bollard::query_parameters::{CreateImageOptionsBuilder, TagImageOptionsBuilder};
use bollard::{Docker, API_DEFAULT_VERSION};
use futures_util::StreamExt;
use serde::Serialize;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

pub const PROGRESS_EVENT: &str = "farm-pull-progress";

#[derive(Serialize, Clone, Debug)]
pub struct PullProgress {
    /// "pulling" while images download, "done" when the whole pull is over.
    pub phase: &'static str,
    /// Short image name ("agent", "dashboard-backend", …).
    pub image: String,
    pub index: usize,
    pub count: usize,
    /// Bytes downloaded so far / bytes to download, over ALL images of this pull.
    pub downloaded: u64,
    pub total: u64,
    /// false = the total isn't known: show text, not a bar.
    pub determinate: bool,
}

/// What the registry says an image (for the daemon's platform) is made of.
#[derive(Clone, Debug, Default)]
struct RemoteImage {
    /// Digest of the tag's manifest / index — matches a local RepoDigest when up to date.
    digest: Option<String>,
    /// (short layer id as the daemon reports it, compressed size)
    layers: Vec<(String, u64)>,
}

#[derive(Default, Clone, Debug)]
struct LayerState {
    size: Option<u64>,
    done: u64,
    exists: bool,
}

/// Split "host/repo/name:tag" → ("host/repo/name", "tag"); no tag → "latest".
fn split_ref(image: &str) -> (String, String) {
    let slash = image.rfind('/').map(|i| i + 1).unwrap_or(0);
    match image[slash..].rfind(':') {
        Some(i) => (image[..slash + i].to_string(), image[slash + i + 1..].to_string()),
        None => (image.to_string(), "latest".to_string()),
    }
}

fn short_name(image: &str) -> String {
    let (name, _) = split_ref(image);
    name.rsplit('/').next().unwrap_or(&name).to_string()
}

/// Layer sizes from the registry: our registry with the licence's own login (plain Basic auth), or ghcr.io (a pull
/// token with the licence's login, else anonymous). Blocking.
fn fetch_remote(image: &str, os: &str, arch: &str, login: Option<&crate::registry::Login>) -> Option<RemoteImage> {
    let (name, tag) = split_ref(image);
    // "flux-ai-si/agent": the same path in our registry and on GitHub.
    let rest = name.strip_prefix(crate::registry::IMAGE_PREFIX).or_else(|| name.strip_prefix(crate::registry::GHCR_PREFIX))?;
    let repo = format!("flux-ai-si/{rest}");
    let timeout = Duration::from_secs(8);
    let mirror = login.filter(|l| l.host == crate::registry::OUR_REGISTRY);
    let (base_host, auth) = if let Some(l) = mirror {
        (l.host.clone(), crate::registry::basic_auth(l))
    } else {
        let token_url = format!("https://ghcr.io/token?scope=repository:{repo}:pull");
        let ask = |login: Option<&crate::registry::Login>| -> Option<serde_json::Value> {
            let mut req = ureq::get(&token_url).timeout(timeout);
            if let Some(l) = login {
                req = req.set("Authorization", &crate::registry::basic_auth(l));
            }
            req.call().ok()?.into_json().ok()
        };
        // A rejected login (rotated) → anonymously, which works while the images are public.
        let token = ask(login).or_else(|| login.and_then(|_| ask(None)))?;
        (crate::registry::HOST.to_string(), format!("Bearer {}", token["token"].as_str()?))
    };
    let accept = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";
    let get = |reference: &str| -> Option<(Option<String>, serde_json::Value)> {
        let resp = ureq::get(&format!("https://{base_host}/v2/{repo}/manifests/{reference}"))
            .set("Authorization", &auth)
            .set("Accept", accept)
            .timeout(timeout)
            .call()
            .ok()?;
        let digest = resp.header("docker-content-digest").map(String::from);
        Some((digest, resp.into_json().ok()?))
    };
    let (digest, mut manifest) = get(&tag)?;
    if let Some(list) = manifest["manifests"].as_array() {
        let pick = list.iter().find(|m| {
            m["platform"]["os"].as_str() == Some(os) && m["platform"]["architecture"].as_str() == Some(arch)
        })?;
        let (_, platform_manifest) = get(pick["digest"].as_str()?)?;
        manifest = platform_manifest;
    }
    let layers = manifest["layers"]
        .as_array()?
        .iter()
        .filter_map(|l| {
            let d = l["digest"].as_str()?;
            let hex = d.split(':').nth(1)?;
            Some((hex.chars().take(12).collect::<String>(), l["size"].as_u64()?))
        })
        .collect();
    Some(RemoteImage { digest, layers })
}

/// Overall progress over every image in one pull.
struct Tracker {
    app: Option<AppHandle>,
    count: usize,
    /// Expected download size per image (None = unknown); Some(0) = already up to date.
    expected: Vec<Option<u64>>,
    /// Bytes downloaded by images that already finished.
    finished: u64,
    current: usize,
    layers: HashMap<String, LayerState>,
    /// Layers we have no size for yet (not in the manifest, not downloading yet).
    current_known: bool,
    last_emit: Option<Instant>,
}

impl Tracker {
    fn start_image(&mut self, index: usize, remote: Option<&RemoteImage>) {
        self.current = index;
        self.layers.clear();
        self.current_known = remote.is_some();
        // Up to date: the daemon reports no layer statuses — don't count its layers at all.
        if self.expected[index] == Some(0) {
            return;
        }
        if let Some(r) = remote {
            for (id, size) in &r.layers {
                self.layers.insert(id.clone(), LayerState { size: Some(*size), ..Default::default() });
            }
        }
    }

    fn update(&mut self, id: &str, status: &str, current: Option<i64>, total: Option<i64>) {
        const LAYER_STATUSES: [&str; 8] = [
            "Pulling fs layer", "Waiting", "Downloading", "Verifying Checksum",
            "Download complete", "Extracting", "Pull complete", "Already exists",
        ];
        if id.is_empty() || !LAYER_STATUSES.iter().any(|s| status.starts_with(s)) {
            return;
        }
        let layer = self.layers.entry(id.to_string()).or_default();
        match status {
            s if s.starts_with("Already exists") => layer.exists = true,
            s if s.starts_with("Downloading") => {
                if layer.size.is_none() {
                    layer.size = total.filter(|t| *t > 0).map(|t| t as u64);
                }
                if let Some(c) = current {
                    layer.done = (c.max(0) as u64).min(layer.size.unwrap_or(u64::MAX));
                }
            }
            s if s.starts_with("Verifying Checksum")
                || s.starts_with("Download complete")
                || s.starts_with("Extracting")
                || s.starts_with("Pull complete") =>
            {
                if let Some(size) = layer.size {
                    layer.done = size;
                }
            }
            _ => {}
        }
    }

    fn finish_image(&mut self) {
        let (done, _, _) = self.current_totals();
        self.finished += done;
        self.expected[self.current] = Some(done);
        self.layers.clear();
        self.current_known = true;
    }

    /// (downloaded, total, known) for the current image.
    fn current_totals(&self) -> (u64, u64, bool) {
        let mut done = 0;
        let mut total = 0;
        let mut known = self.current_known;
        for l in self.layers.values().filter(|l| !l.exists) {
            done += l.done;
            match l.size {
                Some(s) => total += s,
                None => known = false,
            }
        }
        (done, total.max(done), known)
    }

    fn emit(&mut self, phase: &'static str, image: &str, force: bool) {
        let Some(app) = &self.app else { return };
        if !force && self.last_emit.map(|t| t.elapsed() < Duration::from_millis(250)).unwrap_or(false) {
            return;
        }
        self.last_emit = Some(Instant::now());
        let (cur_done, cur_total, cur_known) = self.current_totals();
        let mut total = self.finished + cur_total;
        let mut determinate = cur_known;
        for e in self.expected.iter().skip(self.current + 1) {
            match e {
                Some(v) => total += v,
                None => determinate = false,
            }
        }
        let downloaded = (self.finished + cur_done).min(total);
        let _ = app.emit(
            PROGRESS_EVENT,
            PullProgress {
                phase,
                image: image.to_string(),
                index: self.current,
                count: self.count,
                downloaded,
                total,
                determinate: determinate && total > 0,
            },
        );
    }
}

async fn connect() -> Result<Docker, String> {
    let env = tauri::async_runtime::spawn_blocking(crate::docker_env::get)
        .await
        .map_err(|e| e.to_string())?;
    let endpoint = env.cli_host.or(env.endpoint);
    let docker = match endpoint.as_deref() {
        #[cfg(unix)]
        Some(h) if h.starts_with("unix://") => Docker::connect_with_unix(h, 120, API_DEFAULT_VERSION),
        #[cfg(windows)]
        Some(h) if h.starts_with("npipe://") => Docker::connect_with_named_pipe(h, 120, API_DEFAULT_VERSION),
        Some(other) => return Err(format!("unsupported docker endpoint {other}")),
        None => Docker::connect_with_local_defaults(),
    }
    .map_err(|e| e.to_string())?;
    // Docker Desktop may run an older API than bollard's default — negotiate down.
    docker.negotiate_version().await.map_err(|e| e.to_string())
}

/// One image through the Engine API. Returns whether the local image changed.
const PULL_IDLE_SECS: u64 = 180;

async fn pull_api(docker: &Docker, image: &str, tracker: &mut Tracker,
                  login: Option<&crate::registry::Login>) -> Result<bool, String> {
    let before = docker.inspect_image(image).await.ok().and_then(|i| i.id);
    let (name, tag) = split_ref(image);
    // Through our registry when the licence's login is for it (2026-11-23); named back to `image` below.
    let src = login.map(|l| l.source(image)).unwrap_or_else(|| image.to_string());
    let (src_name, _) = split_ref(&src);
    let opts = CreateImageOptionsBuilder::default().from_image(&src_name).tag(&tag).build();
    let creds = login.filter(|_| crate::registry::is_ours(&name)).map(|l| DockerCredentials {
        username: Some(l.username.clone()),
        password: Some(l.token.clone()),
        serveraddress: Some(l.host.clone()),
        ..Default::default()
    });
    let mut stream = docker.create_image(Some(opts), None, creds);
    let short = short_name(image);
    let mut newer = false;
    loop {
        // bollard's request timeout covers only the response headers, not the streamed body: a
        // network stall mid-layer hung the pull (and the update lock) forever (audit 2026-10-15).
        let next = tokio::time::timeout(Duration::from_secs(PULL_IDLE_SECS), stream.next())
            .await
            .map_err(|_| format!("the download of {short} stalled (no data for {PULL_IDLE_SECS} s)"))?;
        let Some(item) = next else { break };
        let info = item.map_err(|e| e.to_string())?;
        let status = info.status.unwrap_or_default();
        if status.contains("Downloaded newer image") {
            newer = true;
        }
        let (cur, tot) = info
            .progress_detail
            .map(|p| (p.current, p.total))
            .unwrap_or((None, None));
        tracker.update(info.id.as_deref().unwrap_or(""), &status, cur, tot);
        tracker.emit("pulling", &short, false);
    }
    if src != image {
        // Our name for everything else (compose, agents); the download name stays, since docker
        // records the digest the update check compares under it.
        let t = TagImageOptionsBuilder::default().repo(&name).tag(&tag).build();
        docker.tag_image(&src, Some(t)).await.map_err(|e| format!("could not name {short}: {e}"))?;
    }
    let after = docker.inspect_image(image).await.ok().and_then(|i| i.id);
    Ok(match (before, after) {
        (Some(b), Some(a)) => a != b,
        (None, Some(_)) => true,
        _ => newer,
    })
}

/// ghcr.io turned the login down (or wants one).
fn is_auth_error(e: &str) -> bool {
    let e = e.to_ascii_lowercase();
    if e.contains("permission denied") {
        return false;   // the docker socket / a file, not the registry
    }
    ["unauthorized", "denied", "authentication required", "status code 401", "status code 403"]
        .iter()
        .any(|m| e.contains(m))
}

/// The old way: `docker pull` through the CLI (isolated config). Blocking. With a login but no isolated
/// config (Windows), the pull gets a one-off config holding just the login, removed right after.
fn pull_cli(image: &str, login: Option<&crate::registry::Login>) -> Result<bool, String> {
    let mut cmd = crate::docker_command();
    let env = crate::docker_env::get();
    // Only for a plain local endpoint: an empty config has no contexts, so the endpoint goes along as
    // DOCKER_HOST; a tcp/ssh context may need TLS material from the user's config → keep that config
    // (anonymous, as before).
    let local_endpoint = match env.endpoint.as_deref() {
        None => true,
        Some(h) => h.starts_with("unix://") || h.starts_with("npipe://"),
    };
    let src = login.map(|l| l.source(image)).unwrap_or_else(|| image.to_string());
    let temp = match login {
        Some(l) if crate::registry::is_ours(image) && env.config_dir.is_none() && local_endpoint => {
            crate::docker_env::temp_login_config(&l.host, &crate::registry::auth_b64(l))
        }
        _ => None,
    };
    if let Some(dir) = &temp {
        cmd.env("DOCKER_CONFIG", dir).env_remove("DOCKER_CONTEXT");
        if let Some(h) = &env.endpoint {
            cmd.env("DOCKER_HOST", h);
        }
    }
    let output = cmd.args(["pull", &src]).output();
    if let Some(dir) = &temp {
        let _ = std::fs::remove_dir_all(dir);
    }
    let output = output.map_err(|e| format!("Failed to pull {image}: {e}"))?;
    if output.status.success() && src != image {
        // A download from GitHub: also give it our name (see pull_api).
        let tagged = crate::docker_command().args(["tag", &src, image]).output()
            .map_err(|e| format!("Failed to name {image}: {e}"))?;
        if !tagged.status.success() {
            return Err(String::from_utf8_lossy(&tagged.stderr).into_owned());
        }
    }
    if output.status.success() {
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(combined.contains("Downloaded newer image") || combined.contains("Pull complete"))
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

/// Whether any of `images` differs from the registry: Some(true) = an update is waiting, Some(false) =
/// all up to date, None = couldn't tell (no Docker, registry unreachable). Reads manifests only — no
/// download. Same comparison as the pull's "already have exactly this tag" check.
pub async fn images_outdated(images: Vec<String>) -> Option<bool> {
    let login = tauri::async_runtime::spawn_blocking(crate::registry::ensure).await.ok().flatten();
    let docker = connect().await.ok()?;
    let v = docker.version().await.ok()?;
    let os = v.os.unwrap_or_else(|| "linux".into());
    let arch = v.arch.unwrap_or_else(|| "amd64".into());
    let mut known = false;
    for img in images {
        let (img2, os2, arch2, login2) = (img.clone(), os.clone(), arch.clone(), login.clone());
        let remote = tauri::async_runtime::spawn_blocking(move || fetch_remote(&img2, &os2, &arch2, login2.as_ref()))
            .await
            .ok()
            .flatten();
        let Some(digest) = remote.and_then(|r| r.digest) else { continue };
        known = true;
        let local = docker.inspect_image(&img).await.ok().and_then(|l| l.repo_digests).unwrap_or_default();
        if !local.iter().any(|rd| rd.ends_with(&format!("@{digest}"))) {
            return Some(true);
        }
    }
    known.then_some(false)
}

/// Pull `images` in order, emitting one overall progress stream. Returns true when any image
/// changed locally.
pub async fn pull_images(app: Option<AppHandle>, images: Vec<String>) -> Result<bool, String> {
    // The license's read-only login (private images); None → anonymous, as before.
    let mut login = tauri::async_runtime::spawn_blocking(crate::registry::ensure).await.ok().flatten();
    let docker = match connect().await {
        Ok(d) => Some(d),
        Err(e) => {
            eprintln!("[flux] Engine API unavailable ({e}); pulling with the docker CLI");
            None
        }
    };

    // Expected download sizes, from the registry, for the daemon's platform.
    let mut remotes: Vec<Option<RemoteImage>> = vec![None; images.len()];
    let mut expected: Vec<Option<u64>> = vec![None; images.len()];
    if let Some(d) = &docker {
        if let Ok(v) = d.version().await {
            let os = v.os.unwrap_or_else(|| "linux".into());
            let arch = v.arch.unwrap_or_else(|| "amd64".into());
            for (i, img) in images.iter().enumerate() {
                let (img2, os2, arch2) = (img.clone(), os.clone(), arch.clone());
                let login2 = login.clone();
                let remote = tauri::async_runtime::spawn_blocking(move || fetch_remote(&img2, &os2, &arch2, login2.as_ref()))
                    .await
                    .ok()
                    .flatten();
                if let Some(r) = &remote {
                    // Already have exactly this tag → nothing to download for it.
                    let local = d.inspect_image(img).await.ok();
                    let up_to_date = match (&r.digest, local.and_then(|l| l.repo_digests)) {
                        (Some(dg), Some(rds)) => rds.iter().any(|rd| rd.ends_with(&format!("@{dg}"))),
                        _ => false,
                    };
                    expected[i] = Some(if up_to_date { 0 } else { r.layers.iter().map(|(_, s)| s).sum() });
                }
                remotes[i] = remote;
            }
        }
    }

    let mut tracker = Tracker {
        app,
        count: images.len(),
        expected,
        finished: 0,
        current: 0,
        layers: HashMap::new(),
        current_known: false,
        last_emit: None,
    };

    let mut any_updated = false;
    for (i, img) in images.iter().enumerate() {
        let short = short_name(img);
        tracker.start_image(i, remotes[i].as_ref());
        tracker.emit("pulling", &short, true);
        let api_result = match &docker {
            Some(d) => {
                let mut r = pull_api(d, img, &mut tracker, login.as_ref()).await;
                // ghcr.io turned the login down (rotated token): ask the license server again, then pull
                // anonymously (fine while the images are public) — never stay stuck on a dead login.
                if matches!(&r, Err(e) if is_auth_error(e)) && login.is_some() && crate::registry::is_ours(img) {
                    let old = login.clone();
                    let fresh = tauri::async_runtime::spawn_blocking(crate::registry::refresh).await.ok().flatten();
                    if fresh.is_some() && fresh != old {
                        login = fresh;
                        r = pull_api(d, img, &mut tracker, login.as_ref()).await;
                    }
                    // Only a licence server that answered makes a refused login worthless; while it can't be
                    // reached the saved login is kept (our registry can't check logins then either).
                    if matches!(&r, Err(e) if is_auth_error(e)) && crate::registry::server_reached() {
                        eprintln!("[flux] the registry login was refused; pulling {img} without it");
                        let _ = tauri::async_runtime::spawn_blocking(crate::registry::forget).await;
                        login = None;
                        r = pull_api(d, img, &mut tracker, None).await;
                    }
                }
                Some(r)
            }
            None => None,
        };
        let updated = match api_result {
            Some(Ok(u)) => u,
            other => {
                if let Some(Err(e)) = other {
                    eprintln!("[flux] Engine API pull of {img} failed ({e}); retrying with the docker CLI");
                }
                // No byte progress from the CLI: this image's share becomes unknown.
                tracker.current_known = false;
                tracker.emit("pulling", &short, true);
                let (img2, login2) = (img.clone(), login.clone());
                let mut r = tauri::async_runtime::spawn_blocking(move || pull_cli(&img2, login2.as_ref()))
                    .await
                    .map_err(|e| e.to_string())?;
                if matches!(&r, Err(e) if is_auth_error(e)) && login.is_some() && crate::registry::is_ours(img)
                    && crate::registry::server_reached() {
                    eprintln!("[flux] the registry login was refused; pulling {img} without it");
                    let _ = tauri::async_runtime::spawn_blocking(crate::registry::forget).await;
                    login = None;
                    let img2 = img.clone();
                    r = tauri::async_runtime::spawn_blocking(move || pull_cli(&img2, None))
                        .await
                        .map_err(|e| e.to_string())?;
                }
                r?
            }
        };
        any_updated |= updated;
        tracker.finish_image();
        tracker.emit("pulling", &short, true);
    }
    tracker.emit("done", "", true);
    Ok(any_updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_a_refused_login_from_other_failures() {
        assert!(is_auth_error("Error response from daemon: Head \"https://ghcr.io/v2/x/manifests/latest\": unauthorized"));
        assert!(is_auth_error("denied: denied"));
        assert!(is_auth_error("Docker responded with status code 401: ..."));
        assert!(!is_auth_error("the download of agent stalled (no data for 180 s)"));
        assert!(!is_auth_error("no space left on device"));
        assert!(!is_auth_error("permission denied while trying to connect to the Docker daemon socket"));
    }

    #[test]
    fn splits_refs() {
        assert_eq!(
            split_ref("registry.flux-ai.si/flux-ai-si/agent:staging"),
            ("registry.flux-ai.si/flux-ai-si/agent".into(), "staging".into())
        );
        assert_eq!(split_ref("localhost:5000/x"), ("localhost:5000/x".into(), "latest".into()));
        assert_eq!(short_name("ghcr.io/a/b/dashboard-backend:latest"), "dashboard-backend");
    }

    fn tracker(expected: Vec<Option<u64>>) -> Tracker {
        Tracker {
            app: None, count: expected.len(), expected, finished: 0, current: 0,
            layers: HashMap::new(), current_known: false, last_emit: None,
        }
    }

    #[test]
    fn tracks_bytes_and_existing_layers() {
        let remote = RemoteImage { digest: None, layers: vec![("aaa".into(), 100), ("bbb".into(), 50)] };
        let mut t = tracker(vec![Some(150), Some(0)]);
        t.start_image(0, Some(&remote));
        assert_eq!(t.current_totals(), (0, 150, true));
        t.update("bbb", "Already exists", None, None);
        t.update("aaa", "Downloading", Some(40), Some(100));
        assert_eq!(t.current_totals(), (40, 100, true));
        t.update("aaa", "Pull complete", None, None);
        assert_eq!(t.current_totals(), (100, 100, true));
        t.update("latest", "Pulling from kennydead/x", None, None);
        assert_eq!(t.layers.len(), 2);
        t.finish_image();
        assert_eq!(t.finished, 100);
        // up-to-date second image: contributes nothing
        t.start_image(1, Some(&remote));
        assert_eq!(t.current_totals(), (0, 0, true));
    }

    #[test]
    fn unknown_layer_makes_it_indeterminate() {
        let mut t = tracker(vec![None]);
        t.start_image(0, None);
        t.update("ccc", "Pulling fs layer", None, None);
        assert!(!t.current_totals().2);
    }

    /// Live, read-only: the saved license key gets a login from the license server, and that login
    /// reads the agent image's manifest through our registry. No docker login, nothing written.
    #[test]
    #[ignore]
    fn the_license_login_reads_the_manifests() {
        let key = std::fs::read_to_string(crate::farm_dir().join("logs").join("license_key.txt")).expect("saved key");
        let res = ureq::post(crate::LICENSE_ENDPOINT)
            .send_json(serde_json::json!({ "key": key.trim(), "registry": 2 }))
            .expect("license server");
        let login = crate::registry::from_answer(&res.into_json().expect("json")).expect("a login in the answer");
        eprintln!("login for {}", login.username);
        let r = fetch_remote("registry.flux-ai.si/flux-ai-si/agent:latest", "linux", "arm64", Some(&login))
            .expect("manifest read with the login");
        eprintln!("agent:latest layers {} total {} MB", r.layers.len(), r.layers.iter().map(|l| l.1).sum::<u64>() / 1_000_000);
    }

    /// Read-only check against the local Docker daemon: connect + negotiate + inspect.
    #[test]
    #[ignore]
    fn engine_api_reachable() {
        tauri::async_runtime::block_on(async {
            let d = connect().await.expect("connect");
            let v = d.version().await.expect("version");
            eprintln!("daemon {:?}/{:?} api {:?}", v.os, v.arch, v.api_version);
            let r = tauri::async_runtime::spawn_blocking(|| {
                fetch_remote("registry.flux-ai.si/flux-ai-si/agent:latest", "linux", "arm64", None)
            }).await.unwrap().expect("manifest");
            eprintln!("agent:latest layers {} total {} MB", r.layers.len(), r.layers.iter().map(|l| l.1).sum::<u64>() / 1_000_000);
        });
    }
}
