import { getVersion } from "@tauri-apps/api/app";
import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { openUrl } from "@tauri-apps/plugin-opener";
import "./RunningScreen.css";

interface Props {
  onBack: () => void;
}

export default function RunningScreen({ onBack }: Props) {
  const [loaded, setLoaded] = useState(false);
  const [unreachable, setUnreachable] = useState(false);
  const [frameNonce, setFrameNonce] = useState(0);
  const failCount = useRef(0);
  const frameRef = useRef<HTMLIFrameElement>(null);
  const pendingPath = useRef<{ path: string; at: number } | null>(null);

  // Desktop notifications: the dashboard (in the frame) hands up the farm notifications that need
  // the owner; Flux shows them as system notifications when its window is not in front. Clicking a
  // notification brings Flux forward — on that focus the dashboard opens the page the notification
  // is about.
  useEffect(() => {
    const onMessage = (e: MessageEvent) => {
      if (e.origin !== "http://localhost:5174" || e.source !== frameRef.current?.contentWindow) return;
      const d = e.data as { source?: string; type?: string; title?: string; body?: string; path?: string; url?: string } | null;
      if (!d || d.source !== "agent-farm") return;
      if (d.type === "open-url") {
        // The webview ignores the frame's target="_blank" links / window.open: the dashboard hands
        // external links here and they open in the default browser (http/https only).
        if (typeof d.url === "string" && /^https?:\/\//i.test(d.url)) openUrl(d.url).catch(() => {});
        return;
      }
      if (d.type === "app-info") {
        // Settings → System → Versions in the dashboard: which Flux this is (owner 2026-10-21 — reading
        // it meant quitting the app to see the home screen).
        getVersion()
          .then((version) => frameRef.current?.contentWindow?.postMessage({ source: "flux", type: "app-info", version }, "http://localhost:5174"))
          .catch(() => {});
        return;
      }
      if (d.type === "bridge-token") {
        // The host bridge's per-launch secret (audit 2026-11-30): the dashboard sends it as the
        // X-Flux-Bridge-Token header on its POSTs to http://127.0.0.1:8092. Only this frame gets it.
        invoke<string>("bridge_token")
          .then((token) => frameRef.current?.contentWindow?.postMessage({ source: "flux", type: "bridge-token", token }, "http://localhost:5174"))
          .catch(() => {});
        return;
      }
      if (d.type === "access-code") {
        // The farm's access code (audit 2026-11-30): with the dashboard login off it is the owner's pass. Only
        // this frame gets it; agents can't read the .env it lives in.
        invoke<string | null>("access_code")
          .then((code) => frameRef.current?.contentWindow?.postMessage({ source: "flux", type: "access-code", code }, "http://localhost:5174"))
          .catch(() => {});
        return;
      }
      if (d.type === "host-info") {
        // "Access from other devices" in the dashboard's settings: this computer's network address.
        invoke<{ ips: string[]; hostname: string | null }>("host_network_info")
          .then((info) => frameRef.current?.contentWindow?.postMessage({ source: "flux", type: "host-info", ...info }, "http://localhost:5174"))
          .catch(() => {});
        return;
      }
      if (d.type !== "desktop-notification") return;
      invoke<boolean>("desktop_notify", { title: d.title ?? "Flux AI", body: d.body ?? "" })
        .then((shown) => { if (shown && d.path) pendingPath.current = { path: d.path, at: Date.now() }; })
        .catch(() => {});
    };
    // Desktop notifications can't report a click, so "focus soon after a notification" stands in
    // for it: only within a minute, and only once — a later alt-tab never moves the dashboard.
    const onFocus = () => {
      const p = pendingPath.current;
      pendingPath.current = null;
      if (!p || Date.now() - p.at > 60_000) return;
      frameRef.current?.contentWindow?.postMessage({ source: "flux", type: "navigate", path: p.path }, "http://localhost:5174");
    };
    window.addEventListener("message", onMessage);
    // The OS window's focus (the page's own focus event may not fire when focus goes to the frame).
    let unlisten: (() => void) | null = null;
    let cancelled = false;
    getCurrentWindow().onFocusChanged(({ payload: focused }) => { if (focused) onFocus(); })
      .then((u) => { if (cancelled) u(); else unlisten = u; })
      .catch(() => { if (!cancelled) window.addEventListener("focus", onFocus); });
    return () => {
      cancelled = true;
      window.removeEventListener("message", onMessage);
      window.removeEventListener("focus", onFocus);
      unlisten?.();
    };
  }, []);

  // Cmd+R / Ctrl+R / F5 reload the dashboard frame when the key lands on the Flux window itself
  // (the dashboard handles the keys itself while it has focus). Also the way out of a frame that
  // navigated somewhere it cannot show.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const isReload = e.key === "F5" || ((e.metaKey || e.ctrlKey) && !e.altKey && e.key.toLowerCase() === "r");
      if (!isReload) return;
      e.preventDefault();
      setLoaded(false);
      setFrameNonce((n) => n + 1);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  // Poll farm health so a dead dashboard shows a message instead of a black window
  useEffect(() => {
    const timer = setInterval(async () => {
      const up = await invoke<boolean>("check_farm_running").catch(() => false);
      if (up) {
        failCount.current = 0;
        if (unreachable) {
          // Farm came back — reload the iframe
          setUnreachable(false);
          setLoaded(false);
          setFrameNonce((n) => n + 1);
        }
      } else {
        failCount.current += 1;
        if (failCount.current >= 3) setUnreachable(true);
      }
    }, 5000);
    return () => clearInterval(timer);
  }, [unreachable]);

  return (
    <div className="running-wrap">
      <iframe
        ref={frameRef}
        key={frameNonce}
        className="dashboard-frame"
        src="http://localhost:5174"
        title="Farm Dashboard"
        allow="clipboard-read; clipboard-write"
        onLoad={() => setLoaded(true)}
      />
      {(!loaded || unreachable) && (
        <div className="dashboard-overlay">
          {unreachable ? (
            <div className="dashboard-overlay-message">
              <h2>Dashboard not responding</h2>
              <p>The farm may be restarting or updating. It will reconnect automatically.</p>
              <button className="dashboard-overlay-btn" onClick={onBack}>
                Back to Home
              </button>
            </div>
          ) : (
            <div className="dashboard-overlay-message">
              <span className="dashboard-spinner" />
              <p>Loading dashboard…</p>
            </div>
          )}
        </div>
      )}
    </div>
  );
}
