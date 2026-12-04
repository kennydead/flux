import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import SetupFlow from "./screens/SetupFlow";
import { SetupStep } from "./screens/SetupFlow";
import HomeScreen from "./screens/HomeScreen";
import StartupScreen from "./screens/StartupScreen";
import RunningScreen from "./screens/RunningScreen";
import { PullProgressBar, usePullProgress } from "./components/PullProgress";
import UpdateDialog from "./components/UpdateDialog";
import { reasonsText, takeUpdateFarmOnLaunch, type SafetyReason, type UpdateSafety } from "./farmUpdate";
import "./App.css";

/** How often a downloaded-but-deferred farm update re-asks the farm whether it is idle. */
const SAFETY_POLL_MS = 30_000;

type AppState = "loading" | "setup" | "home" | "startup" | "running";

type RemoveDataResult = { seat: "released" | "not_released" | "skipped"; left: string[] };

async function isFarmRunning(): Promise<boolean> {
  try {
    return await invoke<boolean>("check_farm_running");
  } catch {
    return false;
  }
}

export default function App() {
  const [state, setState] = useState<AppState>("loading");
  const [initialStep, setInitialStep] = useState<SetupStep>("license");
  const [showResetConfirm, setShowResetConfirm] = useState(false);
  const [resetting, setResetting] = useState(false);
  const [showStopConfirm, setShowStopConfirm] = useState(false);
  const [stopping, setStopping] = useState(false);
  const [showQuitConfirm, setShowQuitConfirm] = useState(false);
  const [quitting, setQuitting] = useState(false);
  // Tray → "Remove Flux AI Data…" (2026-12-04): delete the farm's data before uninstalling.
  const [removePhase, setRemovePhase] = useState<"closed" | "confirm" | "removing" | "done">("closed");
  // "ok" = the farm runs and accepts Flux AI's access code; "login_on" = its dashboard login refuses it.
  const [seatAccess, setSeatAccess] = useState<"ok" | "login_on" | "not_running">("not_running");
  const [unsavedVibe, setUnsavedVibe] = useState<string[]>([]);
  const [releaseSeat, setReleaseSeat] = useState(true);
  const [removeResult, setRemoveResult] = useState<RemoveDataResult | null>(null);
  const [farmDir, setFarmDir] = useState("");

  // A farm update that was downloaded while the farm was busy: installed once it is idle.
  const [updatePending, setUpdatePending] = useState(false);
  const [waitingFor, setWaitingFor] = useState<SafetyReason[]>([]);
  const [installingUpdate, setInstallingUpdate] = useState(false);
  const [updateError, setUpdateError] = useState("");
  const [noticeHidden, setNoticeHidden] = useState(false);
  const [dashboardNonce, setDashboardNonce] = useState(0);
  // Tray → "Check for Updates…", and a Flux app update installing in the background (dashboard / tray).
  const [showUpdateDialog, setShowUpdateDialog] = useState(false);
  const [appUpdating, setAppUpdating] = useState<string | null>(null);
  const pullProgress = usePullProgress();

  function deferUpdate(safety: UpdateSafety) {
    setWaitingFor(safety.reasons);
    setUpdateError("");
    setNoticeHidden(false);
    setUpdatePending(true);
  }

  // The dashboard's "Update farm" (host bridge) downloaded an update while the farm was busy.
  useEffect(() => {
    const unlisten = listen<UpdateSafety>("farm-update-deferred", (e) => deferUpdate(e.payload));
    return () => { unlisten.then((f) => f()); };
  }, []);

  useEffect(() => {
    if (!updatePending) return;
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const tick = async () => {
      // Farm stopped meanwhile: nothing to install into (the next start uses the new images).
      const up = await invoke<boolean>("check_dashboard_health").catch(() => false);
      if (cancelled) return;
      if (!up) { setUpdatePending(false); return; }
      const safety = await invoke<UpdateSafety>("check_update_safety")
        .catch(() => ({ safe: false, known: false, reasons: [] } as UpdateSafety));
      if (cancelled) return;
      if (!safety.safe) {
        setWaitingFor(safety.reasons);
        timer = setTimeout(tick, SAFETY_POLL_MS);
        return;
      }
      setInstallingUpdate(true);
      setNoticeHidden(false);
      try {
        // false = another farm update (dashboard / tray) is installing right now: try again next tick.
        if (!(await invoke<boolean>("apply_farm_update"))) {
          if (!cancelled) timer = setTimeout(tick, SAFETY_POLL_MS);
          return;
        }
        // Wait for the recreated dashboard, then reload the frame onto the new version.
        for (let i = 0; i < 60; i++) {
          if (await invoke<boolean>("check_farm_running").catch(() => false)) break;
          await new Promise((r) => setTimeout(r, 2000));
        }
        setDashboardNonce((n) => n + 1);
        setUpdatePending(false);
      } catch (e) {
        setUpdateError(String(e));
        setUpdatePending(false);
      } finally {
        setInstallingUpdate(false);
      }
    };
    tick();
    return () => { cancelled = true; if (timer) clearTimeout(timer); };
  }, [updatePending]);

  // Keep the computer awake while the farm runs (Flux setting, default on): the farm "runs" while the
  // dashboard is shown; stopping / quitting releases it on the Rust side too.
  useEffect(() => {
    if (state === "loading") return;
    invoke("farm_running_changed", { running: state === "running" }).catch(() => {});
  }, [state]);

  useEffect(() => {
    const a = listen("update-check-requested", () => setShowUpdateDialog(true));
    const b = listen<string>("flux-app-updating", (e) => { setNoticeHidden(false); setAppUpdating(e.payload || "new version"); });
    const c = listen<string>("flux-app-update-failed", (e) => {
      setAppUpdating(null);
      setNoticeHidden(false);
      setUpdateError(`Flux AI could not update itself: ${e.payload}`);
    });
    return () => { [a, b, c].forEach((u) => u.then((f) => f())); };
  }, []);

  useEffect(() => {
    const unlisten = listen("reset-requested", () => setShowResetConfirm(true));
    return () => { unlisten.then((f) => f()); };
  }, []);

  useEffect(() => {
    const unlisten = listen("stop-requested", () => setShowStopConfirm(true));
    return () => { unlisten.then((f) => f()); };
  }, []);

  useEffect(() => {
    const unlisten = listen("quit-requested", () => setShowQuitConfirm(true));
    return () => { unlisten.then((f) => f()); };
  }, []);

  useEffect(() => {
    const unlisten = listen("remove-data-requested", async () => {
      setRemoveResult(null);
      setReleaseSeat(true);
      setUnsavedVibe([]);
      setSeatAccess("not_running");
      setRemovePhase("confirm");
      setFarmDir(await invoke<string>("get_farm_dir").catch(() => ""));
      const access = await invoke<"ok" | "login_on" | "not_running">("seat_release_possible").catch(() => "not_running" as const);
      setSeatAccess(access);
      // Name open Vibe code sessions whose work isn't pushed yet (asks the farm; can take a few seconds).
      if (access === "ok") setUnsavedVibe(await invoke<string[]>("vibe_unsaved_work").catch(() => []));
    });
    return () => { unlisten.then((f) => f()); };
  }, []);

  async function doRemoveData() {
    setRemovePhase("removing");
    try {
      setRemoveResult(await invoke<RemoveDataResult>("remove_farm_data", { releaseSeat: seatAccess === "ok" && releaseSeat }));
    } catch (e) {
      setRemoveResult({ seat: "skipped", left: [String(e)] });
    }
    setRemovePhase("done");
  }

  async function doQuit() {
    setQuitting(true);
    await invoke("confirm_quit");
  }

  async function doStop() {
    setStopping(true);
    await invoke("stop_farm");
    setShowStopConfirm(false);
    setStopping(false);
    setState("home");
  }

  async function doReset() {
    setResetting(true);
    await invoke("reset_setup");
    window.location.reload();
  }

  const [isConfigured, setIsConfigured] = useState(false);

  // Why (2026-12-02): "Back to Setup" after a failed start asked for the licence code again on a
  // computer that already had an active one (Windows upgrade, 2026-12-01). With a saved licence the
  // setup starts at the Docker step; changing the licence stays possible via the tray menu "Reset Setup…"
  // (reset_setup removes the saved key, so the setup asks for one again).
  async function goToSetup() {
    const hasLicense = await invoke<boolean>("check_license").catch(() => false);
    // A saved licence the server now refuses (expired, seat released) goes back to the licence step; offline or
    // server trouble keeps skipping it (audit 2026-12-02).
    const verdict = hasLicense ? await invoke<boolean | null>("saved_license_valid").catch(() => null) : null;
    setInitialStep(hasLicense && verdict !== false ? "docker" : "license");
    setState("setup");
  }

  useEffect(() => {
    if (import.meta.env.DEV) { setIsConfigured(true); setState("home"); return; }
    async function init() {
      // Set by the home screen's update (localStorage) or by an update installed in the background
      // from the dashboard / tray (a flag file Rust writes before restarting).
      const fileFlag = await invoke<boolean>("take_after_update_flag").catch(() => false);
      const afterFluxUpdate = takeUpdateFarmOnLaunch() || fileFlag;
      if (await isFarmRunning()) {
        // A running farm means setup was done: without this, stopping the farm sent "Get started"
        // back through license + Docker setup (the key was still saved).
        setIsConfigured(true);
        // Flux just updated itself: update the farm too (StartupScreen keeps a busy farm running
        // and defers the install until it is idle).
        if (afterFluxUpdate) { setIsConfigured(true); setState("startup"); return; }
        // The farm survived a Flux restart/crash; the host bridge (Update farm, terminals) lives
        // in Flux and must be started for this session too (audit 2026-10-15).
        invoke("start_host_bridge").catch(() => {});
        setState("running");
        // An update downloaded earlier but never installed (deferred, then Flux restarted).
        if (await invoke<boolean>("farm_update_pending").catch(() => false)) {
          deferUpdate({ safe: false, known: false, reasons: [] });
        }
        return;
      }
      const hasLicense = await invoke<boolean>("check_license");
      if (!hasLicense) { setState("home"); return; }
      // Only mark as configured if setup was fully completed
      const setupDone = await invoke<boolean>("check_setup_complete");
      if (setupDone) setIsConfigured(true);
      setState("home");
    }
    init();
  }, []);

  return (
    <>
      {state === "loading" && (
        <div className="app-loading">
          <span className="app-loading-spinner" />
        </div>
      )}
      {state === "home"    && <HomeScreen isConfigured={isConfigured} onStart={() => (isConfigured ? setState("startup") : goToSetup())} />}
      {state === "setup"   && <SetupFlow initialStep={initialStep} onComplete={() => { invoke("mark_setup_complete"); setIsConfigured(true); setState("startup"); }} />}
      {state === "startup" && (
        <StartupScreen
          onReady={(deferred) => { if (deferred) deferUpdate(deferred); setState("running"); }}
          onResetSetup={goToSetup}
        />
      )}
      {state === "running" && <RunningScreen key={dashboardNonce} onBack={() => setState("home")} />}

      {/* Farm update notices — small and non-blocking, over the dashboard */}
      {state !== "startup" && pullProgress.progress && (
        <div className="farm-update-notice">
          <span>Downloading the farm update…</span>
          <PullProgressBar state={pullProgress} />
        </div>
      )}
      {appUpdating && (
        <div className="farm-update-notice">
          <span>Updating Flux AI… this takes about a minute. Agents keep working.</span>
        </div>
      )}
      {showUpdateDialog && (
        <UpdateDialog
          onClose={() => setShowUpdateDialog(false)}
          onFarmUpdated={() => setTimeout(() => setDashboardNonce((n) => n + 1), 1500)}
        />
      )}
      {!appUpdating && state !== "startup" && !pullProgress.progress && !noticeHidden && (installingUpdate || updatePending || updateError) && (
        <div className="farm-update-notice">
          <span>
            {installingUpdate
              ? "Installing the farm update — the dashboard reloads in a moment…"
              : updateError
                ? (updateError.startsWith("Flux AI could not") ? updateError.slice(0, 240) : `The farm update could not be installed: ${updateError.slice(0, 200)}`)
                : `Farm update downloaded — it installs when the farm is idle${waitingFor.length ? ` (waiting for: ${reasonsText(waitingFor)})` : ""}.`}
          </span>
          {!installingUpdate && (
            <button
              className="farm-update-notice-close"
              aria-label="Hide"
              onClick={() => { setNoticeHidden(true); setUpdateError(""); }}
            >
              ×
            </button>
          )}
        </div>
      )}

      {showQuitConfirm && (
        <div className="reset-overlay">
          <div className="reset-dialog">
            {quitting ? (
              <>
                <h2>Stopping Farm…</h2>
                <p>Waiting for agents to shut down. This may take a moment.</p>
                <div className="reset-actions">
                  <span className="quit-spinner" />
                </div>
              </>
            ) : (
              <>
                <h2>Quit Flux AI?</h2>
                <p>Quitting stops the farm and everything it runs: agents, previews and sessions.</p>
                <p>To keep the farm working (for example overnight), close this window instead. Flux AI stays in the tray.</p>
                <div className="reset-actions">
                  <button className="reset-btn-cancel" onClick={() => setShowQuitConfirm(false)}>
                    Cancel
                  </button>
                  <button className="reset-btn-confirm" onClick={doQuit}>
                    Quit and Stop the Farm
                  </button>
                </div>
              </>
            )}
          </div>
        </div>
      )}

      {showStopConfirm && (
        <div className="reset-overlay">
          <div className="reset-dialog">
            <h2>Stop Farm?</h2>
            <p>
              This will stop all running agents and the dashboard.
              You can restart from the home screen.
            </p>
            <div className="reset-actions">
              <button
                className="reset-btn-cancel"
                onClick={() => setShowStopConfirm(false)}
                disabled={stopping}
              >
                Cancel
              </button>
              <button
                className="reset-btn-confirm"
                onClick={doStop}
                disabled={stopping}
              >
                {stopping ? "Stopping…" : "Stop Farm"}
              </button>
            </div>
          </div>
        </div>
      )}

      {removePhase !== "closed" && (
        <div className="reset-overlay">
          <div className="reset-dialog">
            {removePhase === "confirm" && (
              <>
                <h2>Remove Flux AI data?</h2>
                <p>This deletes everything Flux AI keeps on this computer:</p>
                <ul className="remove-data-list">
                  <li>your projects' farm history: specs, tasks, plans, conversations and reports</li>
                  <li>your settings, connections and the farm's Claude sign-in</li>
                  <li>the farm's Docker data: its containers, storage and downloaded images</li>
                  <li>the farm folder{farmDir ? ` (${farmDir})` : ""}</li>
                </ul>
                <p>
                  <strong>Your code is not deleted</strong> — it lives in your repositories. Only changes in a
                  Vibe code session that were never pushed are lost.
                </p>
                {unsavedVibe.length > 0 && (
                  <>
                    <p><strong>These Vibe code sessions have work that isn't pushed yet</strong> — push it first or it's lost:</p>
                    <ul className="remove-data-list">
                      {unsavedVibe.map((l) => <li key={l}>{l}</li>)}
                    </ul>
                  </>
                )}
                {seatAccess === "ok" ? (
                  <label className="remove-data-check">
                    <input type="checkbox" checked={releaseSeat} onChange={(e) => setReleaseSeat(e.target.checked)} />
                    <span>Give this computer's license seat back first, so you can use Flux AI on another computer</span>
                  </label>
                ) : seatAccess === "login_on" ? (
                  <p>
                    Your dashboard has its login switched on, so Flux AI can't give this computer's license seat back
                    from here. To free the seat, give it back in the dashboard's Settings first, or free it later from
                    another computer.
                  </p>
                ) : (
                  <p>
                    The farm isn't running, so this computer keeps its license seat. To free it, start the farm and
                    give it back in the dashboard's Settings first, or free it later from another computer.
                  </p>
                )}
                <p>This can't be undone.</p>
                <div className="reset-actions">
                  <button className="reset-btn-cancel" onClick={() => setRemovePhase("closed")}>
                    Cancel
                  </button>
                  <button className="reset-btn-confirm" onClick={doRemoveData}>
                    Remove Everything
                  </button>
                </div>
              </>
            )}
            {removePhase === "removing" && (
              <>
                <h2>Removing Flux AI data…</h2>
                <p>Stopping the farm and deleting its data. This can take a minute.</p>
                <div className="reset-actions">
                  <span className="quit-spinner" />
                </div>
              </>
            )}
            {removePhase === "done" && removeResult && (
              <>
                <h2>{removeResult.left.length ? "Almost done" : "Done — you can uninstall Flux AI now"}</h2>
                {removeResult.seat === "released" && <p>This computer's license seat is free again.</p>}
                {removeResult.seat === "not_released" && (
                  <p>
                    The license seat could not be given back from here. You can free this computer later from
                    another computer's dashboard (Settings).
                  </p>
                )}
                {removeResult.left.length > 0 && (
                  <>
                    <p>Flux AI could not remove everything. Still on this computer:</p>
                    <ul className="remove-data-list">
                      {removeResult.left.map((l) => <li key={l}>{l}</li>)}
                    </ul>
                    <p>Restart your computer and use “Remove Flux AI Data…” again, or uninstall Flux AI as it is.</p>
                  </>
                )}
                <div className="reset-actions">
                  <button className="reset-btn-cancel" onClick={() => window.location.reload()}>
                    Set Up Again
                  </button>
                  <button className="reset-btn-confirm" onClick={() => invoke("confirm_quit")}>
                    Quit Flux AI
                  </button>
                </div>
              </>
            )}
          </div>
        </div>
      )}

      {showResetConfirm && (
        <div className="reset-overlay">
          <div className="reset-dialog">
            <h2>Reset Setup?</h2>
            <p>
              This will stop the farm and remove your license key.
              You'll need to go through setup again.
            </p>
            <div className="reset-actions">
              <button
                className="reset-btn-cancel"
                onClick={() => setShowResetConfirm(false)}
                disabled={resetting}
              >
                Cancel
              </button>
              <button
                className="reset-btn-confirm"
                onClick={doReset}
                disabled={resetting}
              >
                {resetting ? "Resetting…" : "Reset Everything"}
              </button>
            </div>
          </div>
        </div>
      )}
    </>
  );
}
