import { useEffect, useState } from "react";
import { getVersion } from "@tauri-apps/api/app";
import { openUrl } from "@tauri-apps/plugin-opener";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { check } from "@tauri-apps/plugin-updater";
import { relaunch } from "@tauri-apps/plugin-process";
import Button from "../components/Button";
import appIcon from "../assets/app-icon.png";
import { markUpdateFarmOnLaunch, takeUpdateFarmOnLaunch } from "../farmUpdate";
import "./HomeScreen.css";

const FOOTER_LINKS: [string, string][] = [
  ["Help", "https://flux-ai.si/en/contact/"],
  ["Privacy", "https://flux-ai.si/en/privacy/"],
  ["Website", "https://flux-ai.si/en/"],
];

interface Props {
  onStart: () => void;
  isConfigured: boolean;
}

const FEATURES = [
  { icon: "⚡", label: "Multiple AI agents working in parallel" },
  { icon: "🐳", label: "Runs locally in Docker — your code stays private" },
  { icon: "🔧", label: "Built for real software projects" },
];

export default function HomeScreen({ onStart }: Props) {
  const [autostart, setAutostart] = useState(false);
  // Keep the computer awake while the farm runs (default on; the tray menu has the same switch).
  const [keepAwake, setKeepAwake] = useState(true);
  const [updateVersion, setUpdateVersion] = useState<string | null>(null);
  // The app's own version (tauri.conf.json), so a release changes it in one place only.
  const [appVersion, setAppVersion] = useState("");
  useEffect(() => { getVersion().then(setAppVersion).catch(() => {}); }, []);
  const [downloading, setDownloading] = useState(false);
  const [downloadProgress, setDownloadProgress] = useState(0);
  const [checkingUpdate, setCheckingUpdate] = useState(false);

  useEffect(() => {
    if (!import.meta.env.DEV) {
      invoke<boolean>("get_autostart").then(setAutostart).catch(() => {});
      invoke<boolean>("get_keep_awake").then(setKeepAwake).catch(() => {});
    }
    // The tray's checkmark changed it.
    const unlistenAwake = listen<boolean>("keep-awake-changed", (e) => setKeepAwake(e.payload));

    const checkUpdate = async () => {
      try {
        const update = await check();
        if (update?.available) setUpdateVersion(update.version);
      } catch {}
    };

    checkUpdate();
    const interval = setInterval(checkUpdate, 60 * 60 * 1000);
    return () => { clearInterval(interval); unlistenAwake.then((f) => f()); };
  }, []);

  async function manualCheckUpdate() {
    setCheckingUpdate(true);
    try {
      const update = await check();
      if (update?.available) setUpdateVersion(update.version);
      else setUpdateVersion(null);
    } catch {}
    setCheckingUpdate(false);
  }


  async function installUpdate() {
    try {
      setDownloading(true);
      const update = await check();
      if (!update?.available) {
        // Nothing to install after all (audit 2026-11-30: the banner stayed at "Downloading… 0%").
        setDownloading(false);
        setUpdateVersion(null);
        return;
      }
      let downloaded = 0;
      let total = 0;
      // Marked BEFORE installing: on Windows the installer exits Flux from inside downloadAndInstall,
      // so nothing after it runs. The relaunched Flux updates the farm too (waiting until it is idle).
      markUpdateFarmOnLaunch();
      await update.downloadAndInstall((event) => {
        if (event.event === "Started") total = event.data.contentLength ?? 0;
        if (event.event === "Progress") {
          downloaded += event.data.chunkLength;
          if (total > 0) setDownloadProgress(Math.round((downloaded / total) * 100));
        }
        if (event.event === "Finished") setDownloadProgress(100);
      });
      await relaunch();
    } catch {
      takeUpdateFarmOnLaunch();   // the install failed: no relaunch is coming
      setDownloading(false);
    }
  }

  function toggleAutostart(e: React.ChangeEvent<HTMLInputElement>) {
    const val = e.target.checked;
    setAutostart(val);
    invoke("set_autostart", { enabled: val }).catch(() => setAutostart(!val));
  }

  return (
    <div className="home">
      {/* Update banner */}
      {updateVersion && (
        <div className="home-update-banner">
          {downloading ? (
            <>
              <span>{downloadProgress < 100 ? `Downloading… ${downloadProgress}%` : "Installing… Flux AI restarts, then updates the farm"}</span>
              <div className="home-update-progress">
                <div className="home-update-progress-bar" style={{ width: `${downloadProgress}%` }} />
              </div>
            </>
          ) : (
            <>
              <span className="home-update-text">
                Update available: {updateVersion}
                <span className="home-update-sub">
                  Updating Flux AI also updates the farm. The farm part installs once the farm is idle,
                  so running work isn't interrupted.
                </span>
              </span>
              <button className="home-update-link" onClick={installUpdate}>
                Install & Restart →
              </button>
            </>
          )}
        </div>
      )}

      {/* Hero */}
      <div className="home-hero">
        <div className="home-glow" />
        <div className="home-icon">
          <img src={appIcon} alt="" className="home-icon-img" />
        </div>

        <h1 className="home-title-row" aria-label="Flux AI">
          <span className="home-title">Flux</span><span className="home-title-ai">AI</span>
        </h1>
        <p className="home-tagline">Agent Farm</p>
        <p className="home-desc">
          Spin up a team of AI agents that plan, code, and review your software —
          all running locally on your machine.
        </p>
      </div>

      {/* Features */}
      <ul className="home-features">
        {FEATURES.map((f) => (
          <li key={f.label} className="home-feature">
            <span className="home-feature-icon">{f.icon}</span>
            <span>{f.label}</span>
          </li>
        ))}
      </ul>

      {/* CTA */}
      <div className="home-cta">
        <Button onClick={onStart} fullWidth>
          Get Started
        </Button>
      </div>

      {/* Auto-start toggle */}
      {!import.meta.env.DEV && (
        <>
        <label className="home-autostart">
          <input
            type="checkbox"
            checked={autostart}
            onChange={toggleAutostart}
          />
          Launch Flux AI at login
        </label>
        <label className="home-autostart">
          <input
            type="checkbox"
            checked={keepAwake}
            onChange={(e) => {
              const val = e.target.checked;
              setKeepAwake(val);
              invoke<boolean>("set_keep_awake", { enabled: val }).catch(() => setKeepAwake(!val));
            }}
          />
          Keep computer awake while the farm runs
        </label>
        </>
      )}

      {/* Footer */}
      <footer className="home-footer">
        <div className="home-version-row">
          {appVersion && <span className="home-version">v{appVersion}</span>}
          <button className="home-check-update" onClick={manualCheckUpdate} disabled={checkingUpdate}>
            {checkingUpdate ? "Checking…" : "Check for updates"}
          </button>
        </div>
        <div className="home-links">
          {/* Opened in the browser. Terms joins once its page is on the website (after the legal review). */}
          {FOOTER_LINKS.map(([label, url], i) => (
            <span key={url}>
              {i > 0 && <span className="home-dot">·</span>}
              <a className="home-link" href={url} onClick={(e) => { e.preventDefault(); openUrl(url).catch(() => {}); }}>{label}</a>
            </span>
          ))}
        </div>
      </footer>
    </div>
  );
}
