import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import Layout from "../components/Layout";
import Button from "../components/Button";
import { PullProgressBar, usePullProgress } from "../components/PullProgress";
import type { UpdateSafety } from "../farmUpdate";
import "./Screen.css";

interface Props {
  /** `deferred` = a farm update was downloaded but waits until the farm is idle. */
  onReady: (deferred?: UpdateSafety) => void;
  onResetSetup: () => void;
}

interface Step {
  id: string;
  label: string;
  note?: string;
  state: "pending" | "active" | "done" | "error";
}

const INITIAL_STEPS: Step[] = [
  { id: "docker",  label: "Checking Docker",            state: "pending" },
  { id: "extract", label: "Setting up farm directory",  state: "pending" },
  { id: "pull",    label: "Pulling latest images",      state: "pending" },
  { id: "start",   label: "Starting services",          state: "pending" },
  { id: "bridge",  label: "Starting host bridge",       state: "pending" },
  { id: "ready",   label: "Ready",                      state: "pending" },
];


/** dashboard_backend_status (Rust): the backend container while /health is not up yet. */
interface BackendStatus {
  state: string;
  exit_code: number;
  restarts: number;
  migrating: boolean;
}

/** Ceiling for the backend wait while its container keeps running (2026-12-02: was ~160 s). */
const BACKEND_WAIT_MS = 15 * 60 * 1000;

const AGENT_TAGS =["agentfarm-coder", "agentfarm-reviewer", "agentfarm-planner", "agentfarm-auditor"];

export default function StartupScreen({ onReady, onResetSetup }: Props) {
  const [steps, setSteps] = useState<Step[]>(INITIAL_STEPS);
  const [error, setError] = useState("");
  const pullProgress = usePullProgress();

  const set = (id: string, state: Step["state"], note?: string) =>
    setSteps((prev) => prev.map((s) => (s.id === id ? { ...s, state, ...(note !== undefined ? { note } : {}) } : s)));

  useEffect(() => { run(); }, []);

  async function run() {
    if (import.meta.env.DEV) {
      for (const step of INITIAL_STEPS) {
        set(step.id, "active");
        await delay(500);
        set(step.id, "done");
      }
      setTimeout(() => onReady(), 500);
      return;
    }

    // The user chose "Update now anyway" before Flux restarted into its new version: no idle wait.
    // Read (and cleared) first, so a failed pull can't leave it for some much later launch.
    const updateNow = await invoke<boolean>("take_update_now_flag").catch(() => false);
    try {
      // The agent image for the farm's channel (pull_farm_images pulls all three in Rust)
      const version = await invoke<string>("get_farm_version");
      const agentImage = `registry.flux-ai.si/flux-ai-si/agent:${version}`;

      // 1. Verify Docker is running
      set("docker", "active");
      const dockerRunning = await invoke<boolean>("check_docker_running");
      if (!dockerRunning) {
        set("docker", "error");
        setError("Docker is not running. Please start Docker Desktop and try again.");
        return;
      }
      set("docker", "done");

      // 2. Extract bundled files → ~/farm/
      set("extract", "active");
      await invoke<string>("extract_resources");
      set("extract", "done");

      // Is the farm already up? (Flux relaunched after an update, or "Get Started" while running.)
      // Then an update must not recreate the dashboard in the middle of work.
      const farmWasUp = await invoke<boolean>("check_dashboard_health").catch(() => false);

      // 3. Pull images (progress arrives as "farm-pull-progress" events) + tag
      set("pull", "active", "can take a few minutes after an update");
      let anyUpdated = false;
      let pullNote = "";
      try {
        anyUpdated = await invoke<boolean>("pull_farm_images");
        if (anyUpdated) pullNote = "updated to latest version";
      } catch (e) {
        // The farm is already running (Flux relaunched after its own update): a failed download
        // (offline, registry down) must not replace the working dashboard with an error screen.
        if (farmWasUp) {
          set("pull", "done", "couldn't download the farm update now — keeping the running farm");
          invoke("start_host_bridge").catch(() => {});
          await waitForDashboard();
          setTimeout(() => onReady(), 600);
          return;
        }
        // A stopped farm whose images are all on this computer starts offline too (audit
        // 2026-11-30: it stopped here with an error); only a first install needs the download.
        const present = await invoke<boolean>("farm_images_present").catch(() => false);
        if (!present) throw e;
        pullNote = "couldn't check for updates — starting with the version on this computer";
      }
      set("pull", "done", pullNote);

      // Start services. When a new image was just pulled (or an earlier download is still not
      // installed), FORCE-RECREATE: a plain `up -d` does not reliably replace a running container
      // after its image changed. Recreating only then avoids churn on an unchanged launch.
      set("start", "active");
      // A farm installed before the agentfarm rename still runs as "claudeagentfarm": starting it
      // under the new name first moves its data (stops the old stack), so it counts as an update.
      const needsMigration = await invoke<boolean>("farm_needs_migration").catch(() => false);
      const pending = anyUpdated || needsMigration
        || (farmWasUp && await invoke<boolean>("farm_update_pending").catch(() => false));
      if (farmWasUp && pending && !updateNow) {
        const safety = await invoke<UpdateSafety>("check_update_safety")
          .catch(() => ({ safe: false, known: false, reasons: [] } as UpdateSafety));
        if (!safety.safe) {
          // Busy (run check, preview, planning…): keep the running farm, install when idle.
          set("start", "done", "the update installs when the farm is idle");
          set("bridge", "active");
          invoke("start_host_bridge").catch(() => {});
          set("bridge", "done");
          set("ready", "active");
          await waitForDashboard();
          set("ready", "done");
          setTimeout(() => onReady(safety), 600);
          return;
        }
      }
      // Point the agent aliases at the new image only now that it installs: retagging before a
      // deferral made the still-running old backend start agents from the new image (audit).
      if (needsMigration) {
        // One-time, can take a minute or two: its own visible step, not a note on "Starting services".
        setSteps((prev) => prev.some((x) => x.id === "migrate") ? prev : prev.flatMap((x) => x.id === "start"
          ? [{ id: "migrate", label: "Moving your farm data to its new name", state: "active" as const,
               note: "one time, keeps a backup — about a minute" }, x]
          : [x]));
        await invoke("migrate_farm_names");
        set("migrate", "done", "done — the old copy stays as a backup");
      }
      for (const tag of AGENT_TAGS) {
        await invoke("run_command", { program: "docker", args: ["tag", agentImage, tag] });
      }
      await invoke("run_docker_compose", {
        subArgs: [
          "up", "-d",
          ...(pending ? ["--force-recreate"] : []),
          "dashboard-db", "dashboard-backend", "dashboard-frontend",
        ],
      });
      set("start", "done");

      // Start host bridge (fire and forget)
      set("bridge", "active");
      invoke("start_host_bridge").catch(() => {});
      set("bridge", "done");

      // Wait for dashboard
      set("ready", "active");
      await waitForDashboard();
      set("ready", "done");

      setTimeout(() => onReady(), 600);
    } catch (e: any) {
      const msg = String(e);
      setError(msg);
      setSteps((prev) =>
        prev.map((s) => (s.state === "active" ? { ...s, state: "error" } : s))
      );
    }
  }

  async function waitForDashboard() {
    // Step 1: wait for the backend. Why (2026-12-02): the first start after a big update runs many
    // database migrations before the server starts (Windows 0.4.0 → 1.0.4 took longer than the old
    // ~160 s limit, and Flux showed an error while the farm was fine). Keep waiting while the backend
    // container runs; stop only when it stopped / keeps crashing, or after BACKEND_WAIT_MS.
    const started = Date.now();
    let firstRestarts: number | null = null;
    let badPolls = 0;
    let note = "";
    const showNote = (n: string) => { if (n !== note) { note = n; set("ready", "active", n); } };
    for (;;) {
      if (await invoke<boolean>("check_dashboard_health").catch(() => false)) break;
      // Bounded: a frozen Docker CLI (Docker Desktop hung, common on Windows) never answers — counts as a bad poll
      // instead of spinning forever past the ceiling (audit 2026-12-02).
      const st = await Promise.race([
        invoke<BackendStatus>("dashboard_backend_status").catch(() => null),
        delay(20_000).then(() => null),
      ]);
      const elapsed = Date.now() - started;
      if (!st || ["exited", "dead", "missing", "unknown"].includes(st.state)) {
        // A few polls in a row, so a container that is just being (re)created doesn't count.
        if (++badPolls >= 5) {
          if (st && (st.state === "exited" || st.state === "dead")) {
            throw new Error(`The farm's dashboard stopped while starting (exit code ${st.exit_code}). Press Try Again; if it happens again, restart Docker Desktop and try once more.`);
          }
          throw new Error("The farm's dashboard is not running. Check that Docker is running and try again.");
        }
      } else {
        badPolls = 0;
        if (firstRestarts === null) firstRestarts = st.restarts;
        if (st.restarts - firstRestarts >= 3) {
          throw new Error("The farm's dashboard keeps restarting while it starts. Press Try Again; if it happens again, restart Docker Desktop and try once more.");
        }
        if (st.migrating) showNote("updating the farm's database — this can take a few minutes the first time after an update");
        else if (elapsed > 60_000) showNote("still starting — this can take a few minutes after an update");
      }
      if (elapsed > BACKEND_WAIT_MS) {
        throw new Error("The farm is taking unusually long to start. It may still be finishing — wait a minute, then press Try Again.");
      }
      await delay(2000);
    }
    if (note) set("ready", "active", "");

    // Step 2: wait for frontend (separate container, may lag behind backend)
    for (let i = 0; i < 20; i++) {
      const frontendUp = await invoke<boolean>("check_farm_running").catch(() => false);
      if (frontendUp) return;
      await delay(1500);
    }
    throw new Error("Dashboard frontend did not start in time. Check that Docker is running and try again.");
  }

  const hasError = steps.some((s) => s.state === "error");

  return (
    <Layout>
      <div className="screen">
        <div className="screen-header">
          <h1>Starting Flux AI</h1>
          <p className="screen-subtitle">Setting up your agent farm…</p>
        </div>

        <div className="screen-body">
          <div className="stepper">
            {steps.map((step) => (
              <div key={step.id} className={`step step-${step.state}`}>
                <div className="step-icon">
                  {step.state === "done"    && <span className="step-check">✓</span>}
                  {step.state === "active"  && <span className="step-pulse" />}
                  {step.state === "error"   && <span className="step-error-icon">✕</span>}
                  {step.state === "pending" && <span className="step-dot" />}
                </div>
                <div className="step-content">
                  <span className="step-label">
                    {step.label}
                    {step.id === "pull" && step.state === "active" && pullProgress.progress?.image
                      ? <span className="step-note"> — {pullProgress.progress.image} ({pullProgress.progress.index + 1}/{pullProgress.progress.count})</span>
                      : step.note && <span className="step-note"> — {step.note}</span>}
                  </span>
                  {step.id === "pull" && step.state === "active" && <PullProgressBar state={pullProgress} />}
                </div>
              </div>
            ))}
          </div>

          {hasError && (
            <div className="startup-error">
              <p className="field-error">{error}</p>
            </div>
          )}
        </div>

        {hasError && (
          <div className="startup-actions">
            <Button onClick={run} fullWidth>Try Again</Button>
            <Button variant="ghost" onClick={onResetSetup} fullWidth>Back to Setup</Button>
          </div>
        )}
      </div>
    </Layout>
  );
}

function delay(ms: number) {
  return new Promise((r) => setTimeout(r, ms));
}
