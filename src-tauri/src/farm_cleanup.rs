//! Stopping and removing everything the farm put into Docker, and the updater's leftover temp folders.
//!
//! Why (2026-12-04, owner's fresh Windows install): tray → Quit ran `docker compose down` only, which stops the
//! three dashboard services. The containers the farm's backend starts itself (agents `farm-<role>-…`, the login
//! helper `farm-auth`, `farm-token-keeper`, Vibe code / planning / assistant sessions `live-*` / `plan-*` /
//! `assistant-*`, preview and check stacks `farmrun<id>`) kept running, and their volumes could not be deleted.
//! Uninstalling Flux AI also left all of that (plus ~/farm and several GB of images) behind, with no way to
//! remove it short of typing docker commands.
//!
//! What counts as the farm's (pure functions below, unit-tested): the backend's own labels and compose projects,
//! containers on the farm's networks or using its volumes — never a container, volume or image of anything else.

use crate::{docker_command, farm_dir, FARM_PROJECT, LEGACY_PROJECT};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// One container as `docker inspect` describes it (only what the selection needs).
#[derive(Debug, Clone, Default)]
pub struct ContainerInfo {
    pub id: String,
    pub name: String,
    pub labels: HashMap<String, String>,
    pub networks: Vec<String>,
    pub volumes: Vec<String>,
    pub running: bool,
}

/// `farmrun` + exactly 10 lowercase hex, then the end, `_` or `-`: a preview/check stack's compose project (and
/// its volumes / network). Same rule as the farm's disk_volumes.is_farmrun — never a user's `farmrunner_db`.
pub fn is_farmrun(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("farmrun") else { return false };
    let b = rest.as_bytes();
    b.len() >= 10
        && b[..10].iter().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
        && matches!(b.get(10), None | Some(b'_') | Some(b'-'))
}

fn is_farm_project(p: &str) -> bool {
    p == FARM_PROJECT || p == LEGACY_PROJECT || is_farmrun(p)
}

/// The farm's volumes: `agentfarm_*`, the old name's `claudeagentfarm_*` (dead weight once a farm moved to the
/// new name) and preview/check stacks' `farmrun<id>_*`.
pub fn is_farm_volume(name: &str) -> bool {
    name.starts_with(&format!("{FARM_PROJECT}_")) || name.starts_with(&format!("{LEGACY_PROJECT}_")) || is_farmrun(name)
}

/// The farm's networks (`agentfarm_default`, `agentfarm_db`, the old name's, preview stacks').
pub fn is_farm_network(name: &str) -> bool {
    is_farm_volume(name)
}

/// The farm's images, by repository: ours (both registries, and the pre-2026-11-30 GitHub names), the agent
/// aliases `agentfarm-<role>` / `claudeagentfarm-<role>` and preview builds `farmapp-*`. Not shared base images
/// such as postgres (other apps on the computer may use them).
pub fn is_farm_image(repository: &str) -> bool {
    [
        "registry.flux-ai.si/flux-ai-si/",
        "ghcr.io/flux-ai-si/",
        "ghcr.io/kennydead/claude-agent-farm",
        "agentfarm-",
        "claudeagentfarm-",
        "farmapp-",
    ]
    .iter()
    .any(|p| repository.starts_with(p))
}

/// Started by the farm (its compose stack or its backend)?
pub fn is_farm_container(c: &ContainerInfo) -> bool {
    if c.labels.get("com.docker.compose.project").is_some_and(|p| is_farm_project(p)) {
        return true;
    }
    // Labels the backend puts on agents, checks, previews, assistant chats and housekeeping runs.
    if ["farm.role", "farm.project_id", "farm.assistant", "farm.housekeeping"].iter().any(|k| c.labels.contains_key(*k)) {
        return true;
    }
    // The login helpers and the sessions carry no label, but they use the farm's network and Claude volumes.
    if matches!(c.name.as_str(), "farm-auth" | "farm-token-keeper") {
        return true;
    }
    c.networks.iter().any(|n| is_farm_network(n)) || c.volumes.iter().any(|v| is_farm_volume(v))
}

/// One of the dashboard's own compose services (db / backend / frontend): stopped by `compose down`, and stopped
/// LAST so agents can still give their tasks back to the backend.
pub fn is_stack_service(c: &ContainerInfo) -> bool {
    c.labels.contains_key("com.docker.compose.service")
        && c.labels.get("com.docker.compose.project").is_some_and(|p| p == FARM_PROJECT || p == LEGACY_PROJECT)
}

/// `docker inspect` output → containers.
pub fn parse_inspect(json: &str) -> Vec<ContainerInfo> {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(json) else { return vec![] };
    items
        .iter()
        .filter_map(|it| {
            let id = it.get("Id")?.as_str()?.to_string();
            let name = it.get("Name").and_then(|n| n.as_str()).unwrap_or("").trim_start_matches('/').to_string();
            let labels = it
                .pointer("/Config/Labels")
                .and_then(|l| l.as_object())
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string())).collect())
                .unwrap_or_default();
            let networks = it
                .pointer("/NetworkSettings/Networks")
                .and_then(|n| n.as_object())
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            let volumes = it
                .get("Mounts")
                .and_then(|m| m.as_array())
                .map(|a| {
                    a.iter()
                        .filter(|m| m.get("Type").and_then(|t| t.as_str()) == Some("volume"))
                        .filter_map(|m| m.get("Name").and_then(|n| n.as_str()).map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let running = it.pointer("/State/Running").and_then(|r| r.as_bool()).unwrap_or(false);
            Some(ContainerInfo { id, name, labels, networks, volumes, running })
        })
        .collect()
}

/// Run a docker command for at most `limit`: a hung Docker Desktop must not leave Stop / Quit spinning forever
/// (audit 2026-12-04). None = it could not start or was cut off.
fn capped(mut cmd: std::process::Command, limit: Duration) -> Option<std::process::Output> {
    use std::io::Read;
    use std::process::Stdio;
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = read(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = read(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    Some(std::process::Output { status, stdout: out.join().unwrap_or_default(), stderr: err.join().unwrap_or_default() })
}

/// A docker call (capped at `secs`).
fn docker(args: &[&str], secs: u64) -> Option<std::process::Output> {
    let mut cmd = docker_command();
    cmd.args(args);
    capped(cmd, Duration::from_secs(secs))
}

fn lines_of(args: &[&str]) -> Vec<String> {
    docker(args, 30)
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect())
        .unwrap_or_default()
}

/// `docker <verb...> <ids>` in chunks (a very long command line fails on Windows).
fn each_chunk(verb: &[&str], ids: &[String], secs: u64) {
    for chunk in ids.chunks(100) {
        let mut args: Vec<&str> = verb.to_vec();
        args.extend(chunk.iter().map(String::as_str));
        let _ = docker(&args, secs);
    }
}

/// Every container on this computer that belongs to the farm (any state).
pub fn farm_containers() -> Vec<ContainerInfo> {
    let ids = lines_of(&["ps", "-aq", "--no-trunc"]);
    let mut out = Vec::new();
    // A container gone meanwhile makes inspect exit 1 while it still prints the others, so stdout is read
    // whatever the status.
    for chunk in ids.chunks(100) {
        let mut args = vec!["inspect"];
        args.extend(chunk.iter().map(String::as_str));
        if let Some(o) = docker(&args, 30) {
            out.extend(parse_inspect(&String::from_utf8_lossy(&o.stdout)).into_iter().filter(is_farm_container));
        }
    }
    out
}

/// The containers the backend started (not the dashboard's compose services) — removed, not only stopped, see
/// stop_everything.
pub fn spawned_ids(cs: &[ContainerInfo]) -> Vec<String> {
    cs.iter().filter(|c| !is_stack_service(c)).map(|c| c.id.clone()).collect()
}

fn running_ids(cs: &[ContainerInfo]) -> Vec<String> {
    cs.iter().filter(|c| c.running).map(|c| c.id.clone()).collect()
}

/// Stop everything the farm started, gently: first the containers its backend started (a normal `docker stop`,
/// so an agent can still hand its task back to the running backend), then the dashboard stack itself (both
/// names), then whatever the backend started in between (2026-12-04).
///
/// The backend's containers are REMOVED after stopping (audit 2026-12-04): `compose down` deletes the farm's
/// network, and a stopped login helper or session kept the old network's id — on the next start it could not
/// start again ("network not found") and its name was taken, so the Claude login and reused Vibe / planning
/// sessions were dead after every Stop / Quit. The farm makes them anew; their work folders are on the host and
/// the conversations in the farm's volumes.
pub fn stop_everything() {
    let compose_file = farm_dir().join("docker-compose.yml").to_string_lossy().into_owned();
    let spawned: Vec<ContainerInfo> = farm_containers().into_iter().filter(|c| !is_stack_service(c)).collect();
    each_chunk(&["stop", "-t", "10"], &running_ids(&spawned), 40);
    each_chunk(&["rm", "-f"], &spawned_ids(&spawned), 30);
    let mut down = docker_command();
    down.args(["compose", "-p", FARM_PROJECT, "-f", &compose_file, "down"]);
    if farm_dir().is_dir() {
        down.current_dir(farm_dir());
    }
    let _ = capped(down, Duration::from_secs(60));
    crate::legacy_down(&compose_file);
    // Started meanwhile: stop the stack's, remove the backend's.
    let left = farm_containers();
    each_chunk(&["stop", "-t", "5"], &running_ids(&left), 30);
    each_chunk(&["rm", "-f"], &spawned_ids(&left), 30);
}

/// What "Remove Flux AI Data…" could not delete (shown to the user; empty = all gone).
#[derive(serde::Serialize, Default, Debug)]
pub struct RemoveReport {
    pub left: Vec<String>,
}

/// Delete everything the farm keeps on this computer: its containers, volumes, networks and images, and the farm
/// folder. The caller stops the farm first (stop_everything). Best effort: what stays is reported.
pub fn remove_all_data() -> RemoveReport {
    let mut report = RemoveReport::default();

    // Containers with their anonymous volumes (-v: preview databases).
    let ids: Vec<String> = farm_containers().into_iter().map(|c| c.id).collect();
    each_chunk(&["rm", "-f", "-v"], &ids, 60);
    if !farm_containers().is_empty() {
        report.left.push("some of the farm's containers".into());
    }

    let volumes: Vec<String> = lines_of(&["volume", "ls", "-q"]).into_iter().filter(|v| is_farm_volume(v)).collect();
    for v in &volumes {
        let _ = docker(&["volume", "rm", "-f", v], 60);
    }
    let still: Vec<String> = lines_of(&["volume", "ls", "-q"]).into_iter().filter(|v| is_farm_volume(v)).collect();
    if !still.is_empty() {
        report.left.push(format!("Docker volumes: {}", still.join(", ")));
    }

    for n in lines_of(&["network", "ls", "--format", "{{.Name}}"]).into_iter().filter(|n| is_farm_network(n)) {
        let _ = docker(&["network", "rm", &n], 30);
    }

    let mut refs: Vec<String> = lines_of(&["images", "--digests", "--format", "{{.Repository}}\t{{.Tag}}\t{{.Digest}}"])
        .iter()
        .filter_map(|line| {
            let mut parts = line.split('\t');
            image_ref_to_remove(parts.next()?, parts.next()?, parts.next().unwrap_or("<none>"))
        })
        .collect();
    refs.sort();
    refs.dedup();
    each_chunk(&["rmi", "-f"], &refs, 120);
    if lines_of(&["images", "--format", "{{.Repository}}"]).iter().any(|r| is_farm_image(r)) {
        report.left.push("some of the farm's images (another program may be using them)".into());
    }

    let dir = farm_dir();
    if is_safe_farm_dir(&dir) && dir.exists() {
        if let Err(e) = remove_dir_all_forced(&dir) {
            report.left.push(format!("the farm folder {} ({e})", dir.display()));
        }
    }
    report
}

/// What to `docker rmi` for one `docker images` row: our repository by tag, or an untagged one by repo@digest —
/// never by image id, which would also drop a user's own tag on the same image (audit 2026-12-04). None = keep.
pub fn image_ref_to_remove(repo: &str, tag: &str, digest: &str) -> Option<String> {
    if !is_farm_image(repo) {
        return None;
    }
    if tag != "<none>" && !tag.is_empty() {
        return Some(format!("{repo}:{tag}"));
    }
    (digest.starts_with("sha256:")).then(|| format!("{repo}@{digest}"))
}

/// Only ever delete `<home>/farm` itself: an absolute path named "farm" directly in the user's home.
pub fn is_safe_farm_dir(dir: &std::path::Path) -> bool {
    let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_default();
    is_farm_dir_of(dir, &home)
}

fn is_farm_dir_of(dir: &std::path::Path, home: &str) -> bool {
    !home.trim().is_empty()
        && dir.is_absolute()
        && dir.file_name().is_some_and(|n| n == "farm")
        && dir.parent() == Some(std::path::Path::new(home))
}

/// remove_dir_all, and once more after clearing read-only flags (git keeps its objects read-only, which stops
/// a delete on Windows).
fn remove_dir_all_forced(dir: &std::path::Path) -> std::io::Result<()> {
    if std::fs::remove_dir_all(dir).is_ok() || !dir.exists() {
        return Ok(());
    }
    fn writable(p: &std::path::Path) {
        if let Ok(meta) = std::fs::symlink_metadata(p) {
            if meta.file_type().is_symlink() {
                return;
            }
            let mut perm = meta.permissions();
            if perm.readonly() {
                #[allow(clippy::permissions_set_readonly_false)]
                perm.set_readonly(false);
                let _ = std::fs::set_permissions(p, perm);
            }
            if meta.is_dir() {
                if let Ok(rd) = std::fs::read_dir(p) {
                    for e in rd.flatten() {
                        writable(&e.path());
                    }
                }
            }
        }
    }
    writable(dir);
    std::fs::remove_dir_all(dir)
}

/// A folder or installer the app updater left in the temp folder: tauri-plugin-updater 2.x names them
/// `<product name>-<version>-updater-<random>` (product "Flux AI", up to 0.5.8 "Flux"). Never anything else.
pub fn is_updater_leftover(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["flux ai-", "flux-ai-", "flux-"].iter().any(|p| {
        lower.strip_prefix(p).is_some_and(|rest| {
            rest.starts_with(|c: char| c.is_ascii_digit()) && (rest.contains("-updater-") || rest.contains(".updater-"))
        })
    })
}

/// Windows (2026-12-04): every in-app update left its download (~10 MB) in %TEMP%. Delete those older than
/// 10 minutes (a running update's own folder is younger). Errors are ignored.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn sweep_updater_leftovers() {
    let tmp = std::env::temp_dir();
    let Ok(rd) = std::fs::read_dir(&tmp) else { return };
    let cutoff = std::time::Duration::from_secs(10 * 60);
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !is_updater_leftover(&name) {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > cutoff);
        if !old {
            continue;
        }
        let p = e.path();
        let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(name: &str, labels: &[(&str, &str)], networks: &[&str], volumes: &[&str]) -> ContainerInfo {
        ContainerInfo {
            id: name.into(),
            name: name.into(),
            labels: labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            networks: networks.iter().map(|s| s.to_string()).collect(),
            volumes: volumes.iter().map(|s| s.to_string()).collect(),
            running: true,
        }
    }

    #[test]
    fn farmrun_names_are_exact() {
        assert!(is_farmrun("farmrun0123456789"));
        assert!(is_farmrun("farmrunabcdef0123_pgdata"));
        assert!(is_farmrun("farmrunabcdef0123-db-1"));
        assert!(!is_farmrun("farmrunner_db"));
        assert!(!is_farmrun("farmrun-x"));
        assert!(!is_farmrun("farmrun0123456789x"));
        assert!(!is_farmrun("farmrunABCDEF0123"));
    }

    #[test]
    fn the_farms_containers_and_nothing_else() {
        let farm = [
            c("agentfarm-dashboard-backend-1", &[("com.docker.compose.project", "agentfarm"), ("com.docker.compose.service", "dashboard-backend")], &["agentfarm_default"], &[]),
            c("farm-reviewer-1234abcd-ab12cd", &[("com.docker.compose.project", "agentfarm"), ("farm.role", "reviewer")], &["agentfarm_default"], &[]),
            c("farm-auth", &[], &["agentfarm_default"], &["agentfarm_claude-home"]),
            c("farm-token-keeper", &[], &["bridge"], &[]),
            c("live-myproj", &[], &["agentfarm_default"], &[]),
            c("plan-myproj", &[], &[], &["agentfarm_claude-projects"]),
            c("assistant-x", &[("farm.assistant", "x")], &[], &[]),
            c("farmrun0123456789-web-1", &[("com.docker.compose.project", "farmrun0123456789")], &["farmrun0123456789_default"], &[]),
            c("old-login", &[], &[], &["claudeagentfarm_claude-home"]),
            c("old-agent", &[("com.docker.compose.project", "claudeagentfarm")], &[], &[]),
        ];
        for f in &farm {
            assert!(is_farm_container(f), "{}", f.name);
        }
        let others = [
            c("my-postgres", &[("com.docker.compose.project", "myapp")], &["myapp_default"], &["myapp_pgdata"]),
            c("live-stream", &[], &["bridge"], &[]),
            c("plan-b", &[], &[], &["plan_data"]),
            c("farmrunner-db", &[("com.docker.compose.project", "farmrunner")], &["farmrunner_default"], &[]),
            c("farm-stand", &[], &[], &[]),
        ];
        for o in &others {
            assert!(!is_farm_container(o), "{}", o.name);
        }
        assert!(is_stack_service(&farm[0]));
        assert!(!is_stack_service(&farm[1]));
        assert!(!is_stack_service(&farm[7]));
    }

    #[test]
    fn volumes_networks_and_images() {
        for v in ["agentfarm_dashboard-db-data", "claudeagentfarm_claude-home", "farmrun0123456789_pgdata"] {
            assert!(is_farm_volume(v), "{v}");
        }
        for v in ["agentfarmer", "myapp_agentfarm_x", "postgres_data", "farmrunner_db", "agentfarm-x"] {
            assert!(!is_farm_volume(v), "{v}");
        }
        assert!(is_farm_network("agentfarm_db"));
        assert!(!is_farm_network("bridge"));
        for i in [
            "registry.flux-ai.si/flux-ai-si/agent",
            "ghcr.io/flux-ai-si/dashboard-backend",
            "ghcr.io/kennydead/claude-agent-farm/agent",
            "agentfarm-coder",
            "claudeagentfarm-reviewer",
            "farmapp-0a1b-web",
        ] {
            assert!(is_farm_image(i), "{i}");
        }
        for i in ["postgres", "docker", "ghcr.io/someone/agent", "registry.flux-ai.si/other/x", "myagentfarm-x"] {
            assert!(!is_farm_image(i), "{i}");
        }
    }

    #[test]
    fn images_go_by_tag_or_digest_never_by_id() {
        assert_eq!(image_ref_to_remove("agentfarm-coder", "latest", "<none>").as_deref(), Some("agentfarm-coder:latest"));
        assert_eq!(
            image_ref_to_remove("registry.flux-ai.si/flux-ai-si/agent", "<none>", "sha256:ab12").as_deref(),
            Some("registry.flux-ai.si/flux-ai-si/agent@sha256:ab12")
        );
        assert_eq!(image_ref_to_remove("agentfarm-coder", "<none>", "<none>"), None);
        assert_eq!(image_ref_to_remove("postgres", "16-alpine", "sha256:ab12"), None);
        assert_eq!(image_ref_to_remove("<none>", "<none>", "<none>"), None);
    }

    #[test]
    fn only_the_backends_containers_are_removed_on_stop() {
        let cs = [
            c("agentfarm-dashboard-db-1", &[("com.docker.compose.project", "agentfarm"), ("com.docker.compose.service", "dashboard-db")], &["agentfarm_db"], &[]),
            c("farm-auth", &[], &["agentfarm_default"], &["agentfarm_claude-home"]),
            c("live-x", &[], &["agentfarm_default"], &[]),
            c("farmrun0123456789-web-1", &[("com.docker.compose.project", "farmrun0123456789"), ("com.docker.compose.service", "web")], &[], &[]),
        ];
        assert_eq!(spawned_ids(&cs), vec!["farm-auth", "live-x", "farmrun0123456789-web-1"]);
    }

    #[test]
    fn a_hung_command_is_cut_off() {
        #[cfg(not(windows))]
        {
            let mut cmd = std::process::Command::new("sleep");
            cmd.arg("5");
            let t = Instant::now();
            assert!(capped(cmd, Duration::from_millis(200)).is_none());
            assert!(t.elapsed() < Duration::from_secs(3));
            let mut ok = std::process::Command::new("echo");
            ok.arg("hi");
            let o = capped(ok, Duration::from_secs(5)).expect("echo runs");
            assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "hi");
        }
    }

    #[test]
    fn inspect_output_is_read() {
        let json = r#"[{"Id":"abc","Name":"/farm-auth","Config":{"Labels":null},
            "NetworkSettings":{"Networks":{"agentfarm_default":{}}},
            "Mounts":[{"Type":"volume","Name":"agentfarm_claude-home"},{"Type":"bind","Source":"/x"}],
            "State":{"Running":true}},
            {"Id":"def","Name":"/web","Config":{"Labels":{"a":"b"}},"NetworkSettings":{"Networks":{}},"Mounts":[],"State":{"Running":false}}]"#;
        let cs = parse_inspect(json);
        assert_eq!(cs.len(), 2);
        assert_eq!(cs[0].name, "farm-auth");
        assert_eq!(cs[0].volumes, vec!["agentfarm_claude-home"]);
        assert!(cs[0].running && !cs[1].running);
        assert_eq!(cs[1].labels.get("a").map(String::as_str), Some("b"));
        assert!(parse_inspect("garbage").is_empty());
    }

    #[test]
    fn only_home_farm_is_deleted() {
        #[cfg(windows)]
        let (home, farm, other) = (r"C:\Users\me", r"C:\Users\me\farm", r"C:\Users\me\code\farm");
        #[cfg(not(windows))]
        let (home, farm, other) = ("/Users/me", "/Users/me/farm", "/Users/me/code/farm");
        assert!(is_farm_dir_of(std::path::Path::new(farm), home));
        assert!(!is_farm_dir_of(std::path::Path::new(other), home));
        assert!(!is_farm_dir_of(std::path::Path::new("farm"), ""));
        assert!(!is_farm_dir_of(std::path::Path::new("./farm"), "."));
    }

    #[test]
    fn updater_leftovers_only() {
        for n in ["Flux AI-1.0.8-updater-AbC123", "flux-ai-1.0.7.updater-xyz", "Flux-0.5.8-updater-q1w2e3", "FLUX AI-1.0.9-updater-"] {
            assert!(is_updater_leftover(n), "{n}");
        }
        for n in ["Flux AI", "flux-ai-notes.txt", "flux-updater-x", "fluxcd-1.0-updater-x", "Flux AI-setup.exe", "tauri_current_app123", "other-1.0-updater-x"] {
            assert!(!is_updater_leftover(n), "{n}");
        }
    }
}
